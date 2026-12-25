//! Citation audit: does every fact in a built graph cite the line that
//! declares it?
//!
//! The deps queries cite each fact as `repo@ref:path#Lline`. This module
//! re-reads every cited blob (by the `blob_oid` stored with the row, through
//! the hardened [`lanternfish_core::GitRepo`] reader) and checks, for every
//! publication, dependency and module row:
//!
//! - the row has a line ([`Kind::NoLine`] otherwise);
//! - the line exists in the blob ([`Kind::PastEnd`]);
//! - the line names the fact ([`Kind::NameNotOnLine`]): it contains the
//!   row's name or its raw (as-written) name, in one of the forms the
//!   ecosystem writes it ([`needles`]): a Maven coordinate's artifactId, the
//!   id inside a Gradle `id("x")` / `project(":x")` notation, the Kotlin DSL
//!   `kotlin("x")` shorthand, or the file stem of an MSBuild project path.
//!   npm and NuGet names compare case-insensitively, Cargo treats `-` and
//!   `_` as equal, and PyPI treats `-`, `_` and `.` as equal (their
//!   registries do); Gradle `'` quotes compare as `"` and Kotlin backticks
//!   are dropped. Nothing looser: no window of nearby lines and no
//!   "anywhere in the file".
//!
//! Diagnostics are not facts and are not audited. A module row with no name
//! (an aggregator or workspace root) cannot name itself on a line; it is
//! counted as [`Kind::Unnamed`] when it also has no line, and checked for
//! existence only when it has one.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result};
use lanternfish_core::{GitRepo, Manifest};
use rusqlite::Connection;
use serde::Serialize;

/// What is wrong with one row's citation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// The row has no line: the cite is file-only.
    NoLine,
    /// The cited line is past the end of the blob.
    PastEnd,
    /// The cited line does not contain the fact's name.
    NameNotOnLine,
    /// The cited blob is missing from the mirror.
    BlobMissing,
    /// A module with neither a name nor a line (aggregator / workspace root
    /// implied by the file's existence).
    Unnamed,
}

impl Kind {
    /// Kebab-case label.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::NoLine => "no-line",
            Kind::PastEnd => "past-end",
            Kind::NameNotOnLine => "name-not-on-line",
            Kind::BlobMissing => "blob-missing",
            Kind::Unnamed => "unnamed",
        }
    }
}

/// (table, ecosystem, build system).
pub type Bucket = (String, String, String);

/// One failing row.
#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    /// `publication`, `dependency` or `module`.
    pub table: String,
    /// Ecosystem of the row.
    pub ecosystem: String,
    /// Build system of the row's module.
    pub build_system: String,
    /// What is wrong.
    pub kind: Kind,
    /// The citation as the queries print it.
    pub cite: String,
    /// The row's name (and raw name, when it differs).
    pub name: String,
    /// `source` of a dependency row.
    pub source: Option<String>,
    /// The cited line's text (trimmed, at most 160 chars), when it exists.
    pub text: Option<String>,
}

/// The audit of one graph.
#[derive(Debug, Default, Serialize)]
pub struct Audit {
    /// Rows checked, per bucket.
    pub checked: BTreeMap<String, usize>,
    /// Failing rows, per bucket and kind.
    pub failed: BTreeMap<String, BTreeMap<Kind, usize>>,
    /// Every failing row.
    pub failures: Vec<Failure>,
}

impl Audit {
    /// Rows checked in total.
    pub fn total(&self) -> usize {
        self.checked.values().sum()
    }

    /// Failing rows of these kinds (all kinds when empty).
    pub fn failing(&self, kinds: &[Kind]) -> usize {
        self.failures
            .iter()
            .filter(|f| kinds.is_empty() || kinds.contains(&f.kind))
            .count()
    }

    /// A Markdown table: bucket, rows, then one column per failure kind.
    pub fn markdown(&self) -> String {
        let kinds = [
            Kind::NoLine,
            Kind::PastEnd,
            Kind::NameNotOnLine,
            Kind::BlobMissing,
            Kind::Unnamed,
        ];
        let mut s = String::from("| table / ecosystem / build | rows | ok |");
        for k in kinds {
            s.push_str(&format!(" {} |", k.as_str()));
        }
        s.push_str("\n|---|---:|---:|");
        for _ in kinds {
            s.push_str("---:|");
        }
        s.push('\n');
        for (b, n) in &self.checked {
            let f = self.failed.get(b);
            let bad: usize = f.map_or(0, |m| m.values().sum());
            s.push_str(&format!("| {b} | {n} | {} |", n - bad));
            for k in kinds {
                s.push_str(&format!(
                    " {} |",
                    f.and_then(|m| m.get(&k)).copied().unwrap_or(0)
                ));
            }
            s.push('\n');
        }
        let bad = self.failing(&[]);
        s.push_str(&format!(
            "| **all** | {} | {} | | | | | |\n",
            self.total(),
            self.total() - bad
        ));
        s
    }
}

struct Row {
    table: &'static str,
    ecosystem: String,
    build_system: String,
    repo: String,
    ref_name: String,
    path: String,
    line: Option<u32>,
    blob_oid: String,
    name: Option<String>,
    raw_name: Option<String>,
    source: Option<String>,
}

const ROWS: &str = "
SELECT 'publication', p.ecosystem, m.build_system, s.repo_id, s.ref_name, p.path, p.line,
       p.blob_oid, p.name, NULL, NULL
  FROM publication p JOIN module m ON m.id = p.module_id JOIN snapshot s ON s.id = p.snapshot_id
UNION ALL
SELECT 'dependency', d.ecosystem, m.build_system, s.repo_id, s.ref_name, d.path, d.line,
       d.blob_oid, d.name, d.raw_name, d.source
  FROM dependency d JOIN module m ON m.id = d.module_id JOIN snapshot s ON s.id = d.snapshot_id
UNION ALL
SELECT 'module', m.ecosystem, m.build_system, s.repo_id, s.ref_name, m.cite_path, m.line,
       m.blob_oid, m.name, NULL, NULL
  FROM module m JOIN snapshot s ON s.id = m.snapshot_id
ORDER BY 4, 8";

/// Audit every publication, dependency and module row of `conn`, reading
/// blobs from the mirrors `manifest` names.
pub fn audit(conn: &Connection, manifest: &Manifest) -> Result<Audit> {
    let mut st = conn.prepare(ROWS)?;
    let rows = st
        .query_map([], |r| {
            let table: String = r.get(0)?;
            Ok(Row {
                table: match table.as_str() {
                    "publication" => "publication",
                    "dependency" => "dependency",
                    _ => "module",
                },
                ecosystem: r.get(1)?,
                build_system: r.get(2)?,
                repo: r.get(3)?,
                ref_name: r.get(4)?,
                path: r.get(5)?,
                line: r.get(6)?,
                blob_oid: r.get(7)?,
                name: r.get(8)?,
                raw_name: r.get(9)?,
                source: r.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Audit::default();
    let mut cur_repo = String::new();
    let mut reader = None;
    let mut blobs: HashMap<String, Option<Vec<String>>> = HashMap::new();
    for r in rows {
        let bucket = format!("{} / {} / {}", r.table, r.ecosystem, r.build_system);
        *out.checked.entry(bucket.clone()).or_default() += 1;
        if r.repo != cur_repo {
            cur_repo.clone_from(&r.repo);
            blobs.clear();
            let entry = manifest
                .repo(&r.repo)
                .with_context(|| format!("{} is not in the manifest", r.repo))?;
            let git = GitRepo::open(&entry.mirror_path)
                .with_context(|| format!("open mirror for {}", r.repo))?;
            reader = Some(git.blob_reader()?);
        }
        let kind = if r.line.is_none() {
            Some(if r.table == "module" && r.name.is_none() {
                Kind::Unnamed
            } else {
                Kind::NoLine
            })
        } else {
            None
        };
        let mut text = None;
        let kind = kind.or_else(|| {
            let l = r.line? as usize;
            let lines = blobs.entry(r.blob_oid.clone()).or_insert_with(|| {
                reader
                    .as_mut()
                    .and_then(|rd| rd.read(&r.blob_oid).ok().flatten())
                    .map(|b| {
                        String::from_utf8_lossy(&b)
                            .lines()
                            .map(str::to_string)
                            .collect()
                    })
            });
            let Some(lines) = lines else {
                return Some(Kind::BlobMissing);
            };
            let Some(t) = l.checked_sub(1).and_then(|i| lines.get(i)) else {
                return Some(Kind::PastEnd);
            };
            text = Some(t.trim().chars().take(160).collect::<String>());
            let names: Vec<&str> = [r.name.as_deref(), r.raw_name.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            if names.is_empty() || line_names(t, &r.ecosystem, &names) {
                None
            } else {
                Some(Kind::NameNotOnLine)
            }
        });
        let Some(kind) = kind else { continue };
        *out.failed
            .entry(bucket)
            .or_default()
            .entry(kind)
            .or_default() += 1;
        let name = match (&r.name, &r.raw_name) {
            (Some(n), Some(raw)) if raw != n => format!("{n} (raw {raw})"),
            (Some(n), _) => n.clone(),
            (None, _) => String::new(),
        };
        out.failures.push(Failure {
            table: r.table.to_string(),
            ecosystem: r.ecosystem.clone(),
            build_system: r.build_system.clone(),
            kind,
            cite: crate::query::cite(&r.repo, &r.ref_name, &r.path, r.line),
            name,
            source: r.source,
            text,
        });
    }
    Ok(out)
}

/// The forms a name may be written in on its declaring line.
///
/// - Maven `group:artifact`: also the artifactId.
/// - A Gradle notation the parser synthesized as the raw name:
///   `id("x")` -> `x`, `project(":a:b")` -> `:a:b` and `b`; a Kotlin
///   plugin id `org.jetbrains.kotlin.x` or library
///   `org.jetbrains.kotlin:kotlin-x` -> the DSL shorthand `kotlin("x")`.
/// - An MSBuild project path (`.csproj`, `.fsproj`, `.vbproj`, `.proj`):
///   also its file stem.
pub fn needles(ecosystem: &str, name: &str) -> Vec<String> {
    let mut v = vec![name.to_string()];
    let inner = |pre: &str| {
        name.strip_prefix(pre)
            .and_then(|r| r.strip_suffix("\")"))
            .map(str::to_string)
    };
    if let Some(x) = inner("id(\"") {
        v.push(x);
    }
    if let Some(x) = inner("project(\"") {
        if let Some((_, leaf)) = x.rsplit_once(':') {
            if !leaf.is_empty() {
                v.push(leaf.to_string());
            }
        }
        v.push(x);
    }
    if ecosystem == "maven" {
        let id = v.last().cloned().unwrap_or_default();
        for n in [name, id.as_str()] {
            if let Some((group, artifact)) = n.split_once(':') {
                v.push(artifact.to_string());
                if group == "org.jetbrains.kotlin" {
                    if let Some(k) = artifact.strip_prefix("kotlin-") {
                        v.push(format!("kotlin(\"{k}\""));
                    }
                }
            }
            if let Some(k) = n
                .split(':')
                .next()
                .and_then(|g| g.strip_prefix("org.jetbrains.kotlin."))
            {
                v.push(format!("kotlin(\"{k}\")"));
            }
        }
    }
    let lower = name.to_ascii_lowercase();
    if [".csproj", ".fsproj", ".vbproj", ".proj"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if let Some((stem, _)) = file.rsplit_once('.') {
            v.push(stem.to_string());
        }
    }
    v.retain(|x| !x.is_empty());
    v
}

/// Whether `line` contains one of `names` in one of its [`needles`] forms,
/// under the ecosystem's name equivalence.
pub fn line_names(line: &str, ecosystem: &str, names: &[&str]) -> bool {
    let fold = |s: &str| -> String {
        match ecosystem {
            "pypi" => {
                let mut o = String::with_capacity(s.len());
                for c in s.chars() {
                    let c = if matches!(c, '_' | '.') { '-' } else { c };
                    if c == '-' && o.ends_with('-') {
                        continue;
                    }
                    o.extend(c.to_lowercase());
                }
                o
            }
            "cargo" => s.replace('_', "-"),
            // Groovy quotes strings with `'` and Kotlin escapes identifiers
            // with backticks; the parser's raw names use neither.
            "maven" => s.replace('\'', "\"").replace('`', ""),
            "npm" | "nuget" => s.to_lowercase(),
            _ => s.to_string(),
        }
    };
    // Whitespace is not part of any name: compare with it removed, so a
    // normalized expression (`a.map{it.x}`) matches as written (`a.map { it.x }`).
    let squash = |s: &str| -> String { fold(s).split_whitespace().collect() };
    let hay = squash(line);
    names.iter().any(|n| {
        needles(ecosystem, n)
            .iter()
            .any(|x| hay.contains(&squash(x)))
    })
}

/// Test helper: every publication and dependency of `out`, and every named
/// module with a line, cites a line of a `spec` file that names it
/// ([`line_names`]), except rows `exempt(name, line)` accepts (a file-only
/// publication or dependency cite is offered with `line == ""` and panics
/// unless exempt). Returns the rows checked.
#[cfg(test)]
pub(crate) fn assert_cites_name(
    spec: &[(&str, &str)],
    out: &crate::parser::ParseOutput,
    exempt: impl Fn(&str, &str) -> bool,
) -> usize {
    let text = |path: &str| {
        spec.iter()
            .find(|(p, _)| *p == path)
            .map(|(_, t)| *t)
            .unwrap_or_else(|| panic!("no fixture file {path}"))
    };
    let eco = |e: crate::model::Ecosystem| crate::store::kebab(&e);
    let rows = out
        .publications
        .iter()
        .map(|p| {
            (
                &p.provenance,
                eco(p.coordinate.ecosystem),
                p.coordinate.name.clone(),
                None,
            )
        })
        .chain(out.dependencies.iter().map(|d| {
            (
                &d.provenance,
                eco(d.coordinate.ecosystem),
                d.coordinate.name.clone(),
                Some(d.raw_name.clone()),
            )
        }))
        .chain(
            out.modules
                .iter()
                .filter(|m| m.provenance.line.is_some())
                .filter_map(|m| Some((&m.provenance, eco(m.ecosystem), m.name.clone()?, None))),
        );
    let mut n = 0;
    for (prov, eco, name, raw_name) in rows {
        let Some(l) = prov.line else {
            // A file-only cite passes only when `exempt` accepts it with an
            // empty line.
            assert!(exempt(&name, ""), "{name}: file-only cite {}", prov.path);
            continue;
        };
        let line = text(&prov.path)
            .lines()
            .nth(l as usize - 1)
            .unwrap_or_else(|| panic!("{name}: {}#L{l} is past the end", prov.path));
        if exempt(&name, line) {
            continue;
        }
        let names: Vec<&str> = std::iter::once(name.as_str())
            .chain(raw_name.as_deref())
            .collect();
        assert!(
            line_names(line, &eco, &names),
            "{name} ({raw_name:?}) cites {}#L{l}: {line:?}",
            prov.path
        );
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::line_names;

    #[test]
    fn name_matching() {
        assert!(line_names(
            "<artifactId>okhttp</artifactId>",
            "maven",
            &["com.squareup.okhttp3:okhttp"]
        ));
        assert!(!line_names(
            "<project xmlns=\"x\">",
            "maven",
            &["com.squareup.okhttp3:okhttp"]
        ));
        assert!(line_names(
            "requires = [\"Typing_Extensions>=4\"]",
            "pypi",
            &["typing-extensions"]
        ));
        assert!(line_names(
            "<PackageReference Include=\"Newtonsoft.Json\" />",
            "nuget",
            &["newtonsoft.json"]
        ));
        assert!(!line_names("[[package]]", "cargo", &["serde"]));
        assert!(line_names(
            "name = \"clap_derive\"",
            "cargo",
            &["clap-derive"]
        ));
        assert!(line_names(
            "kotlin(\"jvm\")",
            "maven",
            &[
                "org.jetbrains.kotlin.jvm:org.jetbrains.kotlin.jvm.gradle.plugin",
                "id(\"org.jetbrains.kotlin.jvm\")"
            ]
        ));
        assert!(line_names(
            "implementation(kotlin(\"gradle-plugin\", version(\"kotlin\")))",
            "maven",
            &["org.jetbrains.kotlin:kotlin-gradle-plugin"]
        ));
        assert!(line_names(
            "id 'org.cyclonedx.bom' version '3.3.0'",
            "maven",
            &[
                "org.cyclonedx.bom:org.cyclonedx.bom.gradle.plugin",
                "id(\"org.cyclonedx.bom\")"
            ]
        ));
        assert!(line_names(
            "include(\":okhttp-sse\")",
            "maven",
            &["com.squareup.okhttp3:okhttp-sse"]
        ));
        assert!(line_names(
            "Include=\"..\\Polly.Core\\Polly.Core.csproj\" />",
            "nuget",
            &["polly.core", "../Polly.Core/Polly.Core.csproj"]
        ));
        assert!(!line_names("<ProjectReference", "nuget", &["polly.core"]));
        assert!(line_names(
            "implementation project(modulePrefix + 'library-core')",
            "maven",
            &["x:library-core", "project(modulePrefix+\"library-core\")"]
        ));
        assert!(line_names(
            "objectLayout(libs.java.`object`.layout)",
            "maven",
            &["org.openjdk.jol:jol-core", "libs.java.object.layout"]
        ));
    }
}
