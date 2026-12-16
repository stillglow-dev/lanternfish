//! Typed refusals of an index another release or builder wrote (R67,
//! `status/rollback.md`).
//!
//! An index is derived data: a rebuild from the mirrors replaces it. The
//! daemon rebuilds by itself (`index.on_format_mismatch = "rebuild"`)
//! exactly when an open fails with [`NeedsRebuild`] somewhere in its error
//! ([`needs_rebuild`]). It matches the type, never the text, so a new
//! refusal cannot escape the matcher by wording ("rebuild it" did, before
//! R67), and no other error that happens to say "rebuild" is taken for one.
//!
//! **The split.** A refusal is [`NeedsRebuild`] when the bytes are intact
//! and only this build cannot read them: what another release writes.
//! Damage stays an ordinary error, loud (the serve open is fatal and names
//! it), as R55 decided for the outbox:
//!
//! | Needs a rebuild ([`RebuildReason`]) | Stays loud (damage) |
//! |---|---|
//! | a segment format version this reader does not open, or a retired layout, whose header CRC passes under a header layout this reader knows; the pre-rename layout | a section or header CRC mismatch of a version this reader opens, a truncated file, bad magic |
//! | `CURRENT`'s format string | `CURRENT` that is not JSON (`Syntax`, `Eof`) |
//! | the build provenance in a segment's CRC-checked meta (`BUILDER_VERSION`, gram scheme) | `CURRENT` naming a manifest copy of another generation |
//! | content rules this build does not know | an overlay or manifest copy whose length or BLAKE3 differs from `CURRENT` |
//! | valid JSON the types reject (`Category::Data`: an unknown variant, a missing field) in meta, `CURRENT`, `overlay.json` or a manifest copy | a base segment's meta fingerprint differing from `CURRENT`'s (one writer wrote both) |
//! | a manifest copy that passed its BLAKE3 but whose fingerprint this build computes differently (another fingerprint scheme), when `CURRENT`'s fingerprint agrees with a checksummed file (the base meta, or `overlay.json`) | `CURRENT`'s fingerprint differing from that checksummed file; a per-document checksum ([`crate::reader::ContentCorrupt`], healed by compaction) |
//!
//! **Kept, not removed.** Some refusals read bytes no checksum vouches
//! for, so damage cannot be ruled out ([`RebuildReason::keeps_old`]): an
//! unknown segment version whose header CRC passes under no known layout
//! (a later release's new layout, or a flipped bit), and `CURRENT`'s
//! format string and shape (`CURRENT` has no checksum). The daemon rebuilds on them too (the rebuild
//! reads the mirrors) but keeps the old directory and logs at error; the
//! operator removes it after checking.
//!
//! Not either: an index built under content rules other than the
//! configured ones (the daemon's own content-rules rebuild handles it), and
//! a generation that answers for another manifest than the one asked for
//! (stale, not another format).
//!
//! The boundary "valid JSON of the wrong shape" against "not JSON at all"
//! is R55's: a damaged file that is still valid JSON of the wrong shape is
//! rebuilt, which is safe (the rebuild reads the mirrors, not the damaged
//! file).

use std::fmt;

/// Why an index needs a rebuild rather than a repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RebuildReason {
    /// A segment format version this reader does not open: newer, retired
    /// (flat occurrence lists), or the pre-rename layout.
    FormatVersion,
    /// A segment format version this reader does not know whose header
    /// CRC passes under no header layout this reader knows: a later
    /// release's new layout, or damage. It cannot be told apart, so the
    /// daemon rebuilds but keeps the old directory ([`Self::keeps_old`]).
    UnverifiedFormatVersion,
    /// `CURRENT`'s `format` is not [`crate::snapshot::SNAPSHOT_FORMAT`].
    SnapshotFormat,
    /// A segment built by another builder (`BUILDER_VERSION`) or gram
    /// scheme than this build would use for its recorded rules.
    Builder,
    /// A segment records content rules this build does not know.
    ContentRules,
    /// A file holds valid JSON that this build's types reject.
    Decoding(Artifact),
    /// A manifest copy that passed its BLAKE3 has another fingerprint
    /// under this build's fingerprint function.
    ManifestFingerprint,
}

/// The JSON files of an index directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Artifact {
    /// A segment's meta section.
    Meta,
    /// `CURRENT`.
    Current,
    /// An overlay's `overlay.json`.
    Overlay,
    /// A generation's manifest copy.
    ManifestCopy,
}

impl RebuildReason {
    /// Every reason, for tests that must cover each refusal site.
    pub const ALL: [RebuildReason; 10] = [
        RebuildReason::FormatVersion,
        RebuildReason::UnverifiedFormatVersion,
        RebuildReason::SnapshotFormat,
        RebuildReason::Builder,
        RebuildReason::ContentRules,
        RebuildReason::Decoding(Artifact::Meta),
        RebuildReason::Decoding(Artifact::Current),
        RebuildReason::Decoding(Artifact::Overlay),
        RebuildReason::Decoding(Artifact::ManifestCopy),
        RebuildReason::ManifestFingerprint,
    ];

    /// A fixed snake_case name (logs, tests).
    pub fn as_str(self) -> &'static str {
        match self {
            RebuildReason::FormatVersion => "format_version",
            RebuildReason::UnverifiedFormatVersion => "format_version_unverified",
            RebuildReason::SnapshotFormat => "snapshot_format",
            RebuildReason::Builder => "builder",
            RebuildReason::ContentRules => "content_rules",
            RebuildReason::Decoding(Artifact::Meta) => "decoding_meta",
            RebuildReason::Decoding(Artifact::Current) => "decoding_current",
            RebuildReason::Decoding(Artifact::Overlay) => "decoding_overlay",
            RebuildReason::Decoding(Artifact::ManifestCopy) => "decoding_manifest_copy",
            RebuildReason::ManifestFingerprint => "manifest_fingerprint",
        }
    }
}

impl RebuildReason {
    /// Whether no checksum vouches for the bytes this refusal read, so
    /// damage cannot be ruled out: an unknown segment version whose
    /// header CRC passes under no known layout, and anything read from
    /// `CURRENT`, which has no checksum (its format string, its shape).
    /// The daemon still rebuilds (the rebuild reads the mirrors, not these
    /// bytes) but keeps the old directory for the operator and logs at
    /// error (`index_rebuild_kept_old`); it never removes it itself.
    pub fn keeps_old(self) -> bool {
        matches!(
            self,
            RebuildReason::UnverifiedFormatVersion
                | RebuildReason::SnapshotFormat
                | RebuildReason::Decoding(Artifact::Current)
        )
    }
}

/// The error (attached as context, or the root) that marks an index
/// another release or builder wrote. Its text keeps the contract phrase
/// "rebuild the index" (contracts §12) for operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedsRebuild(pub RebuildReason);

impl fmt::Display for NeedsRebuild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the index was written by another lanternfish release or builder ({}); \
             rebuild the index",
            self.0.as_str()
        )
    }
}

impl std::error::Error for NeedsRebuild {}

/// The [`RebuildReason`] of `e`, if any layer of it is a [`NeedsRebuild`]:
/// as context (anyhow walks context layers) or as a `source`.
pub fn needs_rebuild(e: &anyhow::Error) -> Option<RebuildReason> {
    if let Some(n) = e.downcast_ref::<NeedsRebuild>() {
        return Some(n.0);
    }
    e.chain()
        .find_map(|c| c.downcast_ref::<NeedsRebuild>())
        .map(|n| n.0)
}

/// Mark `e` as a refusal for `reason`.
pub(crate) fn refuse(reason: RebuildReason, e: anyhow::Error) -> anyhow::Error {
    e.context(NeedsRebuild(reason))
}

/// Decode `bytes` as JSON of `T`. Valid JSON the type rejects is a
/// [`NeedsRebuild`] for `artifact`; anything else (not JSON, cut short) is
/// an ordinary error. Both carry "decoding {what}".
pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    artifact: Artifact,
    what: impl fmt::Display,
) -> anyhow::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        let data = e.classify() == serde_json::error::Category::Data;
        let err = anyhow::Error::new(e).context(format!("decoding {what}"));
        if data {
            refuse(RebuildReason::Decoding(artifact), err)
        } else {
            err
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn found_as_context_and_as_source_at_any_depth() {
        let root = refuse(RebuildReason::Builder, anyhow::anyhow!("detail"))
            .context("opening base segment x")
            .context("no servable index");
        assert_eq!(needs_rebuild(&root), Some(RebuildReason::Builder));
        let text = format!("{root:#}");
        assert!(text.contains("rebuild the index"), "{text}");
        assert!(text.contains("detail"), "{text}");

        let as_root =
            anyhow::Error::new(NeedsRebuild(RebuildReason::FormatVersion)).context("outer");
        assert_eq!(needs_rebuild(&as_root), Some(RebuildReason::FormatVersion));

        #[derive(Debug)]
        struct Wrap(NeedsRebuild);
        impl fmt::Display for Wrap {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("wrapped")
            }
        }
        impl std::error::Error for Wrap {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let as_source = anyhow::Error::new(Wrap(NeedsRebuild(RebuildReason::SnapshotFormat)));
        assert_eq!(
            needs_rebuild(&as_source),
            Some(RebuildReason::SnapshotFormat)
        );
    }

    #[test]
    fn text_alone_is_not_a_refusal() {
        let e = anyhow::anyhow!("rebuild the index without globs").context("x");
        assert_eq!(needs_rebuild(&e), None);
        let e: anyhow::Result<()> = Err(anyhow::anyhow!("a")).context("rebuild it");
        assert_eq!(needs_rebuild(&e.unwrap_err()), None);
    }

    #[test]
    fn json_data_errors_need_a_rebuild_and_syntax_errors_stay_loud() {
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        enum E {
            A,
        }
        let e = decode_json::<E>(br#""B""#, Artifact::Overlay, "x").unwrap_err();
        assert_eq!(
            needs_rebuild(&e),
            Some(RebuildReason::Decoding(Artifact::Overlay))
        );
        for bad in [&br#""A"#[..], b"{", b"\x00", b""] {
            let e = decode_json::<E>(bad, Artifact::Overlay, "x").unwrap_err();
            assert_eq!(needs_rebuild(&e), None, "{e:#}");
            assert!(format!("{e:#}").contains("decoding x"));
        }
    }
}
