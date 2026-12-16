//! Lane **oracle**: the blob materializer, the primary ripgrep oracle, the
//! independent GNU `grep -P` oracle, and the three-way comparison; and
//! [`history`], the history oracles O1 to O4 (`design/history.md` §3.2).
//!
//! # How an oracle answers a query
//!
//! 1. [`materialize`](materialize::materialize) walks the manifest with
//!    [`lanternfish_core::walk_manifest`], so the skip rules are exactly
//!    the oracle's [`lanternfish_core::SkipRules`] (the same value the engine
//!    under test is given), and writes every unique `Index`
//!    blob once to a content-addressed [`BlobStore`]
//!    (`<root>/<algo>/<aa>/<oid>`), plus a [`ReverseIndex`] from each blob to
//!    its `(repo, ref, path)` occurrences.
//! 2. The tool searches the blob files of every candidate blob (blobs with an
//!    occurrence that passes the query's `filters`), in batches.
//! 3. Each `(blob, line)` hit is expanded through the reverse index into one
//!    [`lanternfish_core::Hit`] per occurrence that passes the filters.
//! 4. With an effective k, all lines of the first `min(k, groups)` groups
//!    (canonical order) are kept and the result is marked `KLimit`.
//!
//! # Line-number convention (identical to `lanternfish_core::split_lines`)
//!
//! Both tools number lines by `\n` only, 1-based, and match each line
//! without its `\n`:
//! - CRLF: the `\r` stays in the line, so `foo$` does not match `foo\r\n`
//!   (rg runs with `--no-crlf`; grep's `$` is the end of the `\n`-delimited
//!   line in the C locale);
//! - a final line without `\n` is a line; a trailing `\n` does not start an
//!   extra one; an empty file has no lines;
//! - one hit per matching line; long lines (100 kB+) are searched whole;
//! - text mode always (`rg --text`, `grep --text`), so a NUL past the 8 KiB
//!   binary probe never hides a match; rg also gets `--encoding none`, so
//!   content is never transcoded (not even after a BOM).
//!
//! `line_text`, when requested, is re-read from the blob with `split_lines`,
//! not taken from tool output.
//!
//! # Storage
//!
//! The [`RgOracle`] and [`GrepOracle`] engines keep everything under their
//! `index_dir`: `index_dir/blobs/` and `index_dir/occurrences.jsonl`. Only
//! the `lanternfish-oracle` CLI uses the shared `<data>/blobs/` store, with the
//! reverse index at `<data>/blobs/occurrences/<tier>.jsonl`.
//!
//! Truth sets are stored compactly by [`truth`] (format version 2): per
//! `(repo, ref, path)` group, delta-encoded line numbers, zstd-compressed,
//! with a hit count and a canonical BLAKE3 digest in a JSON sidecar keyed on
//! every input that can change the answer. [`guard::DiskGuard`] stops a long
//! run cleanly before the data volume or the truth cache fills up.
//!
//! # Independence
//!
//! [`GrepOracle`] never touches the `regex` crate: literals go to `grep -F`,
//! regexes are translated by [`pcre::to_pcre2`] (which uses regex-syntax only
//! as a parser) and run by PCRE2. It shares with [`RgOracle`] only the core
//! walk/skip rules, the blob store, the reverse index and `HitSet`.

use std::path::Path;

use lanternfish_core::{Engine, IndexStats, Manifest, Query, SearchOpts, SearchResult};

pub mod compare;
pub mod gitgrep;
pub mod guard;
pub mod history;
pub mod materialize;
pub mod oracle;
pub mod pcre;
pub mod store;
pub mod tool;
pub mod truth;

pub use compare::{EngineCheck, Status, Summary, ThreeWay, compare};
pub use materialize::{Materialized, ReverseIndex};
pub use oracle::{ExternalOracle, Grouped, Loaded};
pub use store::BlobStore;
pub use tool::Tool;
pub use truth::{Digest, SetSummary, TruthCache, TruthKind, TruthMeta};

/// Label for every latency the oracle prints (defined in core).
pub use lanternfish_core::NON_GATING_LABEL;

macro_rules! oracle_engine {
    ($(#[$doc:meta])* $name:ident, $tool:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone)]
        pub struct $name {
            inner: ExternalOracle,
        }

        impl $name {
            /// A new, unindexed oracle under
            /// [`lanternfish_core::SkipRules::LEGACY_D2`] (the frozen
            /// evaluation rules; other rules with `with_rules`).
            pub fn legacy_d2() -> Self {
                Self { inner: ExternalOracle::new($tool, lanternfish_core::SkipRules::LEGACY_D2) }
            }

            /// An oracle over an already materialized store and reverse
            /// index, built under `rules`.
            pub fn with_loaded(loaded: Loaded, rules: lanternfish_core::SkipRules) -> Self {
                Self { inner: ExternalOracle::with_loaded($tool, loaded, rules) }
            }

            /// The underlying oracle.
            pub fn inner(&self) -> &ExternalOracle {
                &self.inner
            }

            /// Materialize under `rules` instead.
            pub fn with_rules(mut self, rules: lanternfish_core::SkipRules) -> Self {
                self.inner.set_rules(rules);
                self
            }

            /// The underlying oracle, mutably (to set its batch timeout).
            pub fn inner_mut(&mut self) -> &mut ExternalOracle {
                &mut self.inner
            }
        }


        impl Engine for $name {
            fn name(&self) -> &str {
                $tool.name()
            }

            fn content_rules(&self) -> Option<&lanternfish_core::SkipRules> {
                Some(self.inner.rules())
            }

            fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
                self.inner.index(manifest, index_dir)
            }

            fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
                self.inner.open(manifest, index_dir)
            }

            fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
                self.inner.search(query, opts)
            }
        }
    };
}

oracle_engine!(
    /// Primary oracle: ripgrep (`--no-config -uuu --no-ignore --text
    /// --encoding none`, case pinned with `-s`/`-i`) given
    /// [`Query::effective_regex`] verbatim. Engine name `"rg"`.
    RgOracle,
    Tool::Rg
);

oracle_engine!(
    /// Independent oracle: GNU grep (`-F` for literals, `-P` / PCRE2 for
    /// regexes, `-i` when case-insensitive, `LC_ALL=C`). Shares no matching
    /// code with the `regex` crate. Engine name `"grep"`.
    GrepOracle,
    Tool::Grep
);
