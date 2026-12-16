//! `GET /v1/identity`: which corpus and which engine a server answers
//! from, as hashes and counts (design `thesis-test.md` §7.1). The eval
//! harness checks every arm against the sealed corpus before and during a
//! batch.
//!
//! - **Operator route, not a tool.** It is an authenticated HTTP route; no
//!   MCP tool reaches it, so an agent never sees it.
//! - **AllVisible only.** Every digest derives from every pinned ref, so
//!   under a restricted view it would carry facts about refs the principal
//!   cannot see. A server started with `--visibility` answers the fixed
//!   refusal [`refusal`] instead.
//! - **No names.** The record holds hashes, counts, versions and limits,
//!   never a repo id or ref name.
//!
//! Fields:
//! - `manifest_sha256`: SHA-256 of the `--manifest` file bytes the server
//!   loaded (`null` without `--manifest`: a generation's manifest copy is
//!   re-encoded, so its bytes never equal a sealed manifest file). Opening
//!   the index already checks that this manifest answers for it.
//! - `catalog_refs_digest`: [`refs_digest`] of the current snapshot's pins.
//! - `engine_refs_digest`: [`refs_digest`] of what the **engine** serves,
//!   read from the engine itself ([`crate::alt::SearchBackend::served_refs`]),
//!   restricted to catalog refs; for the lanternfish engine, the snapshot's
//!   pins (it indexes exactly those).
//! - `engine_refs_missing`: catalog refs the engine does not serve.
//! - `build`, `backend_config`: what built the server and how its engine is
//!   configured. `build.mcp_sdk` names the MCP SDK and its version.
//!   `backend_config.budget_profile` names a non-default `--budget-profile`
//!   (`eval` or `parity`, D81) and is absent under the default.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::core::Core;

/// What the server knows about itself at startup.
#[derive(Debug, Clone, Default)]
pub struct IdentityInfo {
    /// SHA-256 (hex) of the `--manifest` bytes, if one was given.
    pub manifest_sha256: Option<String>,
    /// The build: `git_commit` (from `LANTERNFISH_GIT_COMMIT` at compile
    /// time, if set) and `binary_sha256` (the running executable).
    pub build: Map<String, Value>,
    /// Whether every ref is visible to every principal (no
    /// `--visibility`). The route answers only then.
    pub all_visible: bool,
}

impl IdentityInfo {
    /// The info of this process: `manifest` is the `--manifest` path, if
    /// any; the executable is hashed once.
    pub fn of_process(manifest: Option<&Path>, all_visible: bool) -> anyhow::Result<Self> {
        let manifest_sha256 = manifest.map(sha256_file).transpose()?;
        let mut build = Map::new();
        build.insert(
            "git_commit".into(),
            option_env!("LANTERNFISH_GIT_COMMIT").map_or(Value::Null, Value::from),
        );
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| sha256_file(&p).ok());
        build.insert("binary_sha256".into(), exe.map_or(Value::Null, Value::from));
        build.insert("crate_version".into(), env!("CARGO_PKG_VERSION").into());
        build.insert("mcp_sdk".into(), mcp_sdk());
        Ok(IdentityInfo {
            manifest_sha256,
            build,
            all_visible,
        })
    }
}

/// The MCP SDK this binary links, as `{"name", "version"}` read from the
/// SDK itself, so it follows the `Cargo.lock` pin. The SDK owns the `/mcp`
/// protocol lifecycle and its error answers, so an evaluation run that
/// compares server builds records it.
pub fn mcp_sdk() -> Value {
    let i = rmcp::model::Implementation::from_build_env();
    json!({"name": i.name, "version": i.version})
}

/// SHA-256 (hex) of a file's bytes.
pub fn sha256_file(p: &Path) -> anyhow::Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// SHA-256 (hex) over the sorted, de-duplicated lines
/// `repo_id \t ref \t commit \n`. Portable across hosts and index formats:
/// it depends on the served pins only.
pub fn refs_digest<'a>(refs: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>) -> String {
    let lines: BTreeSet<String> = refs
        .into_iter()
        .map(|(r, n, c)| format!("{r}\t{n}\t{c}\n"))
        .collect();
    let mut h = Sha256::new();
    for l in &lines {
        h.update(l.as_bytes());
    }
    hex(&h.finalize())
}

/// The fixed refusal under a restricted view (and the body of the 404).
pub fn refusal() -> Value {
    json!({"error": {"code": "identity_unavailable",
                     "detail": "served only by a server without --visibility"}})
}

/// The identity record of `core` (see the module docs). The caller has
/// checked [`IdentityInfo::all_visible`].
pub fn identity(core: &Core, info: &IdentityInfo) -> Value {
    let catalog = core.catalog_pins();
    let catalog_digest = refs_digest(
        catalog
            .iter()
            .map(|(r, n, c)| (r.as_str(), n.as_str(), c.as_str())),
    );
    let mut cfg = Map::new();
    cfg.insert("arm".into(), core.toolset().arm().as_str().into());
    if let Some(p) = core.budget_profile().named() {
        // D81: a non-default `--budget-profile` only, so a default
        // server's record is unchanged.
        cfg.insert("budget_profile".into(), p.into());
    }
    let (backend, engine_digest, missing) = match core.alt_backend() {
        None => ("lanternfish", catalog_digest.clone(), 0usize),
        Some(alt) => {
            let keys: BTreeSet<(&str, &str)> = catalog
                .iter()
                .map(|(r, n, _)| (r.as_str(), n.as_str()))
                .collect();
            let served = alt.backend.served_refs();
            let served: Vec<&(String, String, String)> = served
                .iter()
                .filter(|(r, n, _)| keys.contains(&(r.as_str(), n.as_str())))
                .collect();
            let held: BTreeSet<(&str, &str)> = served
                .iter()
                .map(|(r, n, _)| (r.as_str(), n.as_str()))
                .collect();
            let digest = refs_digest(
                served
                    .iter()
                    .map(|(r, n, c)| (r.as_str(), n.as_str(), c.as_str())),
            );
            cfg.extend(alt.backend.identity_config());
            cfg.insert("alt_deadline_s".into(), alt.deadline.as_secs().into());
            (alt.backend.name(), digest, keys.len() - held.len())
        }
    };
    json!({
        "backend": backend,
        "manifest_sha256": info.manifest_sha256,
        "catalog_refs_digest": catalog_digest,
        "catalog_refs": catalog.len(),
        "engine_refs_digest": engine_digest,
        "engine_refs_missing": missing,
        "build": info.build,
        "backend_config": cfg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_order_free_and_line_exact() {
        let a = refs_digest([("r", "refs/heads/main", "c1"), ("s", "refs/tags/v1", "c2")]);
        let b = refs_digest([("s", "refs/tags/v1", "c2"), ("r", "refs/heads/main", "c1")]);
        assert_eq!(a, b);
        assert_ne!(a, refs_digest([("r", "refs/heads/main", "c1")]));
        assert_ne!(
            a,
            refs_digest([("r", "refs/heads/main", "c2"), ("s", "refs/tags/v1", "c2")])
        );
        // sha256 of the empty input.
        assert_eq!(
            refs_digest(std::iter::empty()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
