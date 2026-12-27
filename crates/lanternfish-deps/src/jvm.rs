//! JVM: Maven (`pom.xml`) and Gradle (`settings.gradle(.kts)`, build
//! scripts, precompiled convention plugins, `gradle.properties`,
//! `*.versions.toml` catalogs and `gradle.lockfile`).
//!
//! Both build tools produce and consume [`Ecosystem::Maven`] coordinates.
//! Nothing is evaluated (design §4.5): POMs go through a bounded XML reader,
//! catalogs through a bounded TOML-subset reader, and Groovy / Kotlin build
//! scripts through a tokenizer that only recognizes literal shapes. Every
//! construct that would need evaluation becomes a diagnostic, and every
//! coordinate that cannot be spelled out statically becomes a dependency
//! with [`Resolution::Unresolved`] and a reason.
//!
//! Maven parents outside the snapshot cannot be seen by
//! [`EcosystemParser::parse`], which runs on one snapshot. A driver that
//! wants in-corpus parents builds a [`PomIndex`] over every snapshot first
//! and runs [`JvmCorpusParser`] instead of [`JvmParser`].

pub(crate) mod gradle;
pub(crate) mod gradle_forms;
mod gradle_guards;
mod gradle_layout;
mod gradle_published;
mod gradle_reach;
pub(crate) mod gradle_receivers;
pub(crate) mod gradle_rows;
pub(crate) mod gradle_rules;
pub(crate) mod gradle_scripts;
mod gradle_tree;
mod gradle_unroll;
mod maven;
pub(crate) mod toml;
pub(crate) mod xml;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub use maven::{ParentRef, PomIndex, PomModel, RawDep, parse_pom};
pub(crate) use maven::{
    can_be_active, can_stand_for, maven_scope, max_naming, properties_in, tools,
};

use crate::model::{
    Constraint, Coordinate, DepSource, Dependency, DiagCode, Diagnostic, Ecosystem, Module,
    ModuleIdx, Provenance, Publication, Resolution, Scope, Severity,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, Limits, ParseInput, ParseOutput, ParserGroup,
    SourceFile, basename, detect_by_basename,
};

/// Maven + Gradle extractor. Maven parents are resolved inside the
/// snapshot only; see [`JvmCorpusParser`] for in-corpus parents.
#[derive(Debug, Default, Clone, Copy)]
pub struct JvmParser;

/// [`JvmParser`] plus a corpus-wide [`PomIndex`], so a `<parent>` (or an
/// imported BOM) published by another repo of the corpus contributes its
/// properties, `dependencyManagement` and inherited coordinates.
#[derive(Debug, Clone, Default)]
pub struct JvmCorpusParser {
    /// Every POM of the corpus, by `group:artifact`.
    pub index: Arc<PomIndex>,
}

impl JvmCorpusParser {
    /// A parser that consults `index` for parents not found in the snapshot.
    pub fn new(index: Arc<PomIndex>) -> Self {
        JvmCorpusParser { index }
    }
}

fn detect_jvm(paths: &[&str]) -> Vec<FileRequest> {
    let mut reqs = detect_by_basename(paths, |b| match b {
        "pom.xml" | "gradle.properties" => Some(FileKind::Manifest),
        "gradle.lockfile" | "buildscript-gradle.lockfile" => Some(FileKind::Lockfile),
        b if b.ends_with(".versions.toml") => Some(FileKind::Manifest),
        // Build, settings, convention and script-plugin files; parse()
        // decides which is which from the path.
        b if b.ends_with(".gradle") || b.ends_with(".gradle.kts") => Some(FileKind::Manifest),
        _ => None,
    });
    // The options of a Maven build.
    let config = |p: &&&str| crate::facts::maven::is_config(p);
    reqs.extend(paths.iter().filter(config).map(|p| FileRequest {
        path: (*p).to_string(),
        kind: FileKind::Manifest,
    }));
    // Build-logic Kotlin sources, for literal project-name tables such as
    // JUnit's `artifactGroup` (scanned, never compiled or evaluated).
    // With its Java and Groovy sources they also say whether a plugin
    // class or a helper adds dependencies.
    reqs.extend(
        paths
            .iter()
            .filter(|p| gradle::is_build_logic_source(p))
            .map(|p| FileRequest {
                path: (*p).to_string(),
                kind: FileKind::Manifest,
            }),
    );
    reqs
}

fn parse_jvm(input: &ParseInput<'_>, index: Option<&PomIndex>) -> ParseOutput {
    let mut out = Out::new(input.limits);
    let mut poms = Vec::new();
    let mut gradle_files = Vec::new();
    let mut options = Vec::new();
    for f in input.files {
        let text = match std::str::from_utf8(&f.bytes) {
            // A UTF-8 BOM (common from Windows editors) is not content.
            Ok(t) => t.strip_prefix('\u{FEFF}').unwrap_or(t),
            Err(e) => {
                out.diag(
                    f.at(None),
                    Severity::Warn,
                    DiagCode::NotUtf8,
                    format!("not UTF-8 at byte {}", e.valid_up_to()),
                );
                continue;
            }
        };
        if basename(&f.path) == "pom.xml" {
            poms.push((f, text));
        } else if crate::facts::maven::is_config(&f.path) {
            let of = crate::facts::maven::parse_maven_config(&f.path, &f.blob_oid, text);
            options.push((f, of));
        } else {
            gradle_files.push((f, text));
        }
    }
    maven::extract(&poms, &options, input, index, &mut out);
    gradle::extract(&gradle_files, input, &mut out);
    out.finish()
}

impl EcosystemParser for JvmParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::Jvm
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::Maven]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        detect_jvm(paths)
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let mut out = parse_jvm(input, None);
        crate::published::annotate(input, &mut out);
        out
    }
}

impl EcosystemParser for JvmCorpusParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::Jvm
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::Maven]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        detect_jvm(paths)
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let mut out = parse_jvm(input, Some(&self.index));
        crate::published::annotate(input, &mut out);
        out
    }
}

/// A Maven coordinate.
pub(crate) fn maven_coord(group: &str, artifact: &str) -> Coordinate {
    Coordinate::new(Ecosystem::Maven, &format!("{group}:{artifact}"))
}

/// Classify a Maven / Gradle version string. Returns the constraint and, if
/// static parsing cannot pin it, the reason (dynamic version, unresolved
/// property or expression). Blanks around it are a part of the version for the
/// tools, which find no such one.
pub(crate) fn version_constraint(raw: &str) -> (Constraint, Option<String>) {
    let t = raw.trim();
    let reason = if t.contains('$') {
        Some(format!("version {t:?} needs evaluation"))
    } else if t.ends_with('+') || t.starts_with("latest.") || t == "LATEST" || t == "RELEASE" {
        Some(format!("dynamic version {t:?}"))
    } else if t.starts_with('[') || t.starts_with('(') {
        (!maven_range_ok(t)).then(|| format!("malformed version range {t:?}"))
    } else if t.len() == raw.len()
        && !t.is_empty()
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        None
    } else {
        Some(format!("unrecognized version {t:?}"))
    };
    (
        Constraint {
            raw: t.to_string(),
            parsed: reason.is_none(),
        },
        reason,
    )
}

/// `[1.0,2.0)`, `[1.0]`, `(,1.0],[1.2,)` and Gradle's `[1,2[`.
fn maven_range_ok(t: &str) -> bool {
    let mut rest = t;
    let mut any = false;
    while !rest.is_empty() {
        let Some(open) = rest.chars().next().filter(|c| matches!(c, '[' | '(' | ']')) else {
            return false;
        };
        let body_start = open.len_utf8();
        let Some(close_at) = rest
            .get(body_start..)
            .and_then(|r| r.find([']', ')', '[']))
            .map(|i| i + body_start)
        else {
            return false;
        };
        let body = rest.get(body_start..close_at).unwrap_or("");
        let parts: Vec<&str> = body.split(',').map(str::trim).collect();
        let ok_part = |p: &str| {
            p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        };
        if parts.len() > 2 || !parts.iter().all(|p| ok_part(p)) {
            return false;
        }
        if parts.len() == 1 && parts.first().is_some_and(|p| p.is_empty()) {
            return false;
        }
        any = true;
        rest = rest.get(close_at + 1..).unwrap_or("").trim_start();
        if let Some(r) = rest.strip_prefix(',') {
            rest = r.trim_start();
        }
    }
    any
}

/// Output builder that enforces the per-file fact cap, caps diagnostics the
/// same way, and dedupes dependency rows.
pub(crate) struct Out<'l> {
    pub out: ParseOutput,
    limits: &'l Limits,
    facts: HashMap<String, usize>,
    diags: HashMap<String, usize>,
    capped: HashSet<String>,
    /// The notes, by path, that were kept over the cap.
    kept: HashSet<(String, String)>,
}

impl<'l> Out<'l> {
    pub fn new(limits: &'l Limits) -> Self {
        Out {
            out: ParseOutput::default(),
            limits,
            facts: HashMap::new(),
            diags: HashMap::new(),
            capped: HashSet::new(),
            kept: HashSet::new(),
        }
    }

    fn admit(&mut self, prov: &Provenance) -> bool {
        let n = self.facts.entry(prov.path.clone()).or_insert(0);
        *n += 1;
        if *n <= self.limits.max_facts_per_file {
            return true;
        }
        if self.capped.insert(prov.path.clone()) {
            self.out.diagnostics.push(Diagnostic {
                provenance: Provenance {
                    line: None,
                    ..prov.clone()
                },
                severity: Severity::Warn,
                code: DiagCode::CountCap,
                message: format!(
                    "more than {} facts in this file; the rest were dropped",
                    self.limits.max_facts_per_file
                ),
            });
        }
        false
    }

    /// Whether a fact of the file `path` was dropped, as every later one is.
    pub fn is_capped(&self, path: &str) -> bool {
        self.capped.contains(path)
    }

    pub fn module(&mut self, m: Module) -> Option<ModuleIdx> {
        if !self.admit(&m.provenance) {
            return None;
        }
        let idx = ModuleIdx(u32::try_from(self.out.modules.len()).ok()?);
        self.out.modules.push(m);
        Some(idx)
    }

    /// Note what `module` says of the package `name`, all in all.
    pub fn together(
        &mut self,
        module: ModuleIdx,
        name: String,
        together: Vec<crate::version::Together>,
    ) {
        self.out.together.push((module, name, together));
    }

    pub fn set_parent(&mut self, m: ModuleIdx, parent: ModuleIdx) {
        if m == parent {
            return;
        }
        if let Some(module) = self.out.modules.get_mut(m.0 as usize) {
            module.parent = Some(parent);
        }
    }

    pub fn publication(&mut self, p: Publication) {
        if self.admit(&p.provenance) {
            self.out.publications.push(p);
        }
    }

    pub fn dependency(&mut self, d: Dependency) {
        if self.admit(&d.provenance) {
            self.out.dependencies.push(d);
        }
    }

    pub fn diag(
        &mut self,
        provenance: Provenance,
        severity: Severity,
        code: DiagCode,
        msg: String,
    ) {
        let n = self.diags.entry(provenance.path.clone()).or_insert(0);
        *n += 1;
        // A note that a declaration may be missing is kept, once each.
        let open = || msg.starts_with(crate::model::not_in_full::PREFIX);
        if *n > self.limits.max_facts_per_file
            && !(open() && self.kept.insert((provenance.path.clone(), msg.clone())))
        {
            return;
        }
        self.out.diagnostics.push(Diagnostic {
            provenance,
            severity,
            code,
            message: msg,
        });
    }

    /// One row per parser fact: only exact re-emissions of a fact (same
    /// module, coordinate, source, scope and citation) fold, keeping the
    /// first. A coordinate declared in several configurations, as a
    /// `platform()` import and a plain dependency, or at several versions
    /// keeps a row (and its citation) each.
    pub fn finish(mut self) -> ParseOutput {
        type Place = (String, Option<u32>);
        type Key = (
            ModuleIdx,
            Coordinate,
            DepSource,
            Scope,
            Option<String>,
            Place,
        );
        let mut seen: HashSet<Key> = HashSet::new();
        let deps = std::mem::take(&mut self.out.dependencies);
        self.out.dependencies = deps
            .into_iter()
            .filter(|d| {
                seen.insert((
                    d.module,
                    d.coordinate.clone(),
                    d.source,
                    d.scope,
                    d.constraint.as_ref().map(|c| c.raw.clone()),
                    (d.provenance.path.clone(), d.provenance.line),
                ))
            })
            .collect();
        self.out
    }
}

/// Shorthand for a Maven-ecosystem dependency row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dep(
    module: ModuleIdx,
    coordinate: Coordinate,
    raw_name: String,
    constraint: Option<Constraint>,
    scope: Scope,
    source: DepSource,
    target: Resolution,
    provenance: Provenance,
) -> Dependency {
    Dependency {
        use_unknown: false,
        published: None,
        module,
        coordinate,
        raw_name,
        constraint,
        locked_version: None,
        scope,
        source,
        target,
        provenance,
    }
}

/// Provenance of `file` at `line`.
pub(crate) fn at(file: &SourceFile, line: u32) -> Provenance {
    file.at(Some(line))
}

/// The lines of a text that Java reads line by line, each with its number:
/// also a carriage return alone ends one. The number counts line feeds, as
/// everything that cites a line does.
pub(crate) fn java_lines(text: &str) -> impl Iterator<Item = (u32, &str)> {
    let lines = text.lines().enumerate();
    lines.flat_map(|(i, l)| {
        let n = u32::try_from(i + 1).unwrap_or(u32::MAX);
        l.split('\r').map(move |l| (n, l))
    })
}

/// Normalize a `/`-separated relative path: drop `.` and empty segments,
/// resolve `..`. `None` if it climbs above the root.
pub(crate) fn normalize_path(p: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    Some(out.join("/"))
}

/// `dir` joined with `rel` (`dir` may be empty).
pub(crate) fn join(dir: &str, rel: &str) -> Option<String> {
    if dir.is_empty() {
        normalize_path(rel)
    } else {
        normalize_path(&format!("{dir}/{rel}"))
    }
}

#[cfg(test)]
mod away_tests;
#[cfg(test)]
mod certain_tests;
#[cfg(test)]
mod forms;
#[cfg(test)]
mod rule_tests;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod tests;
