//! Integrity of the complete, locally generated persisted permission layout.
use std::io::{self, Write};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::STRUCTURE_VERSION;
use super::acl::Structure;
use crate::model::RepoKey;
use crate::store::StructureRecord;

pub(crate) const MAX_LAYOUT_BYTES: usize = super::reach::MAX_BYTES as usize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    checksum: &'a str,
    #[serde(borrow)]
    layout: &'a RawValue,
}

fn checksum(key: &RepoKey, payload: &[u8]) -> blake3::Hash {
    let mut h = blake3::Hasher::new_derive_key("lanternfish persisted Gerrit permission layout");
    h.update(&STRUCTURE_VERSION.to_le_bytes());
    let key = key.encode();
    h.update(&(key.len() as u64).to_le_bytes());
    h.update(key.as_bytes());
    h.update(payload);
    h.finalize()
}

struct LimitedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for LimitedJson {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("Gerrit structure exceeds its byte limit"));
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write once and checksum the exact encoded bytes. Only fixed ASCII and
/// hexadecimal digits are inserted outside the serde-generated payload.
pub(super) fn encode(
    key: &RepoKey,
    layout: &Structure,
    limit: usize,
) -> io::Result<StructureRecord> {
    let mut out = LimitedJson {
        bytes: Vec::new(),
        limit,
    };
    out.write_all(br#"{"checksum":""#)?;
    let digest_start = out.bytes.len();
    out.write_all(&[b'0'; 64])?;
    out.write_all(br#"","layout":"#)?;
    let payload_start = out.bytes.len();
    serde_json::to_writer(&mut out, layout)?;
    let digest = checksum(key, &out.bytes[payload_start..]).to_hex();
    out.bytes[digest_start..digest_start + 64].copy_from_slice(digest.as_bytes());
    out.write_all(b"}")?;
    Ok(StructureRecord {
        version: STRUCTURE_VERSION,
        json: String::from_utf8(out.bytes).expect("serde_json writes UTF-8"),
    })
}

/// Check the envelope before trusting a single field of the layout. This
/// detects accidental changes or row swaps in a trusted local store.
pub(crate) fn decode(key: &RepoKey, bytes: &[u8]) -> Result<Structure, &'static str> {
    if bytes.len() > MAX_LAYOUT_BYTES {
        return Err("size");
    }
    let envelope: Envelope<'_> = serde_json::from_slice(bytes).map_err(|_| "format")?;
    let raw = envelope.layout.get();
    if checksum(key, raw.as_bytes()).to_hex().as_str() != envelope.checksum {
        return Err("checksum");
    }
    serde_json::from_str(raw).map_err(|_| "format")
}
