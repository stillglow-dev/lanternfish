//! The nav scheme: one BLAKE3 over everything a record is a function of
//! besides the content (docs/design/nav.md §6.2): the record format, the
//! tree-sitter and grammar crate versions, each grammar's ABI and
//! `NODE_TYPES`, each query text, the comment, string and interpolation
//! kind lists, and the [`NavLimits`].
//!
//! It is a function of the limits, not a constant: a limit override is a
//! different scheme (design §10). The wall-clock backstop is deliberately
//! not an input (§4.4). The worker computes it from the limits it is given
//! and sends it in its handshake, so a binary replaced on disk between the
//! parent's start and a re-exec (a package upgrade) is caught (§5).

use crate::lang::Grammar;
use crate::limits::NavLimits;
use crate::queries::{CRATE_VERSIONS, IGNORED_DIRECTIVES, language, spec};

/// The record encoding version (`record.rs`). Bump on any change to the
/// encoding or to what `extract` puts in a record.
pub const RECORD_FORMAT: u32 = 1;

/// The worker protocol version (`protocol.rs`), sent in the handshake.
pub const PROTOCOL: u32 = 1;

/// The scheme id for `limits`.
pub fn nav_scheme(limits: &NavLimits) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish nav scheme v1");
    let mut field = |tag: &str, bytes: &[u8]| {
        h.update(&(tag.len() as u64).to_le_bytes());
        h.update(tag.as_bytes());
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    field("record_format", &RECORD_FORMAT.to_le_bytes());
    for (name, version) in CRATE_VERSIONS {
        field(name, version.as_bytes());
    }
    for d in IGNORED_DIRECTIVES {
        field("ignored_directive", d.as_bytes());
    }
    for g in Grammar::ALL {
        let s = spec(g);
        field("grammar", g.name().as_bytes());
        field("code", &[g.code()]);
        field("abi", &(language(g).abi_version() as u64).to_le_bytes());
        field("node_types", s.node_types.as_bytes());
        for q in s.stock {
            field("stock", q.as_bytes());
        }
        field("supplement", s.supplement.as_bytes());
        for k in s.comment_kinds {
            field("comment", k.as_bytes());
        }
        for k in s.string_kinds {
            field("string", k.as_bytes());
        }
        for k in s.interpolation_kinds {
            field("interpolation", k.as_bytes());
        }
    }
    field("limits", limits.encode().as_bytes());
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_is_stable_and_covers_limits() {
        let l = NavLimits::default();
        assert_eq!(nav_scheme(&l), nav_scheme(&l));
        let mut m = l;
        m.max_line_bytes -= 1;
        assert_ne!(nav_scheme(&l), nav_scheme(&m));
    }
}
