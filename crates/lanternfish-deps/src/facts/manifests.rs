//! Which manifests of an answer's scope were not read, or only in part.
//!
//! A direct dependency and a publication have a row only when the file
//! that declares them was read. A file that does not parse, is not UTF-8,
//! is over a cap or lost an entry leaves a parser note and no row, so an
//! answer that covers it has to say so, or "no row" reads as "not
//! declared". That holds for every answer, also for one that does not ask
//! for indirect packages ([`super::indirect`] covers those that do).
//!
//! A lockfile declares nothing and is not counted. Neither is an
//! expression that needs the build to run (`install_requires=read(...)`):
//! the file was read, and the note is in `lf_deps_dependencies`.
//!
//! **Visibility.** As in [`super::indirect`]: only snapshots the caller
//! sees are looked up, and only notes the file itself decides count.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::indirect::{
    Query, ecosystem_of, home, is_folder, is_lockfile, is_module_file, read_notes, refs_of,
};
use crate::model::{Ecosystem, ModuleRole};
use crate::parser::{basename, classify_role};
use crate::python_dotnet::is_requirements;
use crate::query::Visible;

/// The manifests that were not read in full.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnreadManifests {
    /// Every one, as `(repo, full ref, path)` in that order, with its
    /// ecosystem. All of them are the caller's to see.
    pub files: BTreeMap<(String, String, String), Ecosystem>,
}

impl UnreadManifests {
    /// Files per ecosystem name.
    pub fn by_ecosystem(&self) -> BTreeMap<&'static str, u64> {
        let mut n = BTreeMap::new();
        for e in self.files.values() {
            *n.entry(e.as_str()).or_default() += 1;
        }
        n
    }
}

/// The ecosystem whose packages the file `path` can declare; `None` for a
/// lockfile and for a file no parser reads.
fn declares(path: &str) -> Option<Ecosystem> {
    if basename(path) == ".gitmodules" {
        return Some(Ecosystem::GitSubmodule);
    }
    let e = ecosystem_of(path)?;
    let lock = is_lockfile(e, path)
        || matches!(
            basename(path),
            "gradle.lockfile" | "buildscript-gradle.lockfile"
        );
    (!lock).then_some(e)
}

/// Whether the module a caller names as `module` (a manifest path or a
/// folder) can take declarations from the file `path`: its own files, and
/// those of other folders that its build can read too.
fn bears_on(module: &str, e: Ecosystem, path: &str) -> bool {
    let at = home(e, path);
    if module == path || is_folder(module, at) {
        return true;
    }
    let named = declares(module).is_some();
    let folder = match named {
        true => home(e, module),
        false => module.trim_end_matches('/'),
    };
    let shared = !is_module_file(path);
    if folder == at {
        // Another module's manifest in the same folder is not this one's.
        return shared || !named;
    }
    let above = at.is_empty() || folder.starts_with(&format!("{at}/"));
    // A script, a catalog, a props file or a requirements file can be
    // included from any folder; one made for a test or an example is not.
    let included = shared
        && matches!(
            classify_role(path),
            ModuleRole::Primary | ModuleRole::BuildLogic
        );
    match e {
        // A parent, the root script or a workspace adds to its members.
        Ecosystem::Maven => above || included,
        Ecosystem::Cargo => above,
        Ecosystem::Nuget => included,
        Ecosystem::Pypi => included && is_requirements(path),
        _ => above && shared,
    }
}

/// The manifests that `vis` sees and any of `queries` covers which were
/// not read in full.
pub fn unread(conn: &Connection, queries: &[Query<'_>], vis: &Visible) -> Result<UnreadManifests> {
    let mut refs: BTreeMap<(String, String), Vec<&Query<'_>>> = BTreeMap::new();
    for q in queries {
        for r in refs_of(conn, q, vis)? {
            refs.entry(r).or_default().push(q);
        }
    }
    let mut out = UnreadManifests::default();
    let mut snap =
        conn.prepare_cached("SELECT id FROM snapshot WHERE repo_id = ?1 AND ref_name = ?2")?;
    for ((repo, name), queries) in &refs {
        let Some(sid) = snap
            .query_row(params![repo, name], |r| r.get::<_, i64>(0))
            .optional()?
        else {
            continue;
        };
        for p in &read_notes(conn, sid)?.cut {
            let Some(e) = declares(p) else { continue };
            let wanted = queries.iter().any(|q| {
                q.ecosystem.is_none_or(|x| x == e)
                    && match q.module {
                        Some(m) => bears_on(m, e, p),
                        None => q.include_nonprimary || classify_role(p) == ModuleRole::Primary,
                    }
            });
            if wanted {
                out.files.insert((repo.clone(), name.clone(), p.clone()), e);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lockfile_declares_nothing() {
        for p in [
            "package-lock.json",
            "a/yarn.lock",
            "Cargo.lock",
            "uv.lock",
            "gradle.lockfile",
            "buildscript-gradle.lockfile",
            "packages.lock.json",
            "README.md",
        ] {
            assert_eq!(declares(p), None, "{p}");
        }
        for (p, e) in [
            ("package.json", Ecosystem::Npm),
            ("packages.config", Ecosystem::Nuget),
            ("requirements.txt", Ecosystem::Pypi),
            ("gradle/libs.versions.toml", Ecosystem::Maven),
            (".gitmodules", Ecosystem::GitSubmodule),
        ] {
            assert_eq!(declares(p), Some(e), "{p}");
        }
    }

    #[test]
    fn a_named_module_is_told_of_its_own_files_and_those_above() {
        use Ecosystem::*;
        for (module, e, path, want) in [
            ("svc", Npm, "svc/package.json", true),
            ("svc/", Npm, "svc/package.json", true),
            ("svc/package.json", Npm, "svc/package.json", true),
            ("svc/package.json", Npm, "package.json", false),
            ("svc/package.json", Npm, "pnpm-workspace.yaml", true),
            ("svc/package.json", Npm, "other/package.json", false),
            ("svc/pom.xml", Maven, "pom.xml", true),
            ("svc/build.gradle", Maven, "gradle/libs.versions.toml", true),
            ("svc/pom.xml", Maven, "svc2/pom.xml", false),
            ("svc/Cargo.toml", Cargo, "Cargo.toml", true),
            ("src/App.csproj", Nuget, "Directory.Build.props", true),
            ("src/App.csproj", Nuget, "src/Other.csproj", false),
            ("src/App.csproj", Nuget, "src/packages.config", true),
            ("src", Nuget, "src/Other.csproj", true),
            ("svc/go.mod", Go, "go.work", true),
            ("src/App.csproj", Nuget, "eng/Versions.props", true),
            ("src/App.csproj", Nuget, "tests/bad/Versions.props", false),
            ("svc/pyproject.toml", Pypi, "requirements.txt", true),
            ("svc/pyproject.toml", Pypi, "pyproject.toml", false),
            ("pyproject.toml", Pypi, "requirements.txt", true),
        ] {
            assert_eq!(bears_on(module, e, path), want, "{module} {path}");
        }
    }
}
