//! Test seam (`test-seams` builds only): write by hand what another
//! release would have written into an index directory, or damage it (R67,
//! [`crate::refusal`]). Used by this crate's and the daemon's tests.
//!
//! [`future_release`] writes, for each [`RebuildReason`], an edit a newer
//! release could make, **with every checksum fixed up** (section CRC and
//! header CRC, the overlay's and manifest copy's length and BLAKE3 in
//! `CURRENT`), so the open meets intact bytes it cannot read. [`damage`]
//! makes edits no release writes, which must stay loud.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::crc::crc32;
use crate::format::{Header, INDEX_FILE, SectionKind};
use crate::refusal::{Artifact, RebuildReason};
use crate::snapshot::{CURRENT_FILE, OVERLAY_FILE};

fn read_json(path: &Path) -> Result<Value> {
    serde_json::from_slice(&std::fs::read(path)?).with_context(|| path.display().to_string())
}

fn write_json(path: &Path, v: &Value) -> Result<()> {
    std::fs::write(path, serde_json::to_vec_pretty(v)?)?;
    Ok(())
}

/// Edit `CURRENT` as JSON.
pub fn edit_current(dir: &Path, f: impl FnOnce(&mut Value)) -> Result<()> {
    let p = dir.join(CURRENT_FILE);
    let mut v = read_json(&p)?;
    f(&mut v);
    write_json(&p, &v)
}

fn current(dir: &Path) -> Result<Value> {
    read_json(&dir.join(CURRENT_FILE))
}

/// The base segment's directory.
pub fn base_dir(dir: &Path) -> Result<PathBuf> {
    let c = current(dir)?;
    Ok(dir.join(c["base"]["dir"].as_str().context("base.dir")?))
}

/// Rewrite the meta section of the segment in `seg` with `f`. The new
/// bytes go at the end of the file and the section entry points at them;
/// with `fix_crc` the section CRC (and always the header CRC) is right.
pub fn edit_meta(seg: &Path, fix_crc: bool, f: impl FnOnce(&mut Value)) -> Result<()> {
    let path = seg.join(INDEX_FILE);
    let mut file = std::fs::read(&path)?;
    let mut header = Header::decode(&file)?;
    let i = header
        .sections
        .iter()
        .position(|s| s.kind == SectionKind::Meta)
        .context("no meta section")?;
    let s = header.sections[i];
    let start = usize::try_from(s.offset)?;
    let end = start + usize::try_from(s.len)?;
    let mut meta: Value = serde_json::from_slice(&file[start..end])?;
    f(&mut meta);
    let bytes = serde_json::to_vec(&meta)?;
    let at = file.len() as u64;
    file.extend_from_slice(&bytes);
    let sec = &mut header.sections[i];
    sec.offset = at;
    sec.len = bytes.len() as u64;
    if fix_crc {
        sec.crc = crc32(&bytes);
    }
    let h = header.encode();
    file[..h.len()].copy_from_slice(&h);
    std::fs::write(&path, file)?;
    Ok(())
}

/// Edit the overlay's `overlay.json`; with `fix_hash`, `CURRENT`'s length
/// and BLAKE3 of it are updated.
pub fn edit_overlay(dir: &Path, fix_hash: bool, f: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
    let c = current(dir)?;
    let ov = c["overlay"]["dir"].as_str().context("no overlay")?;
    let path = dir.join(ov).join(OVERLAY_FILE);
    let mut bytes = std::fs::read(&path)?;
    f(&mut bytes);
    std::fs::write(&path, &bytes)?;
    if fix_hash {
        edit_current(dir, |c| {
            c["overlay"]["data_len"] = json!(bytes.len());
            c["overlay"]["data_blake3"] = json!(blake3::hash(&bytes).to_hex().as_str());
        })?;
    }
    Ok(())
}

/// Edit the generation's manifest copy; with `fix_hash`, `CURRENT`'s
/// length and BLAKE3 of it are updated.
pub fn edit_manifest_copy(dir: &Path, fix_hash: bool, f: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
    let c = current(dir)?;
    let rel = c["manifest"]["path"].as_str().context("no manifest copy")?;
    let path = dir.join(rel);
    let mut bytes = std::fs::read(&path)?;
    f(&mut bytes);
    std::fs::write(&path, &bytes)?;
    if fix_hash {
        edit_current(dir, |c| {
            c["manifest"]["len"] = json!(bytes.len());
            c["manifest"]["blake3"] = json!(blake3::hash(&bytes).to_hex().as_str());
        })?;
    }
    Ok(())
}

/// Set the format version of the segment file `p` to `f(old)`; with
/// `fix_crc` the header CRC is recomputed under the old layout (what a
/// release that kept the layout writes).
pub fn set_version(p: &Path, f: impl FnOnce(u32) -> u32, fix_crc: bool) -> Result<()> {
    let mut b = std::fs::read(p)?;
    let h = Header::decode(&b)?;
    let end = Header::encoded_len_for(h.format_version, h.sections.len());
    b[8..12].copy_from_slice(&f(h.format_version).to_le_bytes());
    if fix_crc {
        let mut copy = b[..end].to_vec();
        copy[24..28].fill(0);
        let crc = crc32(&copy);
        b[24..28].copy_from_slice(&crc.to_le_bytes());
    }
    std::fs::write(p, b)?;
    Ok(())
}

/// `s` with its last character changed.
fn flip_char(s: &str) -> String {
    let mut b: Vec<char> = s.chars().collect();
    let last = b.last_mut().expect("non-empty");
    *last = if *last == '0' { '1' } else { '0' };
    b.into_iter().collect()
}

fn json_edit(f: impl FnOnce(&mut Value)) -> impl FnOnce(&mut Vec<u8>) {
    move |b: &mut Vec<u8>| {
        let mut v: Value = serde_json::from_slice(b).expect("JSON");
        f(&mut v);
        *b = serde_json::to_vec(&v).expect("JSON");
    }
}

/// Write into `dir` (an index directory with `CURRENT`; with an overlay
/// for [`Artifact::Overlay`]) what a newer release could write, which
/// this build refuses with `reason`. Checksums are fixed up.
pub fn future_release(dir: &Path, reason: RebuildReason) -> Result<()> {
    match reason {
        RebuildReason::FormatVersion | RebuildReason::UnverifiedFormatVersion => {
            // Every segment: format 9. With the header CRC fixed up under
            // the segment's own layout (a newer release that kept it), or
            // left as it was (a newer layout whose CRC covers other bytes,
            // which this reader cannot verify).
            let fix = reason == RebuildReason::FormatVersion;
            let c = current(dir)?;
            let mut segs = vec![base_dir(dir)?];
            if let Some(o) = c["overlay"]["dir"].as_str() {
                segs.push(dir.join(o));
            }
            for s in segs {
                let p = s.join(INDEX_FILE);
                if p.exists() {
                    set_version(&p, |_| 9, fix)?;
                }
            }
            Ok(())
        }
        RebuildReason::SnapshotFormat => edit_current(dir, |c| {
            c["format"] = json!("lanternfish-snapshot-2");
        }),
        RebuildReason::Builder => edit_meta(&base_dir(dir)?, true, |m| {
            let b = m["build"].as_str().expect("build").to_owned();
            let rest = b.split_once('|').map_or("", |(_, r)| r);
            m["build"] = json!(format!("lanternfish-index-99|{rest}"));
        }),
        RebuildReason::ContentRules => edit_meta(&base_dir(dir)?, true, |m| {
            m["content_rules"] = json!({"max_content_bytes": 1_048_576, "binary_probe_len": 7});
        }),
        RebuildReason::Decoding(Artifact::Meta) => edit_meta(&base_dir(dir)?, true, |m| {
            // A field renamed by a newer release: the old name is missing.
            let o = m.as_object_mut().expect("meta object");
            let blobs = o.remove("blobs").expect("blobs");
            o.insert("blobs_v2".into(), blobs);
        }),
        RebuildReason::Decoding(Artifact::Current) => edit_current(dir, |c| {
            // A new object hash algorithm.
            c["base"]["repos"][0]["hash_algo"] = json!("sha3_256");
        }),
        RebuildReason::Decoding(Artifact::Overlay) => edit_overlay(
            dir,
            true,
            json_edit(|v| {
                // A new `RefSource` variant.
                v["refs"][0]["source"] = json!({"kind": "rebased", "onto": 0});
            }),
        ),
        RebuildReason::Decoding(Artifact::ManifestCopy) => edit_manifest_copy(
            dir,
            true,
            json_edit(|v| {
                v["format_version"] = json!("two");
            }),
        ),
        RebuildReason::ManifestFingerprint => edit_manifest_copy(
            dir,
            true,
            json_edit(|v| {
                // Intact bytes whose fingerprint, under this build's
                // function, is not the one `CURRENT` records.
                let t = v["tier"].as_str().expect("tier").to_owned();
                v["tier"] = json!(format!("{t}-x"));
            }),
        ),
    }
}

/// Damage no release writes; every one must stay loud: an ordinary error
/// (fatal), or, where no checksum can tell it from a later release's
/// bytes, a [`crate::refusal::NeedsRebuild`] whose reason
/// [`RebuildReason::keeps_old`] (rebuilt, the old directory kept, logged
/// at error). Never a refusal whose old directory is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// `CURRENT` cut short.
    CurrentTruncated,
    /// `CURRENT` not JSON.
    CurrentNotJson,
    /// The base meta changed with its section CRC left as it was.
    MetaCrc,
    /// `overlay.json` changed with `CURRENT`'s BLAKE3 left as it was.
    OverlayHash,
    /// `overlay.json` not JSON, with its BLAKE3 fixed up (a writer no
    /// release is).
    OverlayNotJson,
    /// The manifest copy changed with `CURRENT`'s BLAKE3 left as it was.
    ManifestCopyHash,
    /// `CURRENT`'s base fingerprint differs from the base meta's.
    BaseFingerprint,
    /// One bit of the base segment's format version flipped (the header
    /// CRC left as it was).
    VersionBit(u8),
    /// One character of `CURRENT`'s manifest fingerprint changed.
    CurrentFingerprint,
    /// One character of a key in `CURRENT` changed (`generation`).
    CurrentKeyName,
    /// One character of `CURRENT`'s format string changed.
    CurrentFormatString,
}

impl Damage {
    /// Every kind.
    pub const ALL: [Damage; 13] = [
        Damage::CurrentTruncated,
        Damage::CurrentNotJson,
        Damage::MetaCrc,
        Damage::OverlayHash,
        Damage::OverlayNotJson,
        Damage::ManifestCopyHash,
        Damage::BaseFingerprint,
        // On format 7: -> 6 (a readable sparse version), -> 3 (a retired
        // version, typed `FormatVersion` before R67's M1), -> 23 (unknown).
        Damage::VersionBit(0),
        Damage::VersionBit(2),
        Damage::VersionBit(4),
        Damage::CurrentFingerprint,
        Damage::CurrentKeyName,
        Damage::CurrentFormatString,
    ];

    /// The kinds that apply to a generation without an overlay.
    pub const BASE_ONLY: [Damage; 9] = [
        Damage::CurrentTruncated,
        Damage::CurrentNotJson,
        Damage::MetaCrc,
        Damage::VersionBit(0),
        Damage::VersionBit(2),
        Damage::VersionBit(4),
        Damage::CurrentFingerprint,
        Damage::CurrentKeyName,
        Damage::CurrentFormatString,
    ];
}

/// Apply `d` to `dir` (an index directory with `CURRENT` and an overlay).
pub fn damage(dir: &Path, d: Damage) -> Result<()> {
    match d {
        Damage::CurrentTruncated => {
            let p = dir.join(CURRENT_FILE);
            let b = std::fs::read(&p)?;
            std::fs::write(&p, &b[..b.len() / 2])?;
            Ok(())
        }
        Damage::CurrentNotJson => {
            std::fs::write(dir.join(CURRENT_FILE), b"\x00\x01not json")?;
            Ok(())
        }
        Damage::MetaCrc => edit_meta(&base_dir(dir)?, false, |m| {
            m["build"] = json!("x");
        }),
        Damage::OverlayHash => edit_overlay(
            dir,
            false,
            json_edit(|v| {
                v["refs"][0]["source"] = json!({"kind": "rebased"});
            }),
        ),
        Damage::OverlayNotJson => edit_overlay(dir, true, |b| {
            b.truncate(b.len() / 2);
        }),
        Damage::ManifestCopyHash => edit_manifest_copy(
            dir,
            false,
            json_edit(|v| {
                v["tier"] = json!("y");
            }),
        ),
        Damage::BaseFingerprint => edit_current(dir, |c| {
            c["base"]["manifest_fingerprint"] = json!("0".repeat(64));
        }),
        Damage::CurrentFingerprint => edit_current(dir, |c| {
            let fp = c["manifest_fingerprint"].as_str().expect("fingerprint");
            c["manifest_fingerprint"] = json!(flip_char(fp));
        }),
        Damage::CurrentKeyName => edit_current(dir, |c| {
            let o = c.as_object_mut().expect("CURRENT object");
            let g = o.remove("generation").expect("generation");
            o.insert("generatioN".into(), g);
        }),
        Damage::CurrentFormatString => edit_current(dir, |c| {
            let f = c["format"].as_str().expect("format");
            c["format"] = json!(flip_char(f));
        }),
        Damage::VersionBit(bit) => {
            set_version(&base_dir(dir)?.join(INDEX_FILE), |v| v ^ (1 << bit), false)
        }
    }
}
