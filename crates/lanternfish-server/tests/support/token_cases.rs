//! Hostile static token files (R46), shared by the command-level tests of
//! `lanternfish-server serve --tokens` (`tests/token_file.rs`) and of the
//! daemon's `run` and `check-config` (`lanternfish-daemon`'s
//! `tests/token_file.rs`).
//!
//! Each file plants [`MARKER`] where a secret could sit; the command must
//! fail, print the fixed form `want` (a category with a line and column,
//! or an entry index with a fixed reason), and print the marker nowhere.
//! The size cap is not here: the daemon's secret reader and the server's
//! loader word it differently, so each test adds its own case.

use lanternfish_server::principal::token_hash_hex;

/// The planted secret.
pub const MARKER: &str = "FAKESECRET_r46";

/// One hostile token file.
pub struct Case {
    /// What is wrong with it.
    pub what: &'static str,
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// A substring the refusal must contain.
    pub want: &'static str,
}

const SYNTAX: &str = "token file: invalid syntax at line 1, column ";
const DATA: &str = "token file: invalid data at line 1, column ";
const EOF: &str = "token file: unexpected end of input at line 1, column ";
const BAD_HASH: &str = "token file: entry 0: blake3 must be 64 lowercase hex characters";
const BAD_ID: &str = "token file: entry 0: principal id must be 1 to 256 bytes with no whitespace or control character";

/// Every hostile case but the size cap.
pub fn cases() -> Vec<Case> {
    let m = MARKER;
    let h = token_hash_hex("t");
    let entry = |id: &str| format!(r#"{{"blake3":"{h}","principal":{{"id":"{id}"}}}}"#);
    let one = |e: String| format!(r#"{{"tokens":[{e}]}}"#).into_bytes();
    let c = |what, bytes: Vec<u8>, want| Case { what, bytes, want };
    vec![
        // Not JSON.
        c(
            "invalid JSON",
            format!(r#"{{"tokens": {m}}}"#).into_bytes(),
            SYNTAX,
        ),
        c(
            "trailing bytes",
            format!(r#"{{"tokens":[]}} {m}"#).into_bytes(),
            SYNTAX,
        ),
        c(
            "not UTF-8",
            [b"\xff\xfe".as_slice(), m.as_bytes()].concat(),
            SYNTAX,
        ),
        c(
            "not UTF-8 in a string",
            [
                format!(r#"{{"tokens":[{{"blake3":"{m}"#).as_bytes(),
                b"\xff\"}]}".as_slice(),
            ]
            .concat(),
            SYNTAX,
        ),
        c(
            "truncated",
            format!(r#"{{"tokens":[{{"blake3":"{m}"#).into_bytes(),
            EOF,
        ),
        c("empty", Vec::new(), EOF),
        // JSON of the wrong shape.
        c(
            "the reproduced defect: a principal typed as a string",
            // The reproduced file byte for byte; its marker is
            // `FAKESECRET_tokenfile`, which the tests also refuse to see.
            br#"{"tokens":[{"blake3":"aa","principal":"FAKESECRET_tokenfile"}]}"#.to_vec(),
            "token file: invalid data at line 1, column 60",
        ),
        c(
            "wrong type: tokens",
            format!(r#"{{"tokens":"{m}"}}"#).into_bytes(),
            DATA,
        ),
        c(
            "wrong type: blake3",
            one(format!(r#"{{"blake3":["{m}"],"principal":{{"id":"a"}}}}"#)),
            DATA,
        ),
        c(
            "wrong type: kind",
            one(format!(
                r#"{{"blake3":"{h}","principal":{{"id":"a","kind":{{"{m}":null}}}}}}"#
            )),
            DATA,
        ),
        // An unknown key is refused by position only: the key itself may
        // be a token pasted in the wrong place.
        c(
            "unknown key at the top",
            format!(r#"{{"{m}":1,"tokens":[]}}"#).into_bytes(),
            DATA,
        ),
        c(
            "unknown key in an entry",
            one(format!(
                r#"{{"blake3":"{h}","{m}":"x","principal":{{"id":"a"}}}}"#
            )),
            DATA,
        ),
        c(
            "unknown key in a principal",
            one(format!(
                r#"{{"blake3":"{h}","principal":{{"id":"a","{m}":"x"}}}}"#
            )),
            DATA,
        ),
        c(
            "unknown key in a restriction",
            one(format!(
                r#"{{"blake3":"{h}","principal":{{"id":"a","restriction":{{"{m}":1}}}}}}"#
            )),
            DATA,
        ),
        c(
            "a secret as the value of an unknown key",
            one(format!(
                r#"{{"blake3":"{h}","token":"{m}","principal":{{"id":"a"}}}}"#
            )),
            DATA,
        ),
        c(
            "missing blake3",
            one(format!(r#"{{"principal":{{"id":"{m}"}}}}"#)),
            DATA,
        ),
        c(
            "missing principal id",
            one(format!(
                r#"{{"blake3":"{h}","principal":{{"display":"{m}"}}}}"#
            )),
            DATA,
        ),
        c(
            "unknown kind",
            one(format!(
                r#"{{"blake3":"{h}","principal":{{"id":"a","kind":"{m}"}}}}"#
            )),
            DATA,
        ),
        c(
            "duplicate key",
            format!(r#"{{"tokens":[],"tokens":[{{"blake3":"{m}"}}]}}"#).into_bytes(),
            DATA,
        ),
        // Entries that parse but are not usable: named by index only.
        c(
            "hash of the wrong length",
            one(format!(r#"{{"blake3":"{m}","principal":{{"id":"a"}}}}"#)),
            BAD_HASH,
        ),
        c(
            "hash of the wrong alphabet",
            one(format!(
                r#"{{"blake3":"{m:a<64}","principal":{{"id":"a"}}}}"#
            )),
            BAD_HASH,
        ),
        c(
            "duplicate entries",
            format!(
                r#"{{"tokens":[{},{}]}}"#,
                entry(&format!("{m}_a")),
                entry(&format!("{m}_b"))
            )
            .into_bytes(),
            "token file: entry 1: duplicate token hash",
        ),
        c(
            "principal id with whitespace",
            one(entry(&format!("{m} spaced"))),
            BAD_ID,
        ),
        c(
            "principal id with a control character",
            one(entry(&format!("{m}\\u0007"))),
            BAD_ID,
        ),
        c(
            "principal id too long",
            one(entry(&format!("{m}{}", "x".repeat(250)))),
            BAD_ID,
        ),
    ]
}
