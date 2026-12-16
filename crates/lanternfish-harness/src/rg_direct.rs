//! `rg-direct`: a harness-local ripgrep adapter.
//!
//! It was the stand-in while the oracle crate was a stub; the primary oracle
//! is now [`lanternfish_oracle::RgOracle`] (engine `rg`), and this adapter stays
//! as an extra cross-check engine. It materializes each unique
//! `Index` blob once under `index_dir/blobs/` (via core's
//! [`walk_manifest`], so it sees exactly the bytes and skip verdicts every
//! other lane sees), runs pinned ripgrep over that store with
//! [`Query::effective_regex`], and expands blob hits back to
//! `(repo, ref, path)` occurrences through the manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, bail};
use lanternfish_core::{
    BlobKey, Engine, HashAlgo, Hit, HitSet, IndexStats, Manifest, Query, SearchOpts, SearchResult,
    SearchStats, walk_manifest,
};
use serde::{Deserialize, Serialize};

use crate::topk::result_from_exhaustive;

/// Default pinned ripgrep (contract §0). `$LANTERNFISH_RG` overrides it.
pub const DEFAULT_RG: &str = "/opt/homebrew/bin/rg";

/// The ripgrep binary to use.
pub fn rg_binary() -> PathBuf {
    std::env::var_os("LANTERNFISH_RG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_RG))
}

/// One place a blob appears.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Place {
    repo: String,
    ref_name: String,
    path: String,
}

/// What `index` persists so `open` can reload without rebuilding.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Catalog {
    /// Every `Index` occurrence, keyed by blob.
    places: BTreeMap<BlobKey, Vec<Place>>,
    /// Total bytes of materialized blobs (what rg scans per query).
    content_bytes: u64,
    /// [`lanternfish_index::manifest_fingerprint`] of the manifest indexed;
    /// `open` refuses a different manifest (empty in catalogs written
    /// before this field existed, which therefore never reopen).
    #[serde(default)]
    manifest_fingerprint: String,
    /// [`provenance`] of the code that wrote the catalog; `open` refuses
    /// any other (or an unrecorded) one.
    #[serde(default)]
    provenance: String,
}

const CATALOG_FILE: &str = "rg-direct-catalog.json";

/// Version of this adapter's materializer and catalog. Bump it with any
/// change that could change what the catalog or the blob store holds.
const RG_DIRECT_VERSION: &str = "rg-direct-1";

/// What a catalog must record to be reopened: the adapter version and the
/// fingerprint of the evaluation rules ([`crate::EVAL_RULES`]).
fn provenance() -> String {
    format!(
        "{RG_DIRECT_VERSION}|skip_rules={}",
        crate::EVAL_RULES.fingerprint()
    )
}

/// The harness-local ripgrep engine (`rg-direct`).
#[derive(Debug, Default)]
pub struct RgDirectEngine {
    loaded: Option<(PathBuf, Catalog)>,
}

impl RgDirectEngine {
    /// A new, unindexed engine.
    pub fn new() -> Self {
        Self::default()
    }

    fn blobs_dir(index_dir: &Path) -> PathBuf {
        index_dir.join("blobs")
    }
}

impl Engine for RgDirectEngine {
    fn content_rules(&self) -> Option<&lanternfish_core::SkipRules> {
        Some(&crate::EVAL_RULES)
    }

    fn name(&self) -> &str {
        "rg-direct"
    }

    fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        let started = Instant::now();
        let blobs = Self::blobs_dir(index_dir);
        fs::create_dir_all(&blobs).with_context(|| format!("creating {}", blobs.display()))?;
        let mut catalog = Catalog {
            manifest_fingerprint: lanternfish_index::manifest_fingerprint(manifest),
            provenance: provenance(),
            ..Catalog::default()
        };
        let walk = walk_manifest(manifest, &crate::EVAL_RULES, |item| {
            if !item.verdict.is_indexed() {
                return Ok(());
            }
            let occ = item.occ;
            if let Some(content) = item.content {
                let dest = blobs.join(occ.blob.store_rel_path());
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                fs::write(&dest, content).with_context(|| format!("writing {}", dest.display()))?;
                catalog.content_bytes += content.len() as u64;
            }
            catalog
                .places
                .entry(occ.blob.clone())
                .or_default()
                .push(Place {
                    repo: occ.repo_id.clone(),
                    ref_name: occ.ref_name.clone(),
                    path: occ.path.clone(),
                });
            Ok(())
        })?;
        let catalog_path = index_dir.join(CATALOG_FILE);
        let json = serde_json::to_vec(&catalog)?;
        fs::write(&catalog_path, &json)
            .with_context(|| format!("writing {}", catalog_path.display()))?;
        let mut extra = BTreeMap::new();
        extra.insert("index_bytes_include_content".into(), true.into());
        let stats = IndexStats {
            elapsed: started.elapsed(),
            repos: walk.repos,
            refs: walk.refs,
            occurrences: walk.occurrences,
            indexed_occurrences: walk.indexed_occurrences,
            unique_blobs: walk.unique_blobs,
            content_bytes: walk.content_bytes,
            index_bytes: catalog.content_bytes + json.len() as u64,
            skipped: walk.skipped,
            extra,
        };
        self.loaded = Some((index_dir.to_path_buf(), catalog));
        Ok(stats)
    }

    fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
        let path = index_dir.join(CATALOG_FILE);
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let catalog: Catalog = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        let want = lanternfish_index::manifest_fingerprint(manifest);
        if catalog.manifest_fingerprint != want {
            bail!(
                "{} was built for manifest {:?}, not {want:?}; rebuild it (drop --reuse-index)",
                path.display(),
                catalog.manifest_fingerprint
            );
        }
        let want = provenance();
        if catalog.provenance != want {
            bail!(
                "{} was built under other skip rules or adapter code ({:?}, now {want:?}); \
                 rebuild it (drop --reuse-index)",
                path.display(),
                catalog.provenance
            );
        }
        self.loaded = Some((index_dir.to_path_buf(), catalog));
        Ok(())
    }

    fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        let started = Instant::now();
        let Some((index_dir, catalog)) = &self.loaded else {
            bail!("rg-direct: search before index/open");
        };
        let mut stats = SearchStats::default();
        let mut hits = HitSet::new();
        if query.filters.repo.as_ref().is_some_and(Vec::is_empty) || catalog.places.is_empty() {
            stats.elapsed = started.elapsed();
            return Ok(result_from_exhaustive(hits, query, opts, stats));
        }
        let blobs = Self::blobs_dir(index_dir);
        let out = run_rg(&blobs, &query.effective_regex())?;
        let mut matched: BTreeSet<BlobKey> = BTreeSet::new();
        for rec in parse_rg_output(&out)? {
            let key = blob_key_from_store_path(&blobs, rec.path)?;
            let Some(places) = catalog.places.get(&key) else {
                bail!("rg-direct: rg reported a blob not in the catalog: {key}");
            };
            matched.insert(key);
            let text = opts
                .include_line_text
                .then(|| String::from_utf8_lossy(rec.line).into_owned());
            for p in places
                .iter()
                .filter(|p| query.filters.matches_repo(&p.repo))
            {
                hits.insert(Hit {
                    repo: p.repo.clone(),
                    ref_name: p.ref_name.clone(),
                    path: p.path.clone(),
                    line_number: rec.line_number,
                    line_text: text.clone(),
                });
            }
        }
        stats.candidates = Some(catalog.places.len() as u64);
        stats.matched_docs = Some(matched.len() as u64);
        stats.bytes_scanned = Some(catalog.content_bytes);
        stats.elapsed = started.elapsed();
        Ok(result_from_exhaustive(hits, query, opts, stats))
    }
}

/// Run pinned ripgrep over `dir` and return raw stdout.
///
/// Flags follow contract §3: `--no-config` (no injected `--smart-case`),
/// `-a` (text mode: a NUL after the probe must not hide matches),
/// `--encoding none` (bytes, never transcoded), `--case-sensitive` so the
/// inline `(?-u)`/`(?i-u)` flags alone decide case, `--no-ignore --hidden`
/// so nothing in the store is filtered, and `LC_ALL=C`.
fn run_rg(dir: &Path, regex: &str) -> anyhow::Result<Vec<u8>> {
    // TODO: stream stdout instead of buffering it; common queries on T1+
    // produce very large outputs.
    let rg = rg_binary();
    let out = Command::new(&rg)
        .env_remove("RIPGREP_CONFIG_PATH")
        .env("LC_ALL", "C")
        .args([
            "--no-config",
            "-a",
            "--encoding",
            "none",
            "--case-sensitive",
            "--no-ignore",
            "--hidden",
            "--line-number",
            "--with-filename",
            "--no-heading",
            "--null",
            "--color",
            "never",
            "-e",
        ])
        .arg(regex)
        .arg("--")
        .arg(dir)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", rg.display()))?;
    match out.status.code() {
        Some(0) | Some(1) => Ok(out.stdout),
        _ => bail!(
            "{} failed ({}): {}",
            rg.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// One `path\0line:content` record of `rg --null --line-number` output.
#[derive(Debug, PartialEq, Eq)]
struct RgRecord<'a> {
    path: &'a [u8],
    line_number: u64,
    line: &'a [u8],
}

/// Parse `rg --null --line-number --with-filename --no-heading` output.
///
/// Content may hold NUL bytes or colons, so each record splits on the
/// *first* NUL (end of path) and then the first `:` (end of line number).
/// Content cannot hold `\n`: rg reports lines, and patterns cannot match one.
fn parse_rg_output(out: &[u8]) -> anyhow::Result<Vec<RgRecord<'_>>> {
    let mut recs = Vec::new();
    let body = out.strip_suffix(b"\n").unwrap_or(out);
    if body.is_empty() {
        return Ok(recs);
    }
    for rec in body.split(|&b| b == b'\n') {
        let nul = rec.iter().position(|&b| b == 0).with_context(|| {
            format!("rg record without NUL: {:?}", String::from_utf8_lossy(rec))
        })?;
        let (path, rest) = (&rec[..nul], &rec[nul + 1..]);
        let colon = rest
            .iter()
            .position(|&b| b == b':')
            .context("rg record without line number")?;
        let line_number = std::str::from_utf8(&rest[..colon])
            .ok()
            .and_then(|s| s.parse().ok())
            .context("rg record with a bad line number")?;
        recs.push(RgRecord {
            path,
            line_number,
            line: &rest[colon + 1..],
        });
    }
    Ok(recs)
}

/// Map `<blobs>/<algo>/<aa>/<oid>` back to its [`BlobKey`].
fn blob_key_from_store_path(blobs: &Path, path: &[u8]) -> anyhow::Result<BlobKey> {
    let path = std::str::from_utf8(path).context("non-UTF-8 blob store path")?;
    let rel = Path::new(path)
        .strip_prefix(blobs)
        .with_context(|| format!("rg path {path:?} outside {}", blobs.display()))?;
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    let [algo, _fanout, oid] = parts.as_slice() else {
        bail!("unexpected blob store path {path:?}");
    };
    let algo: HashAlgo = algo.parse()?;
    Ok(BlobKey::new(algo, oid)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_requires_the_same_manifest_and_provenance() {
        let tmp = tempfile::tempdir().unwrap();
        let m = lanternfish_core::fixtures::build(&tmp.path().join("fx")).unwrap();
        let dir = tmp.path().join("idx");
        fs::create_dir_all(&dir).unwrap();
        RgDirectEngine::new().index(&m, &dir).unwrap();
        // Unchanged: reopens.
        RgDirectEngine::new().open(&m, &dir).unwrap();
        let path = dir.join(CATALOG_FILE);
        let mut cat: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(cat["provenance"], provenance());
        // Other skip rules or adapter code, or a catalog from before the
        // field existed: refused.
        for stale in [Some("rg-direct-0|skip_rules=old"), None] {
            match stale {
                Some(v) => cat["provenance"] = v.into(),
                None => {
                    cat.as_object_mut().unwrap().remove("provenance");
                }
            }
            fs::write(&path, serde_json::to_vec(&cat).unwrap()).unwrap();
            let err = format!("{:#}", RgDirectEngine::new().open(&m, &dir).unwrap_err());
            assert!(err.contains("skip rules"), "{err}");
        }
    }

    #[test]
    fn parses_records_with_nul_and_colon_in_content() {
        let out = b"/b/sha1/ab/x\x0012:a:b\x00c\n/b/sha1/cd/y\x001:\n";
        let recs = parse_rg_output(out).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].line_number, 12);
        assert_eq!(recs[0].line, b"a:b\x00c");
        assert_eq!(recs[1].line, b"");
        assert!(parse_rg_output(b"").unwrap().is_empty());
        assert!(parse_rg_output(b"no-nul-here\n").is_err());
    }

    #[test]
    fn maps_store_paths_to_keys() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let p = format!("/d/blobs/sha1/01/{oid}");
        let k = blob_key_from_store_path(Path::new("/d/blobs"), p.as_bytes()).unwrap();
        assert_eq!(k.oid(), oid);
        assert!(blob_key_from_store_path(Path::new("/elsewhere"), p.as_bytes()).is_err());
    }
}
