//! Manifest generation from finished mirrors.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use lanternfish_core::git::GitRepo;
use lanternfish_core::manifest::MANIFEST_FORMAT_VERSION;
use lanternfish_core::{Manifest, RepoEntry};

use crate::mirror::{MirrorOptions, read_marker};
use crate::refs::select_refs;
use crate::tier::TierFile;

/// A repo left out of the manifest, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Excluded {
    /// Repo id.
    pub repo_id: String,
    /// Why it is not in the manifest.
    pub reason: String,
}

/// The outcome of building a manifest.
#[derive(Debug, Clone)]
pub struct BuiltManifest {
    /// The manifest (validated, sorted; mirror paths as given by the caller).
    pub manifest: Manifest,
    /// Repos in the tier file that are not in the manifest.
    pub excluded: Vec<Excluded>,
    /// For each included repo, how many heads+tags the mirror has in total.
    pub available_refs: Vec<(String, usize)>,
}

/// Build a manifest for `tier` from the mirrors under `opts.root`.
///
/// `manifest_dir` is the directory the manifest will be saved in; mirror
/// paths are written relative to it. Repos without a finished mirror
/// (missing, failed or quarantined) are excluded and reported.
pub fn build_manifest(
    tier: &TierFile,
    opts: &MirrorOptions,
    manifest_dir: &Path,
    max_refs: usize,
) -> Result<BuiltManifest> {
    let mut repos = Vec::new();
    let mut excluded = Vec::new();
    let mut available = Vec::new();
    for spec in &tier.repos {
        let dir = opts.final_path(spec)?;
        let marker = read_marker(&dir)?;
        if marker.is_none() {
            let reason = match read_marker(&opts.quarantine_path(spec)?)? {
                Some(q) => format!("quarantined: {:?}", q.state),
                None => "not mirrored".to_string(),
            };
            excluded.push(Excluded {
                repo_id: spec.repo_id.clone(),
                reason,
            });
            continue;
        }
        let git = GitRepo::open(&dir).with_context(|| spec.repo_id.clone())?;
        let Some(head) = git.head_ref()? else {
            excluded.push(Excluded {
                repo_id: spec.repo_id.clone(),
                reason: "HEAD is not a symbolic ref".into(),
            });
            continue;
        };
        let all = git.list_refs()?;
        let refs = if tier.all_refs {
            crate::refs::select_all_refs(&all, &head, max_refs)
        } else {
            select_refs(&all, &head, max_refs)
        };
        if refs.is_empty() {
            excluded.push(Excluded {
                repo_id: spec.repo_id.clone(),
                reason: format!("default branch {head} has no commit"),
            });
            continue;
        }
        available.push((spec.repo_id.clone(), all.len()));
        repos.push(RepoEntry {
            repo_id: spec.repo_id.clone(),
            host: spec.host.clone(),
            clone_url: spec.url.clone(),
            mirror_path: relative_path(manifest_dir, &dir)?,
            hash_algo: git.hash_algo(),
            default_branch: head,
            refs,
        });
    }
    let mut manifest = Manifest {
        format_version: MANIFEST_FORMAT_VERSION,
        tier: tier.name.clone(),
        repos,
    };
    manifest.sort();
    manifest.validate()?;
    Ok(BuiltManifest {
        manifest,
        excluded,
        available_refs: available,
    })
}

/// `to` expressed relative to the directory `from`. Both must be absolute
/// (or both relative to the same base) and free of `..` components.
pub fn relative_path(from: &Path, to: &Path) -> Result<PathBuf> {
    let (f, t) = (normal_components(from)?, normal_components(to)?);
    if from.is_absolute() != to.is_absolute() {
        bail!(
            "cannot relate {} and {}: one is absolute",
            from.display(),
            to.display()
        );
    }
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..f.len() {
        out.push("..");
    }
    for c in &t[common..] {
        out.push(c.as_os_str());
    }
    Ok(out)
}

fn normal_components(p: &Path) -> Result<Vec<Component<'_>>> {
    let comps: Vec<_> = p.components().filter(|c| *c != Component::CurDir).collect();
    if comps.contains(&Component::ParentDir) {
        bail!("path {} contains `..`", p.display());
    }
    Ok(comps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path(Path::new("/d/manifests"), Path::new("/d/mirrors/h/a.git")).unwrap(),
            PathBuf::from("../mirrors/h/a.git")
        );
        assert_eq!(
            relative_path(Path::new("/d"), Path::new("/d/x")).unwrap(),
            PathBuf::from("x")
        );
        assert!(relative_path(Path::new("/d/../e"), Path::new("/d")).is_err());
        assert!(relative_path(Path::new("d"), Path::new("/d")).is_err());
    }
}
