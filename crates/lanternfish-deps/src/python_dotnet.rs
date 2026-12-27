//! Python (`pyproject.toml`, `setup.cfg`, literal tokens of `setup.py`,
//! `requirements*.txt`, `poetry.lock`, `uv.lock`) and NuGet (`*.csproj`,
//! `*.fsproj`, `*.vbproj`, `Directory.Packages.props`,
//! `Directory.Build.props`, other imported `.props`/`.targets`,
//! `packages.config`, `packages.lock.json`).
//!
//! Everything is static. `setup.py` is never executed: only a literal
//! `name=` and a literal `install_requires=[...]` list inside the `setup(...)`
//! call are tokenized. MSBuild files are read as XML; properties are
//! substituted (`$(Name)`), a few pure path property functions are
//! evaluated, and so are the conditions that known properties decide
//! (`msbuild_cond`): what stands under a false one does not count, be it an
//! import, a property or an item. Other functions and targets are never
//! evaluated, and a value under a condition that is not decided is one of
//! several, never certain.
//!
//! The TOML and XML readers below are small, bounded subsets written for
//! these manifests. They never
//! panic, cap nesting at [`Limits::max_nesting`] and report what they cannot
//! read as diagnostics.
//!
//! ## Python modules
//!
//! One module per directory: `pyproject.toml`, `setup.cfg`, `setup.py`,
//! lockfiles and requirements files in the same directory merge into it
//! (files in a `requirements/` directory belong to its parent). Name
//! precedence is `[project]`, `[tool.poetry]`, `setup.cfg [metadata]`, then a
//! literal `setup.py name=` (inferred). A module without a name never
//! publishes.
//!
//! A requirements file's scope comes from its path (test, dev/docs/lint/CI,
//! else compile). A compile-scoped file that installs its own packaged
//! module (`-e .`) is a development environment and is read as `dev`.
//!
//! ## Lockfile scopes
//!
//! An entry of a `uv.lock` or `poetry.lock` has a row for each scope that needs
//! it on some version of Python and platform of the project
//! (`python_scopes`): what the project, its extras and its groups ask for, each
//! with all that comes along. What the project itself needs to run is `compile`
//! and what comes along with that `runtime`; what only the other members of a uv
//! workspace need has the scope that they need it in. The entry of the project
//! in a `uv.lock` says what it asks for; for a `poetry.lock`, and for what that
//! entry lacks, the manifests do. A build has an environment of its own, which
//! no lockfile is for. An entry that nothing known needs is `dev`, and one that
//! is needed on no version of Python and platform says that it is not installed.
//!
//! ## NuGet modules
//!
//! One module per project file. Each project is evaluated as MSBuild would
//! import its files: the nearest `Directory.Build.props`, the nearest
//! `Directory.Packages.props`, the project itself, then the nearest
//! `Directory.Build.targets`, each following its own `<Import>`s to files of
//! the snapshot (bounded by [`Limits::max_indirection`], cycle-safe). The
//! SDK's `_DirectoryBuildPropsFile` / `_DirectoryBuildTargetsFile` names are
//! set, so a nested `Directory.Build.*` can chain to its parent, and
//! `ImportDirectoryPackagesProps` / `ImportDirectoryBuildTargets` = `false`
//! are honoured. Only pure path property functions (`Path.Combine`, and
//! `GetFullPath` / `NormalizeDirectory` of a path rooted at a file's own
//! directory) are evaluated; anything else stays raw and unresolved. A
//! `ProjectReference` that reaches the project it names is skipped. The
//! package id is `PackageId` (exact), else `AssemblyName` or the file stem
//! (inferred). In a repo where some project writes a literal `PackageId`
//! and package metadata (`Authors`, `PackageLicense*`, ...) in its own file,
//! a project with no `PackageId`, no package metadata and no packing opt-in
//! does not publish. A versionless `PackageReference` takes its version from the
//! central `PackageVersion` (`source = central-package`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::globs::{MAX_STEPS, Selection, Work, part_matches, parts};
use crate::members::{Members, Syntax, Workspace};
use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, Dependency, DiagCode, Diagnostic,
    Ecosystem, Module, ModuleIdx, ModuleRole, Provenance, Publication, Resolution, Scope, Severity,
    computed_name, not_in_full, unknown_lock,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, Limits, ParseInput, ParseOutput, ParserGroup,
    SourceFile, basename, classify_role, dirname, ups,
};
use crate::python_env::{Conditions, Envs, Extras};
use crate::python_marker::Pythons;
use crate::python_scopes::{
    Certainty, Entry, Groups, MAIN, Need, Start, Use, agree, conflict_item, group_scope, of_poetry,
    uses,
};
use crate::version::{Range, Version, parse_range};
use crate::work::{Budget, step};

mod sdk_packages;

/// Python + NuGet extractor.
#[derive(Debug, Default, Clone, Copy)]
pub struct PythonDotnetParser;

/// `requirements*.txt` at any level, or any `.txt`/`.in` inside a
/// `requirements/` directory.
pub(crate) fn is_requirements(path: &str) -> bool {
    let b = basename(path);
    (b.starts_with("requirements") && b.ends_with(".txt"))
        || (path.contains("requirements/") && (b.ends_with(".txt") || b.ends_with(".in")))
}

/// Whether the name of `path` ends with one of `all`, in any case: Windows
/// and macOS find such a file, and a project can name it as it is written.
fn ends_with_any(path: &str, all: &[&str]) -> bool {
    let b = basename(path).as_bytes();
    all.iter().any(|x| {
        let end = b.len().checked_sub(x.len()).and_then(|at| b.get(at..));
        end.is_some_and(|end| end.eq_ignore_ascii_case(x.as_bytes()))
    })
}

/// `*.csproj`, `*.fsproj`, `*.vbproj`.
pub(crate) fn is_msbuild_project(path: &str) -> bool {
    ends_with_any(path, &[".csproj", ".fsproj", ".vbproj"])
}

/// `App.csproj.user`, which the toolset imports into `App.csproj`.
pub(crate) fn is_user_file(path: &str) -> bool {
    ends_with_any(path, &[".csproj.user", ".fsproj.user", ".vbproj.user"])
}

/// `packages.lock.json`.
pub(crate) fn is_nuget_lock(path: &str) -> bool {
    basename(path).eq_ignore_ascii_case("packages.lock.json")
}

fn is_packages_config(path: &str) -> bool {
    basename(path).eq_ignore_ascii_case("packages.config")
}

/// A component of ASP.NET. It is not read; that it is there makes the SDK add
/// a package.
pub(crate) fn is_razor(path: &str) -> bool {
    ends_with_any(path, &[".razor"])
}

/// Whether the items `list` can have a component of ASP.NET among them: not
/// when each of them ends with another extension.
fn may_name_razor(list: &str) -> bool {
    list.split(';').any(|item| {
        let item = unescape(item.trim());
        let name = item.rsplit(['/', '\\']).next().unwrap_or("");
        let end = name.rsplit_once('.').map_or("", |(_, end)| end);
        is_razor(&item)
            || (!item.is_empty()
                && (end.is_empty() || end.contains(['*', '?', '$', '@', '%', ')'])))
    })
}

/// `Directory.Build.rsp`: options for each command line of MSBuild below it.
pub(crate) fn is_options(path: &str) -> bool {
    basename(path).eq_ignore_ascii_case("Directory.Build.rsp")
}

/// Whether the options in `text` can give a project a property: by
/// `-p:Name=value`, or by another file of options.
fn sets_property(text: &str) -> bool {
    let lines = text.lines().map(str::trim).filter(|l| !l.starts_with('#'));
    lines.flat_map(str::split_whitespace).any(|word| {
        let word = word.trim_start_matches(['"', '\'']);
        let option = word.trim_start_matches(['-', '/']);
        let name = option.split(':').next().unwrap_or("");
        let is = |n: &str| name.eq_ignore_ascii_case(n);
        word.starts_with('@') || (option.len() < word.len() && (is("p") || is("property")))
    })
}

/// Every file the NuGet half reads.
pub(crate) fn is_dotnet_file(path: &str) -> bool {
    may_be_read(path) || is_packages_config(path) || is_nuget_lock(path) || is_options(path)
}

impl EcosystemParser for PythonDotnetParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::PythonDotnet
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::Pypi, Ecosystem::Nuget]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        paths
            .iter()
            .filter_map(|p| {
                let b = basename(p);
                let kind = match b {
                    "pyproject.toml" | "setup.cfg" | "setup.py" | "Pipfile" => FileKind::Manifest,
                    "poetry.lock" | "uv.lock" => FileKind::Lockfile,
                    _ if is_nuget_lock(p) => FileKind::Lockfile,
                    // Projects, Directory.Build.props, Directory.Packages.props,
                    // Directory.Build.targets and anything they import, and
                    // the items of a shared project.
                    _ if is_dotnet_file(p) => FileKind::Manifest,
                    _ if is_requirements(p) => FileKind::Manifest,
                    _ => return None,
                };
                Some(FileRequest {
                    path: (*p).to_string(),
                    kind,
                })
            })
            .collect()
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let mut out = Out::new(input.limits);
        let mut py = Vec::new();
        let mut net = Vec::new();
        let mut over = Vec::new();
        for f in input.files {
            let cap = input.limits.cap(f.kind);
            if f.bytes.len() as u64 > cap {
                out.diag(
                    f.at(None),
                    Severity::Warn,
                    DiagCode::SizeCap,
                    format!(
                        "{} bytes exceeds the {:?} cap of {cap}",
                        f.bytes.len(),
                        f.kind
                    ),
                );
                over.push(f.path.clone());
                continue;
            }
            if is_dotnet_file(&f.path) {
                net.push(f);
            } else {
                py.push(f);
            }
        }
        let submodules: Vec<String> = input.gitlinks.iter().map(|g| g.path.clone()).collect();
        run_python(&py, input.symlinks, &submodules, &mut out);
        over.extend(input.unread.iter().cloned());
        let links = input.symlinks.iter().map(String::as_str);
        let away = links.chain(submodules.iter().map(String::as_str));
        run_dotnet(&net, away.map(str::to_string).collect(), over, &mut out);
        let mut o = out.o;
        crate::published::annotate(input, &mut o);
        o
    }
}

// ---------------------------------------------------------------------------
// Output builder: fact caps, one row per (module, coordinate, source), and
// de-duplicated diagnostics.
// ---------------------------------------------------------------------------

type DepKey = (
    ModuleIdx,
    Coordinate,
    DepSource,
    String,
    Option<u32>,
    Option<String>,
    Option<(Scope, String)>,
);
type DiagKey = (String, Option<u32>, DiagCode, String);

#[derive(Debug)]
struct Out<'l> {
    limits: &'l Limits,
    o: ParseOutput,
    facts: HashMap<String, usize>,
    deps: HashMap<DepKey, usize>,
    diags: HashSet<DiagKey>,
    /// The project that is evaluated.
    project: Option<Provenance>,
}

impl<'l> Out<'l> {
    fn new(limits: &'l Limits) -> Self {
        Out {
            limits,
            o: ParseOutput::default(),
            facts: HashMap::new(),
            deps: HashMap::new(),
            diags: HashSet::new(),
            project: None,
        }
    }

    /// Count one fact against its file; false once the file is over the cap.
    fn charge(&mut self, prov: &Provenance) -> bool {
        let n = {
            let n = self.facts.entry(prov.path.clone()).or_insert(0);
            *n += 1;
            *n
        };
        let max = self.limits.max_facts_per_file;
        if n > max {
            self.carry(&prov.path, true);
            if n == max + 1 {
                self.diag(
                    Provenance {
                        line: None,
                        ..prov.clone()
                    },
                    Severity::Warn,
                    DiagCode::CountCap,
                    format!("more than {max} facts in this file; the rest were dropped"),
                );
            }
            return false;
        }
        true
    }

    /// Whether the file at `path` has as many facts as are kept.
    fn is_full(&self, path: &str) -> bool {
        let n = self.facts.get(path).copied().unwrap_or(0);
        n >= self.limits.max_facts_per_file
    }

    fn module(&mut self, m: Module) -> ModuleIdx {
        // Modules are never dropped (facts hang off them); they still count.
        let _ = self.charge(&m.provenance);
        let idx = ModuleIdx(u32::try_from(self.o.modules.len()).unwrap_or(u32::MAX));
        self.o.modules.push(m);
        idx
    }

    /// Record a NuGet project's own `DevelopmentDependency` (§5.2).
    fn dev_dependency(&mut self, m: ModuleIdx, v: Option<bool>) {
        self.o.dev_dependency.push((m, v));
    }

    fn publish(&mut self, p: Publication) {
        if self.charge(&p.provenance) {
            self.o.publications.push(p);
        }
    }

    /// Add a dependency. One row per fact: only re-emissions of the same
    /// statement (module, coordinate, source, citation and constraint; e.g. a
    /// `-r` file included twice) fold, and the strongest scope wins. Rows from
    /// different lines or files never merge, nor do two statements on one line
    /// with different constraints, so each keeps its own.
    fn dep(&mut self, d: Dependency) {
        let key = (
            d.module,
            d.coordinate.clone(),
            d.source,
            d.provenance.path.clone(),
            d.provenance.line,
            // Two projects can have the same name.
            match (&d.constraint, &d.target) {
                // One package from several places: the constraint names them
                // all, and the target is one of them.
                (Some(c), Resolution::Unresolved { reason }) if has_place(&c.raw) => {
                    Some(format!("{}\n{reason}", c.raw))
                }
                (Some(c), Resolution::InternalResolved { module }) if has_place(&c.raw) => {
                    Some(format!("{}\nmodule {}", c.raw, module.0))
                }
                (Some(c), _) => Some(c.raw.clone()),
                (None, Resolution::InternalResolved { .. }) => Some(d.raw_name.clone()),
                (None, _) => None,
            },
            // The raw name of a build requirement has its extras, and an entry
            // of a lockfile has a row for each scope.
            match d.scope {
                _ if d.coordinate.ecosystem != Ecosystem::Pypi => None,
                Scope::Build => Some((Scope::Build, d.raw_name.clone())),
                scope if has_row_per_scope(&d) => Some((scope, String::new())),
                _ => None,
            },
        );
        if let Some(&i) = self.deps.get(&key) {
            if let Some(cur) = self.o.dependencies.get_mut(i) {
                if d.scope < cur.scope {
                    *cur = d;
                }
            }
            return;
        }
        if !self.charge(&d.provenance) {
            return;
        }
        self.deps.insert(key, self.o.dependencies.len());
        self.o.dependencies.push(d);
    }

    fn diag(
        &mut self,
        prov: Provenance,
        severity: Severity,
        code: DiagCode,
        msg: impl Into<String>,
    ) {
        let message = msg.into();
        if self.project.is_some() {
            let hides =
                severity == Severity::Warn || crate::facts::manifests::hides_dependency(&message);
            self.carry(&prov.path, hides);
        }
        self.push(prov, severity, code, message);
    }

    /// A note on the file at `path` that `hides` a dependency is one on the
    /// project that imports it too. An answer leaves out the files of folders
    /// for tests, tools and the like, and a user file is of one project only.
    fn carry(&mut self, path: &str, hides: bool) {
        let Some(project) = self.project.as_ref().filter(|p| p.path != path) else {
            return;
        };
        if hides && (is_user_file(path) || classify_role(path) != ModuleRole::Primary) {
            let code = DiagCode::UnevaluatedExpression;
            let msg = not_in_full::IMPORTED.to_string();
            self.push(project.clone(), Severity::Info, code, msg);
        }
    }

    /// Take back the notes after the first `n`.
    fn undo_notes(&mut self, n: usize) {
        for d in self.o.diagnostics.take_back(n) {
            let at = d.provenance;
            self.diags.remove(&(at.path, at.line, d.code, d.message));
        }
    }

    fn push(&mut self, prov: Provenance, severity: Severity, code: DiagCode, message: String) {
        let key = (prov.path.clone(), prov.line, code, message.clone());
        if self.diags.insert(key) {
            self.o.diagnostics.push(Diagnostic {
                provenance: prov,
                severity,
                code,
                message,
            });
        }
    }

    /// A lockfile that parses and whose format is of a version that is not
    /// known. Nothing is taken from it.
    fn unknown_lock(&mut self, f: &SourceFile, line: Option<u32>, version: &str) {
        self.warn(
            f.at(line),
            DiagCode::ParseError,
            unknown_lock::note(version),
        );
    }

    fn info(&mut self, prov: Provenance, code: DiagCode, msg: impl Into<String>) {
        self.diag(prov, Severity::Info, code, msg);
    }

    fn warn(&mut self, prov: Provenance, code: DiagCode, msg: impl Into<String>) {
        self.diag(prov, Severity::Warn, code, msg);
    }
}

/// The file as UTF-8 text (BOM stripped), or a `NotUtf8` diagnostic.
fn text_of<'f>(f: &'f SourceFile, out: &mut Out<'_>) -> Option<&'f str> {
    let b = f.bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&f.bytes);
    match std::str::from_utf8(b) {
        Ok(s) => Some(s),
        Err(e) => {
            out.warn(
                f.at(None),
                DiagCode::NotUtf8,
                format!("not UTF-8 (first bad byte at offset {})", e.valid_up_to()),
            );
            None
        }
    }
}

/// Join `rel` onto the repo-relative directory `base` and normalize `.`,
/// `..` and `\`. A leading `/` means "from the repo root". `None` when the
/// path climbs above the root or is absolute on the host (`C:\`, `~`).
fn join_norm(base: &str, rel: &str) -> Option<String> {
    let rel = rel.trim().replace('\\', "/");
    if rel.starts_with('~') || rel.get(1..2) == Some(":") {
        return None;
    }
    let mut segs: Vec<&str> = Vec::new();
    let (start, rel) = match rel.strip_prefix('/') {
        Some(r) => ("", r.to_string()),
        None => (base, rel),
    };
    for s in start.split('/').chain(rel.split('/')) {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop()?;
            }
            s => segs.push(s),
        }
    }
    Some(segs.join("/"))
}

fn constraint(raw: &str, parsed: bool) -> Constraint {
    Constraint {
        raw: raw.to_string(),
        parsed,
    }
}

// ---------------------------------------------------------------------------
// Version-constraint grammars (loose acceptance checks; the raw text is
// always kept).
// ---------------------------------------------------------------------------

fn version_chars_ok(v: &str) -> bool {
    !v.is_empty()
        && v.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'*' | b'+' | b'!' | b'-' | b'_')
        })
}

/// PEP 440 specifier set (`>=1.0,<2`, `~=0.10.0`, `==2.*`), or with
/// `poetry`, Poetry's `^1.2`, `~1.2`, `*`, bare versions and `||`.
fn pep440_ok(spec: &str, poetry: bool) -> bool {
    let mut s = spec.trim();
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        s = inner.trim();
    }
    if s.is_empty() {
        return false;
    }
    let alternatives: Vec<&str> = if poetry {
        s.split("||").collect()
    } else {
        vec![s]
    };
    alternatives.into_iter().all(|alt| {
        alt.split(',').all(|clause| {
            let c = clause.trim();
            if poetry && c == "*" {
                return true;
            }
            const OPS: [&str; 8] = ["===", "~=", "==", "!=", "<=", ">=", "<", ">"];
            const POETRY_OPS: [&str; 3] = ["^", "~", "="];
            let op = OPS
                .iter()
                .chain(if poetry { POETRY_OPS.iter() } else { [].iter() })
                .find(|op| c.starts_with(**op));
            match op {
                Some(op) => version_chars_ok(c[op.len()..].trim()),
                None => poetry && version_chars_ok(c),
            }
        })
    })
}

/// NuGet version or range: `13.0.3`, `1.0.0-beta.2`, `1.*`, `[1.0,2.0)`,
/// `(,1.0]`, `[1.0]`.
fn nuget_range_ok(spec: &str) -> bool {
    let s = spec.trim();
    let open = s.starts_with('[') || s.starts_with('(');
    if !open {
        return version_chars_ok(s)
            && s.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'*');
    }
    let close = s.ends_with(']') || s.ends_with(')');
    if !close || s.len() < 2 {
        return false;
    }
    let inner = &s[1..s.len() - 1];
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    match parts.as_slice() {
        [one] => s.starts_with('[') && s.ends_with(']') && version_chars_ok(one),
        [lo, hi] => {
            (lo.is_empty() || version_chars_ok(lo))
                && (hi.is_empty() || version_chars_ok(hi))
                && !(lo.is_empty() && hi.is_empty())
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// PEP 508 requirement strings.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pep508 {
    name: String,
    /// The extras that are asked for, normalized.
    extras: Vec<String>,
    spec: Option<String>,
    url: Option<String>,
    marker: Option<String>,
}

/// The entries of a list of extras, without its brackets.
fn extras_in(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').map(str::trim).filter(|e| !e.is_empty())
}

/// The extras in the raw name of a row (`versioneer[toml]`): those that a build
/// requirement asks for, and of them those that the entry of a lockfile has.
pub(crate) fn extras_of(raw_name: &str) -> impl Iterator<Item = &str> {
    let list = raw_name.split_once('[').map_or("", |(_, l)| l);
    extras_in(list.trim_end_matches(']'))
}

/// `name` with `extras`, for [`extras_of`].
fn with_extras<'e>(name: &str, extras: impl IntoIterator<Item = &'e String>) -> String {
    let list: Vec<&str> = extras.into_iter().map(String::as_str).collect();
    match list.is_empty() {
        true => name.to_string(),
        false => format!("{name}[{}]", list.join(",")),
    }
}

/// Split `name [extras] (spec | @ url) ; marker`. `None` if there is no
/// valid project name.
fn parse_pep508(s: &str) -> Option<Pep508> {
    let s = s.trim();
    let first = s.bytes().next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let end = s
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
        .unwrap_or(s.len());
    let name = s[..end].to_string();
    let mut rest = s[end..].trim_start();
    let mut extras = Vec::new();
    if let Some(r) = rest.strip_prefix('[') {
        let close = r.find(']')?;
        extras = extras_in(&r[..close]).map(norm_py).collect();
        rest = r[close + 1..].trim_start();
    }
    if let Some(r) = rest.strip_prefix('@') {
        // PEP 508: a marker after a URL must be preceded by whitespace.
        let (url, marker) = match r.find(" ;").or_else(|| r.find("\t;")) {
            Some(i) => (&r[..i], Some(r[i + 2..].trim())),
            None => (r, None),
        };
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        return Some(Pep508 {
            name,
            extras,
            spec: None,
            url: Some(url.to_string()),
            marker: marker.filter(|m| !m.is_empty()).map(str::to_string),
        });
    }
    let (spec, marker) = match rest.find(';') {
        Some(i) => (&rest[..i], Some(rest[i + 1..].trim())),
        None => (rest, None),
    };
    let mut spec = spec.trim();
    if let Some(inner) = spec.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        spec = inner.trim();
    }
    // Anything left that is not an operator is junk (`foo bar`).
    if !spec.is_empty() && !spec.starts_with(['<', '>', '=', '!', '~']) {
        return None;
    }
    Some(Pep508 {
        name,
        extras,
        spec: (!spec.is_empty()).then(|| spec.to_string()),
        url: None,
        marker: marker.filter(|m| !m.is_empty()).map(str::to_string),
    })
}

// ---------------------------------------------------------------------------
// Python
// ---------------------------------------------------------------------------

/// A dependency as read from a Python file, before module resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawDep {
    /// As spelled; empty for a bare path/URL entry with no known name.
    name: String,
    /// The extras that are asked for, normalized.
    extras: Vec<String>,
    spec: Option<String>,
    url: Option<String>,
    /// Local path, relative to the declaring file's directory.
    path: Option<String>,
    /// The constraint with the places that `[tool.uv.sources]` or a list of
    /// Poetry names, when they take the package from elsewhere than a registry.
    sourced: Option<String>,
    /// `sourced` names more than one place, or a registry too.
    several: bool,
    /// The tool holds the package at its place to the bound: Poetry does, and
    /// uv takes what is there, whatever its version.
    held: bool,
    /// Why no tool, or not every one, installs it: the marker, for versions of
    /// Python that the project leaves out, or [`NOT_IN_PROJECT`].
    left_out: Option<String>,
    marker: Option<String>,
    /// Poetry: what an entry is limited to, as a marker and as a range of
    /// versions of Python; `marker` is the first of these.
    limits: Option<(Option<String>, Option<String>)>,
    /// The group of `[project]` ([`MAIN`]), `[dependency-groups]` or Poetry
    /// that it is written in: both have a say in what is in one of them.
    group: Option<String>,
    scope: Scope,
    line: u32,
    /// Poetry constraint grammar.
    poetry: bool,
    /// A transitive pin of a compiled requirements file (pip-compile, uv,
    /// a freeze section), not a direct declaration.
    pin: bool,
    /// Optional in a table of Poetry, and no extra of the project has it.
    lone: bool,
    /// Poetry: the requirements that a list with a place in it stands for, each
    /// with its own marker. The rows of the list say the same of all of them, so
    /// the first one has them and the others have none.
    each: Option<Vec<RawDep>>,
    /// It is in `dev-dependencies`, which Poetry reads after the groups.
    after: bool,
    /// The extra of `[project]` that has it.
    extra: Option<String>,
    /// Poetry: who asks for it, for the scopes of a lockfile.
    by: AskedBy,
}

/// Which versions of Poetry ask for a requirement in a table of theirs, where the
/// project has a list for the same group in `[project]` or `[dependency-groups]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum AskedBy {
    #[default]
    All,
    /// Those that do not read the list. For the others the table only says more of
    /// what the list has.
    Older,
    /// None: without a name in the table an older one does not read the project.
    Nobody,
}

impl RawDep {
    fn new(name: &str, scope: Scope, line: u32) -> Self {
        RawDep {
            name: name.to_string(),
            extras: Vec::new(),
            spec: None,
            url: None,
            path: None,
            sourced: None,
            several: false,
            held: false,
            left_out: None,
            marker: None,
            limits: None,
            group: None,
            scope,
            line,
            poetry: false,
            pin: false,
            lone: false,
            each: None,
            after: false,
            extra: None,
            by: AskedBy::All,
        }
    }

    /// Add this requirement to `all`, once for each place of `s`, and take
    /// what the places need from `room`. When that is not enough it is added
    /// once, with a place that is not said, and the answer is `false`. `from`
    /// makes a path of `s` one of this requirement's file.
    fn take_places(
        &self,
        s: &UvSource,
        from: &dyn Fn(&str) -> String,
        room: &mut usize,
        all: &mut Vec<RawDep>,
    ) -> bool {
        let spec = self.spec.as_deref().unwrap_or_default();
        let copies = s.places.len() + usize::from(s.otherwise);
        let each = spec.len() + " @  || ".len();
        let places: usize = s.places.iter().map(|p| p.text().len()).sum();
        let need = (places + each * (copies + 1)) * copies;
        let mut said: Vec<&str> = s.places.iter().map(UvPlace::text).collect();
        let fits = need <= *room;
        if fits {
            *room -= need;
        } else {
            said.clear();
        }
        if s.more || !fits {
            said.push(UNSAID);
        }
        // An entry of Poetry has a version or a place.
        let bound = if self.poetry { "" } else { spec };
        let mut texts: Vec<String> = said
            .iter()
            .map(|p| format!("{bound} @ {p}").trim().to_string())
            .collect();
        if s.otherwise {
            texts.push(if spec.is_empty() { "*" } else { spec }.to_string());
        }
        let several = texts.len() > 1;
        let sourced = Some(texts.join(" || "));
        let row = |url: Option<String>, path: Option<String>| RawDep {
            url,
            path,
            sourced: sourced.clone(),
            several,
            ..self.clone()
        };
        if !fits {
            all.push(row(Some(UNSAID.into()), None));
            return false;
        }
        // What the first one is stands for all of them in an answer, and a
        // project of the repository is left out of some: it comes last.
        all.extend(s.places.iter().filter_map(|p| match p {
            UvPlace::Url(u) => Some(row(Some(u.clone()), None)),
            // Its project is not known: it is looked for by the name.
            UvPlace::Member => Some(row(None, None)),
            UvPlace::Path(_) => None,
        }));
        if s.otherwise {
            all.push(row(None, None));
        }
        all.extend(s.places.iter().filter_map(|p| match p {
            UvPlace::Path(p) => Some(row(None, Some(from(p)))),
            UvPlace::Url(_) | UvPlace::Member => None,
        }));
        true
    }

    /// The same from `place`; `None` for an index.
    fn at(self, place: Option<&UvPlace>) -> Self {
        let (url, path) = match place {
            Some(UvPlace::Url(u)) => (Some(u.clone()), None),
            Some(UvPlace::Path(p)) => (None, Some(p.clone())),
            Some(UvPlace::Member) | None => (None, None),
        };
        RawDep { url, path, ..self }
    }

    /// The same from `place`, or from where it is without one.
    fn or_at(self, place: Option<&UvPlace>) -> Self {
        match place {
            Some(_) => self.at(place),
            None => self,
        }
    }

    fn from_pep508(r: Pep508, scope: Scope, line: u32) -> Self {
        RawDep {
            name: r.name,
            extras: r.extras,
            spec: r.spec,
            url: r.url,
            path: None,
            sourced: None,
            several: false,
            held: false,
            left_out: None,
            marker: r.marker,
            limits: None,
            group: None,
            scope,
            line,
            poetry: false,
            pin: false,
            lone: false,
            each: None,
            after: false,
            extra: None,
            by: AskedBy::All,
        }
    }

    /// Mark it when none of `pythons` has it. A build has a Python of its own.
    fn leave_out(&mut self, pythons: &mut Pythons) {
        if self.scope != Scope::Build && pythons.leave_out(self.marker.as_deref(), None) {
            self.left_out = self.marker.clone();
            // No tool looks at the place either.
            self.url = None;
        }
    }

    /// The constraint of a requirement without a place, as [`Self::left_out`]
    /// qualifies it.
    fn bound(&self) -> Option<Constraint> {
        let spec = self.spec.as_deref();
        match &self.left_out {
            Some(why) => Some(constraint(
                &format!("{}; {why}", spec.unwrap_or("*")),
                false,
            )),
            None => spec.map(|s| constraint(s, pep440_ok(s, self.poetry))),
        }
    }
}

/// `rows` stand for the requirements `each` together.
fn stand_for(rows: &mut [RawDep], each: Vec<RawDep>) {
    let mut each = Some(each);
    for row in rows {
        row.each = Some(each.take().unwrap_or_default());
    }
}

/// Why a package that only the tables of Poetry name may not be installed:
/// from version 2 on Poetry takes the packages from `[project]` where that
/// lists them, and older ones do not read it.
const NOT_IN_PROJECT: &str = "not in [project]";

/// The reason in a constraint that [`RawDep::bound`] made, as a code.
pub(crate) fn left_out_reason(constraint: &str) -> Option<&'static str> {
    if constraint.ends_with(NOT_IN_PROJECT) {
        return Some(NOT_IN_PROJECT_CODE);
    }
    is_left_out(constraint).then_some(LEFT_OUT_BY_MARKER)
}

/// Whether a constraint is one that [`left_out_reason`] is about.
pub(crate) fn is_left_out(constraint: &str) -> bool {
    constraint.ends_with(NOT_IN_PROJECT) || !has_place(constraint) && constraint.contains("; ")
}

/// Stands after the version of an entry of a lockfile that no version of Python
/// and no platform of the project gets.
const NOWHERE: &str = "not installed";

/// Stands after the version of an entry of an older `poetry.lock` that may be
/// there or not: the lockfile does not say. Of several that may be there each
/// has all of the versions (`1.0 || 2.0`).
const PERHAPS: &str = "or none";
/// The same with what is before it.
pub(crate) const OR_NONE: &str = "; or none";

/// The same where the limit of steps was reached before it was found which
/// version of Poetry installs it.
const PAST_LIMIT: &str = "or none, limit of steps reached";

/// Stand after the version of an entry that one version of Poetry, or of uv,
/// installs and another one does not: the lockfile does not say which of them
/// reads it.
const BY_POETRY: &str = "Poetry version decides";
const BY_UV: &str = "uv version decides";

/// The reason of a version that is [`PERHAPS`] or [`PAST_LIMIT`] there,
/// [`BY_POETRY`] or [`BY_UV`].
pub(crate) const NOT_SAID: &str = "locked_version_not_said";

/// Why a locked version has no certain value.
pub(crate) fn locked_reason(version: &str) -> Option<&'static str> {
    let is = |what: &str| {
        version
            .strip_suffix(what)
            .is_some_and(|v| v.ends_with("; "))
    };
    if is(NOWHERE) {
        return Some(LEFT_OUT_BY_MARKER);
    }
    [PERHAPS, PAST_LIMIT, BY_POETRY, BY_UV]
        .into_iter()
        .any(is)
        .then_some(NOT_SAID)
}

/// The version of an entry that has the reason [`NOT_SAID`].
pub(crate) fn without_doubt(version: &str) -> &str {
    match locked_reason(version) == Some(NOT_SAID) {
        true => bare_version(version),
        false => version,
    }
}

/// A locked version without what is said of it.
pub(crate) fn bare_version(version: &str) -> &str {
    match (locked_reason(version), version.rsplit_once("; ")) {
        (Some(_), Some((bare, _))) => bare,
        _ => version,
    }
}

/// The version in the reason of a locked one without a value: the code of
/// [`locked_reason`] and the text that it is about.
pub(crate) fn version_in_reason(reason: &str) -> Option<&str> {
    let (code, text) = reason.split_once(' ')?;
    let version = text.rsplit_once("; ")?.0;
    (locked_reason(text) == Some(code)).then_some(version)
}

/// Whether a locked version is one of several, of which one is there.
pub(crate) fn is_one_of(version: &str) -> bool {
    version.contains(" || ")
}

/// Whether the row is one of a `uv.lock` or `poetry.lock`, which has one for
/// each scope that an entry is there for.
pub(crate) fn has_row_per_scope(d: &Dependency) -> bool {
    d.source == DepSource::Locked
        && matches!(basename(&d.provenance.path), "uv.lock" | "poetry.lock")
}

/// The reason of a requirement that no version of Python the project is for
/// has, and of an entry of a lockfile that is [`NOWHERE`].
pub(crate) const LEFT_OUT_BY_MARKER: &str = "marker_left_out";
/// The reason of one that is [`NOT_IN_PROJECT`].
pub(crate) const NOT_IN_PROJECT_CODE: &str = "not_in_project";

/// Scope of a requirements file from its path: test paths -> test,
/// dev/docs/lint/CI -> dev, else compile.
fn requirements_scope(path: &str) -> Scope {
    let lower = path.to_ascii_lowercase();
    let toks: Vec<&str> = lower
        .split(['/', '-', '_', '.'])
        .filter(|t| !t.is_empty())
        .collect();
    if toks
        .iter()
        .any(|t| matches!(*t, "test" | "tests" | "testing"))
    {
        return Scope::Test;
    }
    if toks.iter().any(|t| {
        matches!(
            *t,
            "dev"
                | "develop"
                | "development"
                | "doc"
                | "docs"
                | "lint"
                | "typing"
                | "mypy"
                | "ci"
                | "bench"
                | "benchmark"
                | "benchmarks"
                | "build"
                | "constraints"
        )
    }) {
        return Scope::Dev;
    }
    Scope::Compile
}

/// The directory whose module a Python file belongs to.
pub(crate) fn py_module_dir(path: &str) -> &str {
    let d = dirname(path);
    if is_requirements(path) && basename(d) == "requirements" {
        dirname(d)
    } else {
        d
    }
}

#[derive(Debug, Default)]
struct PyDraft<'f> {
    pyproject: Option<&'f SourceFile>,
    setup_cfg: Option<&'f SourceFile>,
    setup_py: Option<&'f SourceFile>,
    reqs: Vec<&'f SourceFile>,
    locks: Vec<&'f SourceFile>,
}

impl PyDraft<'_> {
    fn is_empty(&self) -> bool {
        self.pyproject
            .or(self.setup_cfg)
            .or(self.setup_py)
            .is_none()
            && self.reqs.is_empty()
            && self.locks.is_empty()
    }
}

#[derive(Debug)]
struct NameFact<'f> {
    name: String,
    version: Option<String>,
    line: Option<u32>,
    confidence: Confidence,
    file: &'f SourceFile,
}

/// What one manifest says: its name, and its dependencies.
#[derive(Debug, Default)]
struct PyFacts {
    name: Option<(String, Option<u32>)>,
    version: Option<String>,
    deps: Vec<RawDep>,
    /// The versions of Python it is for.
    python: Option<String>,
}

impl PyFacts {
    /// Mark the requirements that no version of Python of this project has. A
    /// build is not of the project's own environment.
    fn leave_out(&mut self) {
        let mut pythons = Pythons::new(self.python.as_deref());
        self.deps.iter_mut().for_each(|d| d.leave_out(&mut pythons));
    }
}

#[derive(Debug)]
enum ReqEntry {
    Dep(Box<RawDep>),
    Include {
        target: String,
        constraint: bool,
        line: u32,
    },
}

/// The declared dependencies one file contributes to a module.
type FileDeps<'f> = (&'f SourceFile, Vec<RawDep>);

#[derive(Debug, Clone)]
struct PyModuleInfo {
    idx: ModuleIdx,
    /// Normalized name.
    name: Option<String>,
    version: Option<String>,
}

fn run_python(
    files: &[&SourceFile],
    symlinks: &[String],
    submodules: &[String],
    out: &mut Out<'_>,
) {
    let mut drafts: BTreeMap<String, PyDraft<'_>> = BTreeMap::new();
    for f in files {
        let d = drafts
            .entry(py_module_dir(&f.path).to_string())
            .or_default();
        match basename(&f.path) {
            "pyproject.toml" => d.pyproject = Some(f),
            "setup.cfg" => d.setup_cfg = Some(f),
            "setup.py" => d.setup_py = Some(f),
            "uv.lock" | "poetry.lock" => d.locks.push(f),
            // Its packages are not read. A folder with nothing else has no
            // module, so the note is all there is to say so.
            "Pipfile" => note_pipfile(f, out),
            _ if is_requirements(&f.path) => d.reqs.push(f),
            _ => {}
        }
    }
    drafts.retain(|_, d| !d.is_empty());

    let read: HashSet<&str> = drafts
        .values()
        .flat_map(|d| d.reqs.iter().map(|f| f.path.as_str()))
        .collect();
    // Phase 1: read each module's manifests, create modules and publications.
    let mut dir_modules: HashMap<String, PyModuleInfo> = HashMap::new();
    let mut pending: Vec<(PyModuleInfo, Vec<FileDeps<'_>>)> = Vec::new();
    let mut sources: HashMap<String, UvSources> = HashMap::new();
    let mut projects: HashMap<&str, UvProject<'_>> = HashMap::new();
    let mut found: Vec<(&SourceFile, u32, Workspace<'_>)> = Vec::new();
    // What the places of all requirements may take.
    let bytes = drafts.values().filter_map(|d| d.pyproject);
    let bytes: usize = bytes.map(|f| f.bytes.len()).sum();
    let mut room = bytes.saturating_mul(SOURCES_PER_BYTE);
    room = room.saturating_add(MIN_SOURCES_ROOM);
    for (dir, d) in &drafts {
        let mut names: Vec<NameFact<'_>> = Vec::new();
        let mut decls: Vec<FileDeps<'_>> = Vec::new();
        let mut fixed = Fixed::default();
        if let Some(f) = d.pyproject {
            if let Some(text) = text_of(f, out) {
                fixed = Fixed::of(text, out.limits.max_nesting);
                found.extend(python_workspaces(f, text, out.limits));
                let (project, poetry) = {
                    let setup = setup_declares(text, d, out.limits);
                    parse_pyproject(f, text, setup, &read, &mut room, out)
                };
                let python = project.python.clone();
                let own = UvSources::of(text, python.as_deref(), out.limits);
                sources.extend(own.map(|s| (dir.clone(), s)));
                projects.insert(dir, UvProject::of(text, python, out.limits));
                for (facts, conf) in [(project, Confidence::Exact), (poetry, Confidence::Exact)] {
                    if let Some((n, line)) = facts.name.clone() {
                        names.push(NameFact {
                            name: n,
                            version: facts.version.clone(),
                            line,
                            confidence: conf,
                            file: f,
                        });
                    }
                    decls.push((f, facts.deps));
                }
            }
        }
        if let Some(f) = d.setup_cfg {
            if let Some(text) = text_of(f, out) {
                let facts = parse_setup_cfg(f, text, &read, out);
                if let Some((n, line)) = facts.name.clone() {
                    names.push(NameFact {
                        name: n,
                        version: facts.version.clone(),
                        line,
                        confidence: Confidence::Exact,
                        file: f,
                    });
                }
                decls.push((f, facts.deps));
            }
        }
        if let Some(f) = d.setup_py {
            if let Some(text) = text_of(f, out) {
                let facts = parse_setup_py(f, text, names.is_empty(), fixed, out);
                if let Some((n, line)) = facts.name.clone() {
                    names.push(NameFact {
                        name: n,
                        version: None,
                        line,
                        confidence: Confidence::Inferred,
                        file: f,
                    });
                }
                decls.push((f, facts.deps));
            }
        }
        let manifest = d
            .pyproject
            .or(d.setup_cfg)
            .or(d.setup_py)
            .or(d.reqs.first().copied())
            .or(d.locks.first().copied());
        let Some(manifest) = manifest else { continue };
        let name = names.into_iter().next();
        let role = classify_role(&manifest.path);
        let idx = out.module(Module {
            ecosystem: Ecosystem::Pypi,
            build_system: BuildSystem::Python,
            path: dir.clone(),
            manifest_path: manifest.path.clone(),
            name: name.as_ref().map(|n| n.name.clone()),
            role,
            parent: None,
            // The line that declares the name, in whichever of the
            // project's files does (pyproject, setup.cfg or setup.py).
            provenance: match &name {
                Some(n) if n.line.is_some() => n.file.at(n.line),
                _ => manifest.at(None),
            },
        });
        if let Some(n) = &name {
            if role == ModuleRole::Primary {
                out.publish(Publication {
                    module: idx,
                    coordinate: Coordinate::new(Ecosystem::Pypi, &n.name),
                    version: n.version.clone(),
                    confidence: n.confidence,
                    provenance: n.file.at(n.line),
                });
            }
        }
        let info = PyModuleInfo {
            idx,
            version: name.as_ref().and_then(|n| n.version.clone()),
            name: name.map(|n| Coordinate::new(Ecosystem::Pypi, &n.name).name),
        };
        dir_modules.insert(dir.clone(), info.clone());
        pending.push((info, decls));
    }

    note_python_members(found, files, symlinks, submodules, out);
    apply_uv_sources(&sources, &projects, &mut pending, &mut room, out);

    // Phase 2: declared dependencies (path deps resolve against phase 1).
    for (info, decls) in &pending {
        for (f, deps) in decls {
            for d in deps {
                emit_py_dep(out, f, info, d, &dir_modules);
            }
        }
    }

    // Requirements files, following `-r` includes.
    let by_path: HashMap<&str, &SourceFile> = files.iter().map(|f| (f.path.as_str(), *f)).collect();
    let mut parsed_reqs: HashMap<String, Vec<ReqEntry>> = HashMap::new();
    for d in drafts.values() {
        for f in &d.reqs {
            if let Some(text) = text_of(f, out) {
                let entries = parse_requirements(f, text, out);
                parsed_reqs.insert(f.path.clone(), entries);
            }
        }
    }
    let work = Budget::new(out.limits.max_steps / REQUIREMENTS_STEP);
    for (dir, d) in &drafts {
        let Some(info) = dir_modules.get(dir) else {
            continue;
        };
        let packaged = d.pyproject.or(d.setup_cfg).or(d.setup_py).is_some();
        let mut read = HashSet::new();
        for f in d.reqs.iter().copied() {
            let mut stack = vec![f.path.clone()];
            let mut scope = requirements_scope(&f.path);
            // A requirements file that installs the packaged module itself
            // (`-e .`, `.[extras]`) describes an environment around it
            // (tooling, docs, tests), not the package's own dependencies,
            // which its manifest declares.
            if scope == Scope::Compile
                && packaged
                && installs_self(f, info, parsed_reqs.get(&f.path), &dir_modules)
            {
                scope = Scope::Dev;
            }
            emit_requirements(
                out,
                f,
                info,
                scope,
                &mut stack,
                &parsed_reqs,
                &mut read,
                &work,
                &by_path,
                &dir_modules,
            );
        }
    }

    // Lockfiles last, so they can borrow the declared scopes.
    for (dir, d) in &drafts {
        let Some(info) = dir_modules.get(dir) else {
            continue;
        };
        // The extras that the build requirements ask for: no lockfile has them
        // for their own sake. Each entry of the package repeats those it has;
        // one that is not kept here counts as not listed.
        let mut asked: HashMap<String, BTreeSet<String>> = HashMap::new();
        if !d.locks.is_empty() {
            let rows = out.o.dependencies.iter();
            for x in rows.filter(|x| x.module == info.idx && x.scope == Scope::Build) {
                let extras = extras_of(&x.raw_name).filter(|e| e.len() <= MAX_EXTRA);
                let all = asked.entry(x.coordinate.name.clone()).or_default();
                for e in extras {
                    if all.len() < MAX_EXTRAS {
                        all.insert(e.to_string());
                    }
                }
            }
        }
        for f in &d.locks {
            let Some(text) = text_of(f, out) else {
                continue;
            };
            let (root, errs) = toml_lite::parse(text, out.limits.max_nesting);
            report_toml_errors(out, f, &errs);
            if let Some((line, version)) = unknown_py_lock(&f.path, &root) {
                out.unknown_lock(f, line, &version);
                continue;
            }
            let poetry = basename(&f.path) == "poetry.lock";
            let mut conditions = Conditions::new(poetry);
            let (pkgs, entries) = match poetry {
                false => uv_packages(&root, &mut conditions),
                true => poetry_packages(dir, &root, &mut conditions),
            };
            let of = pending.iter().filter(|(i, _)| i.idx == info.idx);
            let written = of.flat_map(|(_, decls)| decls);
            let written = written.flat_map(|(_, deps)| deps);
            let mut declared = Asked::of_all(dir, written, &mut conditions, poetry);
            Asked::refuse(&mut declared, &entries);
            let rows = out.o.dependencies.iter();
            let rows = rows.filter(|x| x.module == info.idx && x.source == DepSource::Declared);
            let in_list = |x: &&Dependency| is_requirements(&x.provenance.path);
            declared.extend(rows.filter(in_list).map(Asked::of_row));
            let python = match poetry {
                false => root.get("requires-python"),
                true => root.path(&["metadata", "python-versions"]),
            };
            // uv: the platforms that the project is limited to.
            let limits = root.get("supported-markers").and_then(|m| m.as_arr());
            let limits = limits.unwrap_or(&[]).iter().filter_map(|m| m.as_str());
            let limits: Vec<usize> = limits.map(|m| conditions.add(Some(m), None)).collect();
            let mut envs = Envs::new(python.and_then(|p| p.as_str()), &limits, conditions);
            if declared.iter().any(|a| a.last_of > 0) {
                let mut met = |a: &Asked| !envs.met(a.need.when, &of_poetry(true)).may.is_empty();
                let there: Vec<bool> = declared.iter().map(&mut met).collect();
                let mut i = 0..;
                declared.retain(|a| {
                    let i = i.next().unwrap_or_default();
                    !there[i - a.last_of..i].contains(&true)
                });
            }
            let lock = Lock {
                pkgs,
                entries,
                envs,
                conflicts: uv_conflicts(&root),
                extras: table_of(&root, &["extras"])
                    .iter()
                    .map(|(e, needs)| (norm_py(e), poetry_extra_names(needs)))
                    .collect(),
                poetry,
            };
            emit_lock(out, f, info, lock, &declared, &asked, &dir_modules);
        }
    }
}

/// The version of a `uv.lock` or `poetry.lock` whose format is not known, and
/// its line. A `uv.lock` always has a version (its `revision` only adds to
/// what an older uv reads); a `poetry.lock` of an early Poetry has none, and
/// what Poetry says of a newer minor version is that it may not be compatible.
fn unknown_py_lock(path: &str, root: &toml_lite::Value) -> Option<(Option<u32>, String)> {
    let text = |v: &toml_lite::Value| match v {
        toml_lite::Value::Str(s, _) | toml_lite::Value::Other(s, _) => s.clone(),
        _ => String::new(),
    };
    let (v, known): (_, &[&str]) = if basename(path) == "uv.lock" {
        (root.get("version"), &["1"])
    } else {
        let v = root.path(&["metadata", "lock-version"])?;
        (Some(v), &["1", "1.0", "1.1", "2", "2.0", "2.1"])
    };
    // A file without anything in it lists nothing, whatever its version.
    if v.is_none() && root.get("package").is_none() {
        return None;
    }
    let version = v.map(text).unwrap_or_default();
    (!known.contains(&version.as_str())).then(|| (v.map(toml_lite::Value::line), version))
}

/// Note a Pipfile that declares something: a table other than those that
/// configure Pipenv is a group of packages.
fn note_pipfile(f: &SourceFile, out: &mut Out<'_>) {
    let Some(text) = text_of(f, out) else { return };
    let (root, errs) = toml_lite::parse(text, out.limits.max_nesting);
    report_toml_errors(out, f, &errs);
    let group = |(k, v): &&(String, toml_lite::Value)| {
        !matches!(k.as_str(), "requires" | "scripts" | "pipenv")
            && v.as_table().is_some_and(|t| !t.is_empty())
    };
    if let Some((_, v)) = root.as_table().unwrap_or(&[]).iter().find(group) {
        out.info(
            f.at(Some(v.line())),
            DiagCode::UnevaluatedExpression,
            not_in_full::SECTION,
        );
    }
}

/// Most places of one package that are read, and most characters of one: every
/// requirement of the package repeats them.
const MAX_SOURCES: usize = 4;
const MAX_PLACE: usize = 300;
/// Most bytes of places that the requirements of one snapshot repeat, over
/// [`SOURCES_PER_BYTE`] times the bytes of its pyproject.toml files.
const MIN_SOURCES_ROOM: usize = 1 << 20;
const SOURCES_PER_BYTE: usize = 4;
/// Most requirements that the entries of the table of Poetry make of those of
/// `[project]`, beside [`MAX_SOURCES`] for each.
const MIN_ENRICHED: usize = 1 << 12;
/// Most extras of one build requirement that are looked for in a lockfile, and
/// most bytes of one.
const MAX_EXTRAS: usize = 16;
const MAX_EXTRA: usize = 64;
/// Stands for a place that is not said.
const UNSAID: &str = "...";

/// One place that uv takes a package from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UvPlace {
    /// A URL (`git+` before one of git).
    Url(String),
    /// A local path, relative to the file that says it; from the root of the
    /// repository with a `/`.
    Path(String),
    /// A member of the workspace, by its name. [`apply_uv_sources`] makes a
    /// path of it.
    Member,
}

/// At most [`MAX_PLACE`] characters of a place.
fn short_place(s: String) -> String {
    match s.char_indices().nth(MAX_PLACE) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s,
    }
}

/// `git+` and the URL `git` at `rev`. The `@` in a revision (`left@1.2`) is
/// written as in a URL, so that the last one of the text is before it.
fn at_revision(git: &str, rev: Option<&str>) -> String {
    match rev {
        Some(rev) => format!("git+{git}@{}", rev.replace('@', "%40")),
        None => format!("git+{git}"),
    }
}

impl UvPlace {
    /// The place that an entry of `[tool.uv.sources]` or of a Poetry
    /// dependency names; `None` for a registry.
    fn of(entry: &toml_lite::Value) -> Option<UvPlace> {
        let text = |k: &str| entry.get(k).and_then(|x| x.as_str());
        let git = text("git").map(|git| {
            let rev = ["rev", "tag", "branch"].iter().find_map(|k| text(k));
            at_revision(git, rev)
        });
        let url = git.or_else(|| text("url").map(str::to_string));
        // Poetry has two names for the path of an archive, and a folder below
        // that of a project.
        let path = || {
            let p = text("path").or_else(|| text("file"))?;
            Some(UvPlace::Path(short_place(match text("subdirectory") {
                Some(sub) => format!("{}/{sub}", p.trim_end_matches('/')),
                None => p.into(),
            })))
        };
        let member = || {
            let is = entry.get("workspace").is_some_and(|w| w.is_true());
            is.then_some(UvPlace::Member)
        };
        let url = url.map(|u| UvPlace::Url(short_place(u)));
        url.or_else(path).or_else(member)
    }

    fn text(&self) -> &str {
        match self {
            UvPlace::Url(s) | UvPlace::Path(s) => s,
            UvPlace::Member => "workspace",
        }
    }
}

/// Where uv or Poetry takes a package from, when that is not only a registry.
#[derive(Debug, Default, Clone)]
struct UvSource {
    /// The first [`MAX_SOURCES`] places.
    places: Vec<UvPlace>,
    /// There are others.
    more: bool,
    /// It is taken from a registry too.
    otherwise: bool,
}

impl UvSource {
    /// One more place; `None` for a registry.
    fn take(&mut self, place: Option<UvPlace>) {
        match place {
            None => self.otherwise = true,
            Some(p) if self.places.contains(&p) => {}
            Some(_) if self.places.len() == MAX_SOURCES => self.more = true,
            Some(p) => self.places.push(p),
        }
    }
}

/// `[tool.uv.sources]` of one pyproject.toml, and the members it hands them
/// down to.
#[derive(Debug, Default)]
struct UvSources {
    /// By normalized name. A package that comes from a registry has an entry
    /// without a place: it keeps the one of the workspace out.
    of: HashMap<String, UvSource>,
    /// The members of its workspace, when it is the root of one.
    members: Option<Vec<String>>,
    /// What `override-dependencies` takes from a URL, for a package without a
    /// source. Only those of the root count.
    overrides: HashMap<String, UvSource>,
    /// The same of `constraint-dependencies`.
    constraints: HashMap<String, UvSource>,
    /// The packages that `override-dependencies` names: what it says stands
    /// for every requirement, with its marker and the source of the root.
    overridden: HashSet<String>,
}

impl UvSources {
    /// `python`: the versions of Python that it is for.
    fn of(pyproject: &str, python: Option<&str>, limits: &Limits) -> Option<UvSources> {
        let (root, _) = toml_lite::parse(pyproject, limits.max_nesting);
        let uv = root.path(&["tool", "uv"])?;
        let mut out = UvSources::default();
        let mut pythons = Pythons::new(python);
        for (name, v) in table_of(uv, &["sources"]) {
            let mut s = UvSource::default();
            let mut always = false;
            for entry in v.as_arr().unwrap_or(std::slice::from_ref(v)) {
                let text = |k: &str| entry.get(k).and_then(|x| x.as_str());
                // One for other versions of Python is of no build.
                if pythons.leave_out(text("marker"), None) {
                    continue;
                }
                let limited = ["marker", "extra", "group"]
                    .iter()
                    .any(|k| text(k).is_some());
                always |= !limited;
                s.take(UvPlace::of(entry));
            }
            s.otherwise |= !always;
            out.of.insert(norm_py(name), s);
        }
        for (list, of) in [
            ("override-dependencies", &mut out.overrides),
            ("constraint-dependencies", &mut out.constraints),
        ] {
            for v in uv.get(list).and_then(|v| v.as_arr()).unwrap_or(&[]) {
                let Some(r) = v.as_str().and_then(parse_pep508) else {
                    continue;
                };
                if list == "override-dependencies" {
                    out.overridden.insert(norm_py(&r.name));
                }
                let Some(url) = r.url else { continue };
                let s: &mut UvSource = of.entry(norm_py(&r.name)).or_default();
                s.take(Some(UvPlace::Url(short_place(url))));
                s.otherwise |= r.marker.is_some();
            }
        }
        out.members = uv.path(&["workspace", "members"]).map(|members| {
            let items = |v: Option<&toml_lite::Value>| -> Vec<String> {
                let items = v.and_then(|v| v.as_arr()).into_iter().flatten();
                items
                    .filter_map(|m| m.as_str())
                    .map(str::to_string)
                    .collect()
            };
            let mut all = items(Some(members));
            let out = items(uv.path(&["workspace", "exclude"]));
            all.extend(out.iter().map(|e| format!("!{e}")));
            all
        });
        let places = [&out.of, &out.overrides, &out.constraints];
        let any = places.iter().any(|p| !p.is_empty()) || !out.overridden.is_empty();
        (any || out.members.is_some()).then_some(out)
    }
}

/// A pyproject.toml, for uv.
struct UvProject<'t> {
    text: &'t str,
    /// Its `requires-python`.
    python: Option<String>,
    /// The markers of which uv wants one to be met, if there are any. Only those
    /// of the root of a workspace count.
    environments: Vec<String>,
}

impl<'t> UvProject<'t> {
    fn of(text: &'t str, python: Option<String>, limits: &Limits) -> Self {
        let mut environments = Vec::new();
        // Most projects say nothing of them.
        if text.contains("environments") {
            let (root, _) = toml_lite::parse(text, limits.max_nesting);
            let all = root.path(&["tool", "uv", "environments"]);
            let all = all.map_or(&[][..], |v| v.as_arr().unwrap_or(std::slice::from_ref(v)));
            environments.extend(all.iter().filter_map(|m| m.as_str()).map(str::to_string));
        }
        UvProject {
            text,
            python,
            environments,
        }
    }
}

/// The versions of Python that all of these are for, as one text: uv locks a
/// workspace for these. One that is not understood, or has no room, is not in
/// it.
fn common_python<'p>(all: impl Iterator<Item = &'p str>) -> String {
    let mut texts: BTreeSet<&str> = BTreeSet::new();
    let mut len = 0;
    for text in all.map(str::trim) {
        let known = !text.is_empty() && !text.contains('|');
        let fits = len + text.len() < crate::python_marker::MAX_MARKER;
        if known && fits && parse_range(Ecosystem::Pypi, text).is_some() && texts.insert(text) {
            len += text.len() + 1;
        }
    }
    texts.into_iter().collect::<Vec<_>>().join(",")
}

/// Leave out what no version of Python has that every project of a uv workspace
/// is for, and read the sources of its projects again for these versions.
/// `inside` has the folder of the root of each project that is certain to be in
/// one, with its own.
fn narrow_to_workspace<'d>(
    inside: &[Option<(&'d str, &'d str)>],
    projects: &HashMap<&str, UvProject<'_>>,
    pending: &mut [(PyModuleInfo, Vec<FileDeps<'_>>)],
    limits: &Limits,
) -> HashMap<String, UvSources> {
    let mut asked: HashMap<&str, Vec<&str>> = HashMap::new();
    for (root, dir) in inside.iter().flatten() {
        let python = projects.get(dir).and_then(|p| p.python.as_deref());
        asked.entry(root).or_default().extend(python);
    }
    let mut common: HashMap<&str, (String, Pythons)> = HashMap::new();
    for (root, all) in asked {
        let text = common_python(all.into_iter());
        let pythons = Pythons::new(Some(&text));
        // uv refuses a workspace that no version of Python is for.
        if !pythons.is_empty() {
            common.insert(root, (text, pythons));
        }
    }
    let mut sources = HashMap::new();
    for ((_, decls), at) in pending.iter_mut().zip(inside) {
        let Some((root, dir)) = at else { continue };
        let Some((text, pythons)) = common.get_mut(root) else {
            continue;
        };
        for d in decls.iter_mut().flat_map(|(_, deps)| deps) {
            if !d.poetry && d.left_out.is_none() {
                d.leave_out(pythons);
            }
        }
        let own = projects
            .get(dir)
            .filter(|p| p.python.as_deref() != Some(text));
        let own = own.and_then(|p| UvSources::of(p.text, Some(text), limits));
        sources.extend(own.map(|s| (dir.to_string(), s)));
    }
    sources
}

/// Leave out the requirements that uv installs in none of the `environments` of
/// the project, or of the root of its workspace. `inside` is that of
/// [`narrow_to_workspace`], and `above` has the folder of a workspace that a
/// project may be in.
fn narrow_to_environments(
    inside: &[Option<(&str, &str)>],
    above: &[Option<&str>],
    projects: &HashMap<&str, UvProject<'_>>,
    pending: &mut [(PyModuleInfo, Vec<FileDeps<'_>>)],
) {
    if projects.values().all(|p| p.environments.is_empty()) {
        return;
    }
    for (((_, decls), inside), above) in pending.iter_mut().zip(inside).zip(above) {
        let dir = decls.first().map(|(f, _)| py_module_dir(&f.path));
        // Nothing is certain of one that may be in a workspace.
        let own = dir.filter(|_| above.is_none()).map(|dir| (dir, dir));
        let Some((root, dir)) = inside.or(own) else {
            continue;
        };
        let environments = projects.get(root).map(|p| p.environments.as_slice());
        let environments = environments.unwrap_or_default();
        if environments.is_empty() {
            continue;
        }
        let mut conditions = Conditions::new(false);
        let limits: Vec<usize> = environments
            .iter()
            .map(|m| conditions.add(Some(m), None))
            .collect();
        let mut limited: Vec<(&mut RawDep, usize)> = Vec::new();
        for d in decls.iter_mut().flat_map(|(_, deps)| deps) {
            let counts = !d.poetry && d.left_out.is_none() && d.scope != Scope::Build;
            if let (true, Some(marker)) = (counts, d.marker.as_deref()) {
                let at = conditions.add(Some(marker), None);
                limited.push((d, at));
            }
        }
        let python = projects.get(dir).and_then(|p| p.python.as_deref());
        let mut envs = Envs::new(python, &limits, conditions);
        // uv refuses a project that is for no environment.
        if envs.all().is_empty() {
            continue;
        }
        let any = Extras::any();
        for (d, at) in limited {
            if envs.met(at, &any).may.is_empty() {
                d.left_out = d.marker.clone();
                d.url = None;
            }
        }
    }
}

/// Give each requirement of a manifest the places that uv takes it from: those
/// of its own pyproject.toml, else those of the workspace it is a member of.
/// One that comes from several places becomes one for each, and all of them
/// say every place. Poetry's tables have places of their own.
///
/// `room` is the most bytes that the places may take, since each requirement
/// repeats them. What has no room, or is one place too many, is noted.
fn apply_uv_sources(
    sources: &HashMap<String, UvSources>,
    projects: &HashMap<&str, UvProject<'_>>,
    pending: &mut [(PyModuleInfo, Vec<FileDeps<'_>>)],
    room: &mut usize,
    out: &mut Out<'_>,
) {
    let max = out.limits.max_facts_per_file;
    let roots: HashMap<&str, Selection<'_>> = sources
        .iter()
        .filter_map(|(dir, s)| {
            let globs = s.members.as_ref()?.iter().map(String::as_str);
            Some((dir.as_str(), Selection::new(globs)))
        })
        .collect();
    let mut work = Work::new(MAX_STEPS);
    let mut all_above: Vec<Option<&str>> = Vec::with_capacity(pending.len());
    // The root of the workspace that each project is certain to be in.
    let mut inside: Vec<Option<(&str, &str)>> = Vec::with_capacity(pending.len());
    // The members of each workspace by name, for a source that says no more.
    let named = |s: &UvSources| s.of.values().any(|s| s.places.contains(&UvPlace::Member));
    let named = sources.values().any(named);
    let mut members: HashMap<(&str, String), String> = HashMap::new();
    for (info, decls) in pending.iter() {
        let Some((first, _)) = decls.first() else {
            all_above.push(None);
            inside.push(None);
            continue;
        };
        let dir = py_module_dir(&first.path);
        let has_project = basename(&first.path) == "pyproject.toml";
        let mut certain = None;
        let own = sources.get(dir);
        // The nearest workspace above is the only one that counts. One whose
        // members were not all compared may have this one.
        let above = if own.is_some_and(|s| s.members.is_some()) || dir.is_empty() {
            None
        } else {
            ups(dirname(dir)).find(|d| roots.contains_key(d))
        };
        let above = above.filter(|root| {
            let rel = match root.is_empty() {
                true => dir,
                false => dir.get(root.len() + 1..).unwrap_or_default(),
            };
            let selects = roots[root].selects(rel, &parts(rel), &mut work);
            if matches!(selects, Ok(true)) && has_project {
                certain = Some((*root, dir));
            }
            // No file is above the first folder.
            if certain.is_some() && !root.is_empty() {
                out.info(first.at(None), DiagCode::WorkspaceRoot, *root);
            }
            selects.unwrap_or(true)
        });
        let root = above.or((roots.contains_key(dir)).then_some(dir));
        if let (true, Some(root), Some(name)) = (named, root, &info.name) {
            members.insert((root, name.clone()), dir.to_string());
        }
        all_above.push(above);
        let own_root = roots.contains_key(dir).then_some((dir, dir));
        inside.push(certain.or(own_root));
    }
    narrow_to_environments(&inside, &all_above, projects, pending);
    if sources.is_empty() {
        return share_places(pending, all_above, room, out);
    }
    let narrowed = narrow_to_workspace(&inside, projects, pending, out.limits);
    let sources_of = |dir: &str| narrowed.get(dir).or_else(|| sources.get(dir));
    for ((_, decls), above) in pending.iter_mut().zip(&all_above) {
        let Some(dir) = decls.first().map(|(f, _)| py_module_dir(&f.path)) else {
            continue;
        };
        let own = sources_of(dir);
        let theirs = above.and_then(|root| Some((root, sources_of(root)?)));
        // The project that has a say in what all of the workspace takes.
        let top = theirs.map(|(_, s)| s).or(own);
        let top_dir = above.unwrap_or(dir);
        for (f, deps) in decls.iter_mut() {
            let mut unsaid: Option<u32> = None;
            let mut all = Vec::with_capacity(deps.len());
            for (i, mut d) in std::mem::take(deps).into_iter().enumerate() {
                let name = norm_py(&d.name);
                // A build has none of the two.
                let top = top.filter(|_| d.scope != Scope::Build);
                let overridden = top.is_some_and(|t| t.overridden.contains(&name));
                if overridden && !d.poetry {
                    d.left_out = None;
                    d.url = None;
                }
                // A source counts before a URL, also one of an override; beside
                // an override only that of the root does.
                let own = own.filter(|_| !(overridden && theirs.is_some()));
                let found = match own.and_then(|s| s.of.get(&name)) {
                    Some(s) => Some((None, s)),
                    None => theirs
                        .and_then(|(r, t)| Some((Some(r), t.of.get(&name)?)))
                        .or_else(|| Some((None, top?.overrides.get(&name)?)))
                        .or_else(|| Some((None, top?.constraints.get(&name)?))),
                };
                let found = found.filter(|(_, s)| !s.places.is_empty());
                let settled = d.poetry || d.path.is_some() || d.left_out.is_some();
                let (Some((root, s)), false, true) = (found, settled, i <= max) else {
                    all.push(d);
                    continue;
                };
                let mut changed = None;
                let member = s.places.iter().position(|p| *p == UvPlace::Member);
                if let Some(i) = member
                    && let Some(dir) = members.get(&(top_dir, name))
                {
                    let s = changed.get_or_insert_with(|| s.clone());
                    s.places[i] = UvPlace::Path(format!("/{dir}"));
                }
                // Where the source does not count, the URL of the requirement
                // does.
                if let (Some(url), true) = (&d.url, s.otherwise) {
                    let s = changed.get_or_insert_with(|| s.clone());
                    s.otherwise = false;
                    s.take(Some(UvPlace::Url(short_place(url.clone()))));
                }
                let s = changed.as_ref().unwrap_or(s);
                if s.more {
                    unsaid.get_or_insert(d.line);
                }
                // A path is relative to the file that says it.
                let from = |p: &str| match root {
                    None => p.to_string(),
                    Some(root) => match join_norm(root, p) {
                        Some(p) => format!("/{p}"),
                        None => format!("{}{p}", "../".repeat(parts(dir).len())),
                    },
                };
                if !d.take_places(s, &from, room, &mut all) {
                    unsaid.get_or_insert(d.line);
                }
            }
            *deps = all;
            if let Some(line) = unsaid {
                out.info(
                    f.at(Some(line)),
                    DiagCode::PackagePlace,
                    not_in_full::SOURCES,
                );
            }
        }
    }
    share_places(pending, all_above, room, out);
}

/// Say at each requirement without a place those that another requirement of
/// the same package has, in the same project or, with uv, in the same
/// workspace: one environment has the package once. A build has an environment
/// of its own. `above` has the folder of the root of the workspace of each.
fn share_places(
    pending: &mut [(PyModuleInfo, Vec<FileDeps<'_>>)],
    above: Vec<Option<&str>>,
    room: &mut usize,
    out: &mut Out<'_>,
) {
    let of_project = |d: &RawDep| d.scope != Scope::Build && d.left_out.is_none();
    let mut places: HashMap<(&str, String), UvSource> = HashMap::new();
    for ((_, decls), above) in pending.iter().zip(&above) {
        for (f, deps) in decls {
            let dir = dirname(&f.path);
            let key = above.unwrap_or(dir);
            for d in deps.iter().filter(|d| of_project(d) && !d.name.is_empty()) {
                let place = match (&d.url, &d.path) {
                    (Some(url), _) => UvPlace::Url(short_place(url.clone())),
                    (None, Some(p)) => match join_norm(dir, strip_extras(p)) {
                        Some(p) => UvPlace::Path(short_place(format!("/{p}"))),
                        None => UvPlace::Url(UNSAID.into()),
                    },
                    _ => continue,
                };
                let all = places.entry((key, norm_py(&d.name))).or_default();
                all.take(Some(place));
            }
        }
    }
    if places.is_empty() {
        return;
    }
    // The keys are of the paths of the files, which stay.
    for ((_, decls), above) in pending.iter_mut().zip(&above) {
        for (f, deps) in decls {
            let key = above.unwrap_or(dirname(&f.path));
            let mut unsaid: Option<u32> = None;
            for d in deps.iter_mut().filter(|d| of_project(d)) {
                if d.url.is_some() || d.path.is_some() || d.sourced.is_some() {
                    continue;
                }
                let Some(s) = places.get(&(key, norm_py(&d.name))) else {
                    continue;
                };
                let spec = d.spec.as_deref().unwrap_or_default();
                let bound = if d.poetry { "" } else { spec };
                let said: usize = s.places.iter().map(|p| p.text().len()).sum();
                let need = said + (s.places.len() + 1) * (spec.len() + " @  || ".len());
                let fits = need <= *room;
                *room -= need.min(*room);
                let mut said: Vec<&str> = s.places.iter().map(UvPlace::text).collect();
                if !fits {
                    said.clear();
                }
                if s.more || !fits {
                    said.push(UNSAID);
                    unsaid.get_or_insert(d.line);
                }
                let own = if spec.is_empty() { "*" } else { spec };
                let texts = said
                    .iter()
                    .map(|p| format!("{bound} @ {p}").trim().to_string());
                // Its own bound first: another requirement has the places.
                let texts: Vec<String> = [own.to_string()].into_iter().chain(texts).collect();
                d.sourced = Some(texts.join(" || "));
                d.several = true;
            }
            if let Some(line) = unsaid {
                out.info(
                    f.at(Some(line)),
                    DiagCode::PackagePlace,
                    not_in_full::SOURCES,
                );
            }
        }
    }
}

/// What requirements say of a version, with the line of the first, by
/// normalized name.
pub(crate) type ByName = BTreeMap<String, (String, u32)>;

/// The `override-dependencies` of uv in a pyproject.toml, those of one package
/// joined by `||`, and whether it is the root of a workspace: uv reads those of
/// the root only. `None`: neither is there.
pub(crate) fn uv_overrides(pyproject: &str) -> Option<(ByName, bool)> {
    let (root, _) = toml_lite::parse(pyproject, Limits::DEFAULT.max_nesting);
    let uv = root.path(&["tool", "uv"])?;
    let list = uv.get("override-dependencies").and_then(|v| v.as_arr());
    let mut all = ByName::new();
    for v in list.unwrap_or(&[]) {
        let Some(r) = v.as_str().and_then(parse_pep508) else {
            continue;
        };
        let what = match r.url {
            Some(url) => format!("@ {url}"),
            None => r.spec.unwrap_or_else(|| "*".into()),
        };
        // Two for one package have markers.
        let of = all.entry(norm_py(&r.name));
        let (said, _) = of
            .and_modify(|(said, _)| *said = format!("{said} || {what}"))
            .or_insert((what, v.line()));
        // Every requirement of the package repeats it.
        if said.len() > MAX_PLACE {
            *said = format!("@ {UNSAID}");
        }
    }
    let workspace = uv.get("workspace").is_some();
    (workspace || !all.is_empty()).then_some((all, workspace))
}

/// Whether a setup.py or setup.cfg says what a `dynamic` pyproject.toml
/// leaves out: setuptools builds the project, or one of the two names a
/// requirement. A setup.cfg that only configures a linter does not.
fn setup_declares(pyproject: &str, d: &PyDraft<'_>, limits: &Limits) -> bool {
    let (root, _) = toml_lite::parse(pyproject, limits.max_nesting);
    // Without a build system nothing says that setuptools reads these files.
    let backend = root.path(&["build-system", "build-backend"]);
    let setuptools = match backend {
        Some(b) => b.as_str().is_some_and(|b| b.starts_with("setuptools")),
        None => root.get("build-system").is_some(),
    };
    let text = |f: Option<&SourceFile>| -> Option<String> {
        Some(std::str::from_utf8(&f?.bytes).ok()?.to_string())
    };
    let py = text(d.setup_py);
    let cfg = text(d.setup_cfg);
    if setuptools {
        return d.setup_py.is_some() || d.setup_cfg.is_some();
    }
    let max = limits.max_facts_per_file.saturating_mul(10);
    py.is_some_and(|t| {
        py_tokens(&t, max)
            .iter()
            .any(|(k, _)| matches!(k, PyTok::Ident(n) if SETUP_REQUIREMENTS.contains(&n.as_str())))
    }) || cfg.is_some_and(|t| {
        parse_ini(&t).iter().any(|(sec, entries)| {
            sec == "options.extras_require"
                || (sec == "options"
                    && entries
                        .iter()
                        .any(|(k, ..)| SETUP_REQUIREMENTS.contains(&k.as_str())))
        })
    })
}

/// The uv and Rye workspaces that the pyproject.toml `f` is the root of, and
/// the line of their members.
fn python_workspaces<'f>(
    f: &'f SourceFile,
    text: &str,
    limits: &Limits,
) -> Vec<(&'f SourceFile, u32, Workspace<'f>)> {
    let (root, _) = toml_lite::parse(text, limits.max_nesting);
    let list = |v: Option<&toml_lite::Value>| -> Vec<String> {
        let items = v.and_then(|v| v.as_arr()).into_iter().flatten();
        items
            .filter_map(|m| m.as_str())
            .map(str::to_string)
            .collect()
    };
    let of = |tool: &str| {
        let table = root.path(&["tool", tool, "workspace"])?;
        let members = table.get("members")?;
        let mut entries = list(Some(members));
        entries.extend(list(table.get("exclude")).iter().map(|e| format!("!{e}")));
        let workspace = Workspace {
            dir: dirname(&f.path),
            members: Members::new(entries.iter().map(String::as_str), Syntax::Uv),
            exclude: HashSet::new(),
        };
        Some((f, members.line(), workspace))
    };
    ["uv", "rye"].into_iter().filter_map(of).collect()
}

/// Note the workspaces with a member that has no pyproject.toml here: not
/// in the tree, a symbolic link or a submodule.
fn note_python_members(
    found: Vec<(&SourceFile, u32, Workspace<'_>)>,
    files: &[&SourceFile],
    symlinks: &[String],
    submodules: &[String],
    out: &mut Out<'_>,
) {
    if found.is_empty() {
        return;
    }
    let have: HashSet<&str> = files
        .iter()
        .filter(|f| basename(&f.path) == "pyproject.toml")
        .map(|f| dirname(&f.path))
        .collect();
    let (roots, all): (Vec<_>, Vec<_>) = found.into_iter().map(|(f, l, w)| ((f, l), w)).unzip();
    let notes = crate::members::notes_with_submodules(&all, symlinks, submodules, &have);
    for ((f, line), found) in roots.into_iter().zip(notes) {
        if let Some(msg) = found.note {
            out.info(f.at(Some(line)), DiagCode::UnevaluatedExpression, msg);
        }
    }
}

/// Whether requirements file `f` installs its own module by local path.
fn installs_self(
    f: &SourceFile,
    info: &PyModuleInfo,
    entries: Option<&Vec<ReqEntry>>,
    dir_modules: &HashMap<String, PyModuleInfo>,
) -> bool {
    entries.into_iter().flatten().any(|e| match e {
        ReqEntry::Dep(d) => d.path.as_deref().is_some_and(|p| {
            join_norm(dirname(&f.path), strip_extras(p))
                .and_then(|t| dir_modules.get(&t))
                .is_some_and(|m| m.idx == info.idx)
        }),
        ReqEntry::Include { .. } => false,
    })
}

fn report_toml_errors(out: &mut Out<'_>, f: &SourceFile, errs: &[toml_lite::Error]) {
    for e in errs {
        let code = match e.kind {
            toml_lite::ErrKind::Depth => DiagCode::DepthCap,
            toml_lite::ErrKind::Syntax => DiagCode::ParseError,
        };
        out.warn(f.at(Some(e.line)), code, format!("TOML: {}", e.msg));
    }
}

/// Emit one declared Python dependency of `info`'s module.
fn emit_py_dep(
    out: &mut Out<'_>,
    f: &SourceFile,
    info: &PyModuleInfo,
    d: &RawDep,
    dir_modules: &HashMap<String, PyModuleInfo>,
) {
    let prov = f.at(Some(d.line));
    let mut coord = Coordinate::new(Ecosystem::Pypi, &d.name);
    let spec_constraint = d.bound();
    let sourced = d.sourced.as_deref().map(|s| constraint(s, false));
    if let Some(p) = &d.path {
        let dir = dirname(&f.path);
        let mut version: Option<&str> = None;
        let target = match join_norm(dir, strip_extras(p)) {
            None => Resolution::Unresolved {
                reason: "local path escapes the repository".into(),
            },
            Some(t) => match dir_modules.get(&t) {
                Some(m) if m.idx == info.idx => return, // `-e .`: the module itself
                Some(m) => {
                    if let Some(n) = &m.name {
                        coord = Coordinate::new(Ecosystem::Pypi, n);
                    }
                    version = m.version.as_deref();
                    Resolution::InternalResolved { module: m.idx }
                }
                None => {
                    // Every tool refuses a package of another name there.
                    let code = match d.name.is_empty() {
                        true => DiagCode::UnevaluatedExpression,
                        false => DiagCode::PackagePlace,
                    };
                    out.info(
                        prov.clone(),
                        code,
                        format!(
                            "local path requirement {p:?} has no Python module in this snapshot"
                        ),
                    );
                    Resolution::Unresolved {
                        reason: "local path with no Python manifest".into(),
                    }
                }
            },
        };
        // What is published keeps the range, and a project of this snapshot
        // says itself where it is, unless it is one of several places.
        // The bound says nothing of that project where the tool does not look
        // at it, unless the version it gives is in it.
        let constraint = match target {
            Resolution::InternalResolved { .. } if !d.several => {
                let holds = |c: &Constraint| {
                    let v = crate::version::Version::parse(Ecosystem::Pypi, version?)?;
                    crate::version::parse_range(Ecosystem::Pypi, &c.raw)?.admits(&v)
                };
                spec_constraint.and_then(|c| match holds(&c).unwrap_or(d.held) {
                    true => Some(c),
                    false => sourced.or(Some(c)),
                })
            }
            _ => sourced.or(spec_constraint),
        };
        if coord.name.is_empty() {
            let stem = basename(strip_extras(p).trim_end_matches('/'));
            coord = Coordinate::new(Ecosystem::Pypi, stem);
        }
        if coord.name.is_empty() {
            return;
        }
        out.dep(Dependency {
            use_unknown: false,
            published: None,
            module: info.idx,
            coordinate: coord,
            raw_name: if d.name.is_empty() {
                p.clone()
            } else {
                d.name.clone()
            },
            constraint,
            locked_version: None,
            scope: d.scope,
            source: DepSource::Declared,
            target,
            provenance: prov,
        });
        return;
    }
    if coord.name.is_empty() {
        return;
    }
    // Self-references through extras (`all = ["pkg[a,b]"]`).
    if info.name.as_deref() == Some(coord.name.as_str()) {
        return;
    }
    // A PEP 508 direct reference names no registry package: a VCS URL is a
    // git dependency (matched against corpus clone URLs in phase 2, like
    // npm git specs), anything else is unresolved, never pypi external.
    let mut target = Resolution::Pending;
    // What a build requirement asks for is compared with what a lockfile has.
    let raw_name = match d.scope {
        Scope::Build => with_extras(&d.name, &d.extras),
        _ => d.name.clone(),
    };
    let c = if let Some(url) = &d.url {
        target = Resolution::Unresolved {
            reason: direct_url_reason(url),
        };
        if d.sourced.is_none() {
            out.info(
                prov.clone(),
                DiagCode::UnevaluatedExpression,
                format!("{} is a direct URL reference; no version", d.name),
            );
        }
        sourced.or_else(|| Some(constraint(&format!("@ {url}"), false)))
    } else {
        sourced.or(spec_constraint)
    };
    if let Some(c) = &c {
        if !c.parsed && d.url.is_none() && d.sourced.is_none() && d.left_out.is_none() {
            out.info(
                prov.clone(),
                DiagCode::ParseError,
                format!("unrecognized version constraint {:?} for {}", c.raw, d.name),
            );
        }
    }
    // A compiled pin is a locked fact: `==X` is its locked version.
    let (source, constraint, locked_version) = match (d.pin, &c) {
        (true, Some(k)) if k.parsed => match exact_pin(&k.raw) {
            Some(v) => (DepSource::Locked, None, Some(v)),
            None => (DepSource::Locked, c, None),
        },
        (true, _) => (DepSource::Locked, c, None),
        (false, _) => (DepSource::Declared, c, None),
    };
    out.dep(Dependency {
        use_unknown: false,
        published: None,
        module: info.idx,
        coordinate: coord,
        raw_name,
        constraint,
        locked_version,
        scope: d.scope,
        source,
        target,
        provenance: prov,
    });
}

/// The unresolved reason of a PEP 508 / pip direct URL reference.
fn direct_url_reason(url: &str) -> String {
    let u = url.trim();
    if let Some(rest) = u.strip_prefix("git+") {
        // `git+https://host/o/r.git@ref#egg=x` -> the repository URL.
        let rest = rest.split(['#', '?']).next().unwrap_or(rest);
        // The revision, which can be `feat/x`, follows the last `@` of the
        // path; the one before the host (`git@host:o/r.git`) names a user.
        let path = match rest.split_once("://") {
            Some((scheme, r)) => scheme.len() + 3 + r.find('/').unwrap_or(r.len()),
            None => rest.find(':').map_or(0, |i| i + 1),
        };
        let repo = match rest[path..].rfind('@') {
            Some(i) => &rest[..path + i],
            None => rest,
        };
        return format!("git dependency: {repo}");
    }
    if u.starts_with("file:") {
        return format!("local file URL dependency: {u}");
    }
    for vcs in ["hg+", "svn+", "bzr+"] {
        if u.starts_with(vcs) {
            return format!("{} dependency: {u}", vcs.trim_end_matches('+'));
        }
    }
    format!("direct URL dependency: {u}")
}

/// `==1.2.3` (no wildcard, no other clause) -> `1.2.3`.
fn exact_pin(spec: &str) -> Option<String> {
    let v = spec.trim().strip_prefix("==")?.trim();
    (!v.is_empty() && !v.contains([',', '*', ' ', ';'])).then(|| v.to_string())
}

/// How a requirements file was produced, from its comments.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Compiled {
    /// A pip-compile / uv header, or `# via` annotations.
    annotated: bool,
    /// The header: the file is the output of a compile.
    header: bool,
}

/// `# via` annotation text of a comment line, if it is one.
fn via_text(line: &str) -> Option<&str> {
    let c = line.trim().strip_prefix('#')?.trim();
    let rest = c.strip_prefix("via")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// A `# via` source that names a direct input (`-r requirements.in`,
/// `pkg (pyproject.toml)`, `setup.py`, `setup.cfg`).
fn via_is_direct(v: &str) -> bool {
    let v = v.trim().trim_start_matches('#').trim();
    v.starts_with("-r ")
        || v.starts_with("-c ")
        || ["(pyproject.toml)", "(setup.py)", "(setup.cfg)"]
            .iter()
            .any(|m| v.contains(m))
}

/// Section header comments of hand-maintained freeze files: `# primary`
/// before the direct pins, `# dependencies` before the transitive ones.
fn section_kind(line: &str) -> Option<bool> {
    let c = line.trim().strip_prefix('#')?.trim().to_ascii_lowercase();
    let c = c.trim_end_matches(':');
    match c {
        "primary" | "direct" | "direct dependencies" | "top-level" | "top level" => Some(false),
        "dependencies"
        | "transitive"
        | "transitive dependencies"
        | "indirect"
        | "indirect dependencies"
        | "sub-dependencies"
        | "subdependencies" => Some(true),
        _ => None,
    }
}

fn detect_compiled(lines: &[&str]) -> Compiled {
    let header = lines.iter().take(20).any(|l| {
        let t = l.trim_start();
        t.starts_with('#') && {
            let lower = t.to_ascii_lowercase();
            lower.contains("autogenerated by pip-compile")
                || lower.contains("autogenerated by uv")
                || lower.contains("uv pip compile")
        }
    });
    Compiled {
        annotated: header || lines.iter().any(|l| via_text(l).is_some()),
        header,
    }
}

/// `.[socks]` -> `.`, `../pkg[extra]` -> `../pkg`.
fn strip_extras(p: &str) -> &str {
    match p.find('[') {
        Some(i) if p.ends_with(']') => &p[..i],
        _ => p,
    }
}

/// The steps of [`Limits::max_steps`] that one here counts as: it is a line
/// with `-r` that is followed.
const REQUIREMENTS_STEP: usize = 10;
/// The steps that a requirement takes: it has a row for each module.
const REQUIREMENTS_ROW: usize = 10;

/// The rows of the requirements file `f` for the module of `info`, and of the
/// files that it includes. `stack` has the files on the way to it, and `read`
/// what was read for this module: a file gives the same rows and notes when it
/// is reached again with the same scope and at the same depth, so it is read
/// once for these, however many ways lead to it. Each module has its own rows,
/// so there is an end to the `work` of all of them together: past it a file
/// that a module has itself still gives its own lines, and says that not all
/// that it includes were followed.
#[allow(clippy::too_many_arguments)]
fn emit_requirements<'r>(
    out: &mut Out<'_>,
    f: &'r SourceFile,
    info: &PyModuleInfo,
    scope: Scope,
    stack: &mut Vec<String>,
    parsed: &HashMap<String, Vec<ReqEntry>>,
    read: &mut HashSet<(Scope, usize, &'r str)>,
    work: &Budget,
    by_path: &HashMap<&'r str, &'r SourceFile>,
    dir_modules: &HashMap<String, PyModuleInfo>,
) {
    if !read.insert((scope, stack.len(), &f.path)) {
        return;
    }
    let Some(entries) = parsed.get(&f.path) else {
        return;
    };
    let own = stack.first().and_then(|p| by_path.get(p.as_str()));
    let own = own.copied();
    let cut = |out: &mut Out<'_>| {
        if let Some(own) = own {
            out.info(
                own.at(None),
                DiagCode::UnevaluatedExpression,
                not_in_full::WORK,
            );
        }
    };
    for e in entries {
        let more = work.spend(match e {
            ReqEntry::Dep(_) => REQUIREMENTS_ROW,
            ReqEntry::Include { .. } => 1,
        });
        if !more && stack.len() > 1 {
            return cut(out);
        }
        match e {
            ReqEntry::Dep(d) => {
                let d = RawDep {
                    scope: d.scope.max(scope),
                    ..RawDep::clone(d)
                };
                emit_py_dep(out, f, info, &d, dir_modules);
            }
            ReqEntry::Include {
                target,
                constraint,
                line,
            } => {
                let prov = f.at(Some(*line));
                // A `-c` constraints file pins versions; it adds no deps.
                if *constraint {
                    continue;
                }
                let Some(path) = join_norm(dirname(&f.path), target) else {
                    out.info(
                        prov,
                        DiagCode::UnevaluatedExpression,
                        format!("include {target:?} escapes the repository"),
                    );
                    continue;
                };
                let Some(inc) = by_path.get(path.as_str()) else {
                    out.info(
                        prov,
                        DiagCode::UnevaluatedExpression,
                        format!("included requirements file {path:?} was not read"),
                    );
                    continue;
                };
                if stack.contains(&path) {
                    continue;
                }
                if !more {
                    cut(out);
                    continue;
                }
                if stack.len() > out.limits.max_indirection {
                    out.warn(
                        prov,
                        DiagCode::DepthCap,
                        format!(
                            "requirements include chain deeper than {}",
                            out.limits.max_indirection
                        ),
                    );
                    continue;
                }
                stack.push(path);
                emit_requirements(
                    out,
                    inc,
                    info,
                    scope,
                    stack,
                    parsed,
                    read,
                    work,
                    by_path,
                    dir_modules,
                );
                stack.pop();
            }
        }
    }
}

/// `-r`, `-c`, `-e`, path and URL entries, PEP 508 lines with markers,
/// `\` continuations, inline comments and per-line `--hash` options.
///
/// Compiled files are recognized from their comments, never by running
/// anything: with a pip-compile / uv header or `# via` annotations, a
/// requirement whose `# via` names no direct input (`-r x.in`,
/// `pkg (pyproject.toml)`) is a transitive pin; in a hand-written freeze
/// file, requirements under a `# dependencies` header that follows a
/// `# primary` header are pins.
///
/// Pins taken from comments alone, without a header or a `# via` on every
/// entry, do not say that the file lists every package: that is noted.
fn parse_requirements(f: &SourceFile, text: &str, out: &mut Out<'_>) -> Vec<ReqEntry> {
    let scope = requirements_scope(&f.path);
    let mut entries = Vec::new();
    let mut logical = String::new();
    let mut start_line = 0u32;
    let lines: Vec<&str> = text.lines().collect();
    let compiled = detect_compiled(&lines);
    // Index into `entries` of the requirement the next `# via` lines annotate.
    let mut via_owner: Option<usize> = None;
    let mut via_direct = false;
    // Whether that requirement has a `# via`, its line, and the line of the
    // first one without.
    let mut has_via = false;
    let mut owner_line: Option<u32> = None;
    let mut bare: Option<u32> = None;
    let mut seen_primary = false;
    let mut in_pin_section = false;
    let settle = |entries: &mut Vec<ReqEntry>, owner: Option<usize>, direct: bool| {
        if let Some(ReqEntry::Dep(d)) = owner.and_then(|i| entries.get_mut(i)) {
            d.pin = !direct;
        }
    };
    for (i, raw) in lines.iter().enumerate() {
        let lineno = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if logical.is_empty() {
            start_line = lineno;
            if compiled.annotated && via_owner.is_some() {
                if let Some(v) = via_text(raw) {
                    has_via = true;
                    via_direct |= via_is_direct(v);
                    continue;
                }
                // Continuation lines of a multi-line `# via` block.
                let t = raw.trim_start();
                if t.starts_with('#') && raw.starts_with(char::is_whitespace) {
                    via_direct |= via_is_direct(t);
                    continue;
                }
            }
            match section_kind(raw) {
                Some(false) => {
                    seen_primary = true;
                    in_pin_section = false;
                }
                Some(true) if seen_primary => in_pin_section = true,
                _ => {}
            }
        }
        let (body, cont) = match raw.trim_end().strip_suffix('\\') {
            Some(b) => (b, true),
            None => (*raw, false),
        };
        logical.push_str(body);
        if cont && i + 1 < lines.len() {
            logical.push(' ');
            continue;
        }
        let line = std::mem::take(&mut logical);
        if let Some(mut e) = parse_requirement_line(f, &line, start_line, scope, out) {
            if let ReqEntry::Dep(d) = &mut e {
                if compiled.annotated {
                    // Settled when its `# via` block ends; unannotated
                    // entries of a compiled file are pins.
                    settle(&mut entries, via_owner, via_direct);
                    if !has_via {
                        bare = bare.or(owner_line);
                    }
                    d.pin = true;
                    via_owner = Some(entries.len());
                    owner_line = Some(start_line);
                    // Older pip-compile writes `pkg==1.0  # via x` inline.
                    let inline = line.find(" # via ").or_else(|| line.find("\t# via "));
                    has_via = inline.is_some();
                    via_direct = inline.is_some_and(|k| via_is_direct(&line[k + 7..]));
                } else if in_pin_section {
                    d.pin = true;
                    bare = bare.or(Some(start_line));
                }
            }
            entries.push(e);
        }
    }
    settle(&mut entries, via_owner, via_direct);
    if !has_via {
        bare = bare.or(owner_line);
    }
    if let (Some(line), false) = (bare, compiled.header) {
        out.info(
            f.at(Some(line)),
            DiagCode::UnevaluatedExpression,
            "pins read from comments, but there is no compile header and not every requirement \
             has a `# via`: the file may not list every package",
        );
    }
    entries
}

fn strip_req_comment(s: &str) -> &str {
    if s.trim_start().starts_with('#') {
        return "";
    }
    let b = s.as_bytes();
    for i in 1..b.len() {
        if b[i] == b'#' && b[i - 1].is_ascii_whitespace() {
            return &s[..i];
        }
    }
    s
}

/// `--opt value`, `--opt=value` or `-ovalue`, for one of `names`.
fn option_value<'s>(s: &'s str, names: &[&str]) -> Option<&'s str> {
    for n in names {
        if let Some(rest) = s.strip_prefix(n) {
            let rest = if n.starts_with("--") {
                match rest.strip_prefix('=') {
                    Some(r) => r,
                    None if rest.starts_with(char::is_whitespace) => rest,
                    None => continue,
                }
            } else {
                rest
            };
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn is_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("git+") || s.starts_with("hg+") || s.starts_with("svn+")
}

fn egg_name(url: &str) -> Option<&str> {
    let frag = url.split_once('#')?.1;
    frag.split('&')
        .find_map(|kv| kv.strip_prefix("egg="))
        .filter(|n| !n.is_empty())
}

fn looks_like_path(s: &str) -> bool {
    s.starts_with('.') || s.starts_with('/') || s.starts_with("file:") || s.contains('/')
}

fn parse_requirement_line(
    f: &SourceFile,
    line: &str,
    lineno: u32,
    scope: Scope,
    out: &mut Out<'_>,
) -> Option<ReqEntry> {
    let s = strip_req_comment(line).trim();
    if s.is_empty() {
        return None;
    }
    let prov = f.at(Some(lineno));
    if s.starts_with('-') {
        if let Some(t) = option_value(s, &["--requirement", "-r"]) {
            return Some(ReqEntry::Include {
                target: t.to_string(),
                constraint: false,
                line: lineno,
            });
        }
        if let Some(t) = option_value(s, &["--constraint", "-c"]) {
            return Some(ReqEntry::Include {
                target: t.to_string(),
                constraint: true,
                line: lineno,
            });
        }
        if let Some(t) = option_value(s, &["--editable", "-e"]) {
            return path_or_url_entry(t, lineno, scope, &prov, out);
        }
        // Index, find-links, binary and hash-mode options carry no deps. pip
        // reads every option of a line, so another one can follow.
        let more = s.split_whitespace().skip(1).any(|w| {
            let long = ["--requirement", "--editable"]
                .iter()
                .any(|o| w.starts_with(o));
            long || (!w.starts_with("--") && (w.starts_with("-r") || w.starts_with("-e")))
        });
        if more {
            out.info(prov, DiagCode::UnevaluatedExpression, not_in_full::SECTION);
        }
        return None;
    }
    // Per-requirement options (`--hash=...`) follow the requirement.
    let s = match s.find(" --").or_else(|| s.find("\t--")) {
        Some(i) => s[..i].trim(),
        None => s,
    };
    if let Some(r) = parse_pep508(s) {
        return Some(ReqEntry::Dep(Box::new(RawDep::from_pep508(
            r, scope, lineno,
        ))));
    }
    if is_url(s) || looks_like_path(s) {
        return path_or_url_entry(s, lineno, scope, &prov, out);
    }
    out.warn(
        prov,
        DiagCode::ParseError,
        format!("not a PEP 508 requirement: {s:?}"),
    );
    None
}

fn path_or_url_entry(
    t: &str,
    lineno: u32,
    scope: Scope,
    prov: &Provenance,
    out: &mut Out<'_>,
) -> Option<ReqEntry> {
    let t = t.split(';').next().unwrap_or(t).trim();
    if is_url(t) && !t.starts_with("file:") {
        if let Some(name) = egg_name(t) {
            let mut d = RawDep::new(name, scope, lineno);
            d.url = Some(t.to_string());
            return Some(ReqEntry::Dep(Box::new(d)));
        }
        out.info(
            prov.clone(),
            DiagCode::UnevaluatedExpression,
            format!("URL requirement with no #egg= name: {t:?}"),
        );
        return None;
    }
    let p = t.strip_prefix("file:").unwrap_or(t);
    let p = p.strip_prefix("//").unwrap_or(p);
    let mut d = RawDep::new("", scope, lineno);
    d.path = Some(p.to_string());
    Some(ReqEntry::Dep(Box::new(d)))
}

/// Requirement strings from a TOML array.
fn pep508_array(
    out: &mut Out<'_>,
    f: &SourceFile,
    v: Option<&toml_lite::Value>,
    scope: Scope,
    deps: &mut Vec<RawDep>,
) {
    let Some(v) = v else { return };
    let Some(items) = v.as_arr() else {
        out.warn(
            f.at(Some(v.line())),
            DiagCode::ParseError,
            "expected an array of requirement strings",
        );
        return;
    };
    for it in items {
        // uv has the requirement beside options, hatch beside conditions.
        let s = ["requirement", "value"]
            .iter()
            .find_map(|k| it.get(k)?.as_str())
            .or(it.as_str());
        match s {
            Some(s) => requirement(out, f, s, it.line(), scope, deps),
            None => out.info(
                f.at(Some(it.line())),
                DiagCode::UnevaluatedExpression,
                NON_STRING,
            ),
        }
    }
}

/// The note on an entry of a list of requirements that is not read.
const NON_STRING: &str = "non-string requirement entry";

/// One requirement: PEP 508, or `-e` with a path or a URL (PDM).
fn requirement(
    out: &mut Out<'_>,
    f: &SourceFile,
    s: &str,
    line: u32,
    scope: Scope,
    deps: &mut Vec<RawDep>,
) {
    if let Some(t) = s.trim().strip_prefix("-e ") {
        let t = t.trim();
        // The path is from the folder of this file.
        let here = t
            .strip_prefix("file:///${PROJECT_ROOT}")
            .map(|p| format!(".{}", p.split('#').next().unwrap_or(p)));
        let path = here.as_deref().unwrap_or(t);
        let prov = f.at(Some(line));
        if let Some(ReqEntry::Dep(mut d)) = path_or_url_entry(path, line, scope, &prov, out) {
            if d.name.is_empty() {
                d.name = egg_name(t).unwrap_or("").to_string();
            }
            deps.push(*d);
        }
        return;
    }
    match parse_pep508(s) {
        Some(r) => deps.push(RawDep::from_pep508(r, scope, line)),
        None => out.warn(
            f.at(Some(line)),
            DiagCode::ParseError,
            format!("not a PEP 508 requirement: {s:?}"),
        ),
    }
}

/// The entries of the table `keys` below `v`; none when it is not there.
fn table_of<'v>(v: &'v toml_lite::Value, keys: &[&str]) -> &'v [(String, toml_lite::Value)] {
    v.path(keys).and_then(|t| t.as_table()).unwrap_or(&[])
}

/// The dependencies in the tables of the tools other than Poetry and Flit:
/// PDM, uv, Rye, Hatch and pixi. tox has a language of its own for them, so
/// its table is only noted. What narrows a version (uv's constraints and
/// overrides, PDM's overrides) declares nothing.
fn tool_tables(out: &mut Out<'_>, f: &SourceFile, tool: &toml_lite::Value, deps: &mut Vec<RawDep>) {
    for (group, list) in table_of(tool, &["pdm", "dev-dependencies"]) {
        pep508_array(out, f, Some(list), group_scope(group), deps);
    }
    for (_, list) in table_of(tool, &["uv", "extra-build-dependencies"]) {
        pep508_array(out, f, Some(list), Scope::Build, deps);
    }
    for (keys, scope) in [
        (&["pdm", "plugins"][..], Scope::Build),
        (&["uv", "dev-dependencies"], Scope::Dev),
        (&["rye", "dev-dependencies"], Scope::Dev),
        (&["hatch", "env", "requires"], Scope::Build),
        (&["hatch", "build", "dependencies"], Scope::Build),
    ] {
        pep508_array(out, f, tool.path(keys), scope, deps);
    }

    // The environments of Hatch, with what each adds under a condition
    // (`overrides.<source>.<condition>.<option>`), and what its builds need.
    let is_list = |k: &str| matches!(k, "dependencies" | "extra-dependencies");
    for (name, env) in table_of(tool, &["hatch", "envs"]) {
        let scope = group_scope(name);
        for (k, v) in env.as_table().unwrap_or(&[]) {
            if is_list(k) {
                pep508_array(out, f, Some(v), scope, deps);
            }
        }
        for (_, source) in table_of(env, &["overrides"]) {
            for (_, options) in source.as_table().unwrap_or(&[]) {
                for (k, v) in options.as_table().unwrap_or(&[]) {
                    if is_list(k.strip_prefix("set-").unwrap_or(k)) {
                        pep508_array(out, f, Some(v), scope, deps);
                    }
                }
            }
        }
    }
    let hooks = |t| table_of(t, &["hooks"]).iter();
    let targets = table_of(tool, &["hatch", "build", "targets"]);
    let build = tool.path(&["hatch", "build"]);
    let builds = build
        .into_iter()
        .flat_map(hooks)
        .chain(targets)
        .chain(targets.iter().flat_map(|(_, t)| hooks(t)));
    for (_, b) in builds {
        pep508_array(out, f, b.get("dependencies"), Scope::Build, deps);
    }

    // pixi: for every platform or one, for the project or a feature of it.
    if let Some(pixi) = tool.get("pixi") {
        let mut lists = |t: &toml_lite::Value, scope| {
            let platforms = table_of(t, &["target"]).iter().map(|(_, t)| t);
            for t in std::iter::once(t).chain(platforms) {
                let mut any = Pythons::default();
                poetry_table(out, f, t.get("pypi-dependencies"), scope, &mut any, deps);
            }
        };
        lists(pixi, Scope::Compile);
        for (name, feature) in table_of(pixi, &["feature"]) {
            lists(feature, group_scope(name));
        }
    }

    if let Some(line) = tool.get("tox").and_then(tox_installs) {
        out.info(
            f.at(Some(line)),
            DiagCode::UnevaluatedExpression,
            not_in_full::SECTION,
        );
    }
}

/// The line of the first `deps` or `requires` in a tox table that is not
/// empty. (`legacy_tox_ini` is a whole `tox.ini`.)
fn tox_installs(tox: &toml_lite::Value) -> Option<u32> {
    tox.as_table()?.iter().find_map(|(k, v)| {
        step(1);
        let empty = v.as_arr().is_some_and(|a| a.is_empty()) || v.as_str() == Some("");
        match k.as_str() {
            "deps" | "requires" => (!empty).then(|| v.line()),
            "legacy_tox_ini" => v
                .as_str()
                .is_some_and(|t| parse_ini(t).iter().any(tox_section))
                .then(|| v.line()),
            _ => tox_installs(v),
        }
    })
}

/// Whether a section of a `tox.ini`, or of a `setup.cfg` for tox, installs
/// something.
fn tox_section((name, entries): &IniSection) -> bool {
    let key = match name.as_str() {
        "tox" | "tox:tox" => "requires",
        n if n == "testenv" || n.starts_with("testenv:") => "deps",
        _ => return false,
    };
    entries
        .iter()
        .any(|(k, v, _)| k == key && !v.trim().is_empty())
}

/// The note on a project that only its setup.py names, with an expression.
pub(crate) const NO_PYTHON_NAME: &str =
    "setup.py has no literal name=; the project name is unknown";

/// The note on a setup.py whose `setup(...)` call was not found.
pub(crate) const NO_SETUP_CALL: &str =
    "setup.py has no setup(...) call that can be read statically";

/// The note on a pyproject.toml that leaves its dependencies to the build.
pub(crate) const DYNAMIC_DEPENDENCIES: &str =
    "[project] dynamic names dependencies that the build computes";

/// Whether `files`, named by the manifest `f`, are all requirements files
/// of the same module that this parser reads, so they have rows.
fn own_requirements<'v>(
    f: &SourceFile,
    files: impl IntoIterator<Item = &'v str>,
    read: &HashSet<&str>,
) -> bool {
    let dir = dirname(&f.path);
    let mut any = false;
    files.into_iter().all(|p| {
        any = true;
        join_norm(dir, p.trim())
            .is_some_and(|p| read.contains(p.as_str()) && py_module_dir(&p) == dir)
    }) && any
}

impl Fixed {
    fn of(pyproject: &str, max_nesting: usize) -> Fixed {
        let (root, errs) = toml_lite::parse(pyproject, max_nesting);
        if !errs.is_empty() || root.get("project").is_none() {
            return Fixed::default();
        }
        let listed = match root.path(&["project", "dynamic"]) {
            None => Some(Vec::new()),
            // An entry that is no string could be anything.
            Some(v) => v
                .as_arr()
                .and_then(|a| a.iter().map(|x| x.as_str()).collect::<Option<Vec<_>>>()),
        };
        let not = |k: &str| listed.as_ref().is_some_and(|l| !l.contains(&k));
        Fixed {
            dependencies: not("dependencies"),
            extras: not("optional-dependencies"),
        }
    }
}

/// The line of a `[project] dynamic` that names dependencies no file read
/// here lists. A setup.py or setup.cfg beside it (`setup`) says itself what
/// it declares.
fn dynamic_dependencies(
    f: &SourceFile,
    root: &toml_lite::Value,
    setup: bool,
    read: &HashSet<&str>,
) -> Option<u32> {
    let dynamic = root.path(&["project", "dynamic"])?;
    let named = |k: &str| {
        dynamic
            .as_arr()
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(k)))
    };
    let listed = |v: Option<&toml_lite::Value>| {
        let Some(file) = v.and_then(|v| v.get("file")) else {
            return false;
        };
        match file.as_arr() {
            Some(a) => {
                a.iter().all(|x| x.as_str().is_some())
                    && own_requirements(f, a.iter().filter_map(|x| x.as_str()), read)
            }
            None => file
                .as_str()
                .is_some_and(|p| own_requirements(f, [p], read)),
        }
    };
    let table = root.path(&["tool", "setuptools", "dynamic"]);
    // Poetry 2 takes what is dynamic from its own tables, which are read.
    let poetry = |k: &str| root.path(&["tool", "poetry", k]).is_some();
    let setup = setup || poetry("dependencies");
    let open = |v: Option<&toml_lite::Value>| if v.is_none() { !setup } else { !listed(v) };
    let deps = named("dependencies") && open(table.and_then(|t| t.get("dependencies")));
    let extras = named("optional-dependencies")
        && match table
            .and_then(|t| t.get("optional-dependencies"))
            .and_then(|v| v.as_table())
        {
            None => !setup,
            Some(t) => t.iter().any(|(_, v)| !listed(Some(v))),
        };
    (deps || extras).then(|| dynamic.line())
}

/// `[project]`/`[dependency-groups]`/`[build-system]` facts, and
/// `[tool.poetry]` facts, separately.
fn parse_pyproject(
    f: &SourceFile,
    text: &str,
    setup: bool,
    read: &HashSet<&str>,
    room: &mut usize,
    out: &mut Out<'_>,
) -> (PyFacts, PyFacts) {
    let (root, errs) = toml_lite::parse(text, out.limits.max_nesting);
    report_toml_errors(out, f, &errs);
    if let Some(line) = dynamic_dependencies(f, &root, setup, read) {
        out.info(
            f.at(Some(line)),
            DiagCode::UnevaluatedExpression,
            DYNAMIC_DEPENDENCIES,
        );
    }
    let mut pep = PyFacts::default();
    if let Some(project) = root.get("project") {
        if let Some(n) = project.get("name") {
            match n.as_str() {
                Some(s) => pep.name = Some((s.to_string(), Some(n.line()))),
                None => out.info(
                    f.at(Some(n.line())),
                    DiagCode::ParseError,
                    "[project] name is not a string",
                ),
            }
        }
        let python = project.get("requires-python").and_then(|v| v.as_str());
        pep.python = python.map(str::to_string);
        pep.version = project
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        pep508_array(
            out,
            f,
            project.get("dependencies"),
            Scope::Compile,
            &mut pep.deps,
        );
        if let Some(extras) = project
            .get("optional-dependencies")
            .and_then(|v| v.as_table())
        {
            for (extra, arr) in extras {
                let from = pep.deps.len();
                pep508_array(out, f, Some(arr), Scope::Optional, &mut pep.deps);
                for d in &mut pep.deps[from..] {
                    d.extra = Some(norm_py(extra));
                }
            }
        }
        for d in &mut pep.deps {
            d.group = Some(MAIN.into());
        }
    }
    if let Some(groups) = root.get("dependency-groups").and_then(|v| v.as_table()) {
        // Of two with one name the first counts.
        let mut by_name: HashMap<String, &toml_lite::Value> = HashMap::new();
        for (g, v) in groups {
            by_name.entry(norm_py(g)).or_insert(v);
        }
        for (g, _) in groups {
            let mut seen = Vec::new();
            dependency_group(
                out,
                f,
                &by_name,
                g,
                group_scope(g),
                &mut seen,
                &mut pep.deps,
            );
        }
    }
    pep508_array(
        out,
        f,
        root.path(&["build-system", "requires"]),
        Scope::Build,
        &mut pep.deps,
    );
    if let Some(tool) = root.get("tool") {
        tool_tables(out, f, tool, &mut pep.deps);
    }

    // Flit before `[project]` tables.
    if let Some(flit) = root.path(&["tool", "flit", "metadata"]) {
        if pep.name.is_none() {
            pep.name = flit
                .get("dist-name")
                .or_else(|| flit.get("module"))
                .and_then(|n| Some((n.as_str()?.to_string(), Some(n.line()))));
        }
        for (key, scope) in [("requires", Scope::Compile), ("dev-requires", Scope::Dev)] {
            pep508_array(out, f, flit.get(key), scope, &mut pep.deps);
        }
        for (_, arr) in flit
            .get("requires-extra")
            .and_then(|v| v.as_table())
            .into_iter()
            .flatten()
        {
            pep508_array(out, f, Some(arr), Scope::Optional, &mut pep.deps);
        }
    }

    let mut poetry = PyFacts::default();
    if let Some(tp) = root.path(&["tool", "poetry"]) {
        if let Some(n) = tp.get("name") {
            if let Some(s) = n.as_str() {
                poetry.name = Some((s.to_string(), Some(n.line())));
            }
        }
        poetry.version = tp
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let python = tp.path(&["dependencies", "python"]);
        let python = python.and_then(|v| v.as_str()).map(str::to_string);
        poetry.python = python.or_else(|| pep.python.clone());
        let mut pythons = Pythons::new(poetry.python.as_deref());
        let in_extras = table_of(tp, &["extras"]).iter();
        let in_extras: HashSet<String> = in_extras
            .flat_map(|(_, needs)| poetry_extra_names(needs))
            .collect();
        for (group, table) in poetry_groups(tp) {
            let scope = match group.as_str() {
                MAIN => Scope::Compile,
                name => group_scope(name),
            };
            let from = poetry.deps.len();
            poetry_table(out, f, Some(table), scope, &mut pythons, &mut poetry.deps);
            let last = tp.get("dev-dependencies");
            let after = last.is_some_and(|t| std::ptr::eq(t, table));
            for d in &mut poetry.deps[from..] {
                d.after = after;
                d.group = Some(group.clone());
                d.lone = d.scope == Scope::Optional && !in_extras.contains(&norm_py(&d.name));
            }
        }
        let dynamic = root.path(&["project", "dynamic"]);
        let dynamic = dynamic.and_then(|v| v.as_arr()).unwrap_or(&[]).iter();
        let mixed = dynamic
            .filter_map(|v| v.as_str())
            .any(|k| matches!(k, "dependencies" | "optional-dependencies"));
        not_in_project(&pep.deps, mixed, &mut poetry.deps);
        let plugins = tp.get("requires-plugins");
        let mut any = Pythons::default();
        poetry_table(out, f, plugins, Scope::Build, &mut any, &mut poetry.deps);
        pep.leave_out();
        take_poetry_places(out, f, tp, room, &mut pep.deps);
        if poetry.name.is_none() {
            // Only `[project]` counts, and it has these places by now.
            let of_main = |d: &&mut RawDep| d.group.as_deref() == Some(MAIN);
            let mut of_main = poetry.deps.iter_mut().filter(of_main);
            while let Some(d) = of_main.find(|d| d.by == AskedBy::Older) {
                d.by = AskedBy::Nobody;
            }
        }
    } else {
        pep.leave_out();
    }
    (pep, poetry)
}

/// The tables of Poetry that name packages of a project, by the normalized
/// name of their group.
fn poetry_groups(poetry: &toml_lite::Value) -> impl Iterator<Item = (String, &toml_lite::Value)> {
    let own = |key: &str, group: &str| Some((group.to_string(), poetry.get(key)?));
    let groups = table_of(poetry, &["group"]).iter();
    let groups = groups.filter_map(|(g, v)| Some((norm_py(g), v.get("dependencies")?)));
    own("dependencies", MAIN)
        .into_iter()
        .chain(own("dev-dependencies", "dev"))
        .chain(groups)
}

/// Mark the requirements in the tables of Poetry that its version 2 does not
/// install: where the same group has a list in `[project]` or
/// `[dependency-groups]` (`listed`), that list names the packages, and the
/// table only says more of them, so that it asks for none itself. With `mixed`,
/// `[project]` leaves its requirements or its extras to the table.
fn not_in_project(listed: &[RawDep], mixed: bool, deps: &mut [RawDep]) {
    // With each name, whether every requirement for it has a marker.
    let mut names: HashMap<&str, HashMap<String, bool>> = HashMap::new();
    let (mut needed, mut optional) = (false, false);
    for d in listed {
        let Some(group) = d.group.as_deref() else {
            continue;
        };
        let limited = names.entry(group).or_default().entry(norm_py(&d.name));
        *limited.or_insert(true) &= d.marker.is_some();
        if group == MAIN {
            needed |= d.scope != Scope::Optional;
            optional |= d.scope == Scope::Optional;
        }
    }
    for d in deps {
        let group = d.group.as_deref().unwrap_or_default();
        let Some(listed) = names.get(group) else {
            continue;
        };
        let rest = match d.scope {
            Scope::Optional => needed && !optional,
            _ => optional && !needed,
        };
        let left = group == MAIN && mixed && rest;
        if !left {
            d.by = AskedBy::Older;
        }
        // One with a condition may have none in common with those listed.
        let counts = match listed.get(&norm_py(&d.name)) {
            Some(limited) => !(*limited && d.marker.is_some()),
            None => left,
        };
        if !counts && d.left_out.is_none() {
            d.left_out = Some(NOT_IN_PROJECT.into());
            if let Some(places) = &mut d.sourced {
                places.push_str("; ");
                places.push_str(NOT_IN_PROJECT);
            }
        }
    }
}

/// Give the requirements of `[project]` and `[dependency-groups]` the places
/// that the table of the same group in `poetry` has for them, as
/// [`apply_uv_sources`] does.
fn take_poetry_places(
    out: &mut Out<'_>,
    f: &SourceFile,
    poetry: &toml_lite::Value,
    room: &mut usize,
    deps: &mut Vec<RawDep>,
) {
    type Places<'v> = (UvSource, &'v [toml_lite::Value]);
    let mut places: HashMap<String, HashMap<String, Places<'_>>> = HashMap::new();
    for (group, table) in poetry_groups(poetry) {
        let of = places.entry(group).or_default();
        for (name, val) in table.as_table().unwrap_or(&[]) {
            let (s, all) = of.entry(norm_py(name)).or_default();
            *all = poetry_items(val);
            all.iter().for_each(|v| s.take(UvPlace::of(v)));
        }
    }
    let mut unsaid: Option<u32> = None;
    // How many requirements may come of these together.
    let mut most = deps.len() * MAX_SOURCES + MIN_ENRICHED;
    for d in std::mem::take(deps) {
        let of = d.group.as_ref().and_then(|g| places.get(g));
        let s = of.and_then(|of| of.get(&norm_py(&d.name)));
        let settled = d.url.is_some() || d.left_out.is_some();
        let Some((s, items)) = s else {
            deps.push(d);
            continue;
        };
        let fits = items.len() < most;
        // With too many it is not said which entry of the table counts.
        let by = if fits { d.by } else { AskedBy::Older };
        let d = RawDep { by, ..d };
        if s.places.is_empty() || settled {
            // What is asked for is narrowed all the same.
            let narrowed = fits && d.left_out.is_none();
            most -= if narrowed { items.len() } else { 0 };
            let each = narrowed.then(|| enriched(&d, items));
            deps.push(RawDep { each, ..d });
            continue;
        }
        let line = d.line;
        let d = RawDep { held: true, ..d };
        let from = deps.len();
        if !d.take_places(s, &str::to_string, room, deps) || s.more {
            unsaid.get_or_insert(line);
        }
        if fits {
            most -= items.len();
            stand_for(&mut deps[from..], enriched(&d, items));
        }
    }
    if let Some(line) = unsaid {
        out.info(
            f.at(Some(line)),
            DiagCode::PackagePlace,
            not_in_full::SOURCES,
        );
    }
}

/// What Poetry makes of the requirement `d` of a project with the `items` that a
/// table of its own has for the package: `d` with each of them, where the markers
/// of both are met. The last one is `d` itself, which stands where it has a marker
/// that none of them has anything in common with.
fn enriched(d: &RawDep, items: &[toml_lite::Value]) -> Vec<RawDep> {
    step(items.len());
    let with = |v: &toml_lite::Value| {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str());
        let on = text("platform").map(|p| format!("sys_platform == '{p}'"));
        let markers = text("markers").map(str::to_string).or(on);
        // What this narrows has the marker of its extra too.
        let narrows = markers.is_some() && markers != d.marker || text("python").is_some();
        let extra = d.extra.as_ref().filter(|_| narrows);
        let extra = extra.map(|e| format!("extra == '{e}'"));
        let all = [d.marker.clone(), markers, extra];
        let all: Vec<String> = all.into_iter().flatten().collect();
        let both = match all.as_slice() {
            [] | [_] => all.into_iter().next(),
            all => Some(format!("({})", all.join(") and ("))),
        };
        let bound = v.as_str().or_else(|| text("version"));
        let bounds = d.spec.as_deref().into_iter();
        let bounds: Vec<&str> = bounds.chain(bound.filter(|b| *b != "*")).collect();
        RawDep {
            spec: (!bounds.is_empty()).then(|| bounds.join(",")),
            limits: Some((both, text("python").map(str::to_string))),
            ..d.clone()
        }
        .or_at(UvPlace::of(v).filter(|_| d.url.is_none()).as_ref())
    };
    let own = d.marker.is_some().then(|| d.clone());
    items.iter().map(with).chain(own).collect()
}

/// The entries of one package in a table of Poetry: a list, or one.
fn poetry_items(val: &toml_lite::Value) -> &[toml_lite::Value] {
    val.as_arr().unwrap_or(std::slice::from_ref(val))
}

/// PEP 735: strings and `{include-group = "..."}`, cycle-safe. `groups` has
/// each by its normalized name.
fn dependency_group(
    out: &mut Out<'_>,
    f: &SourceFile,
    groups: &HashMap<String, &toml_lite::Value>,
    name: &str,
    scope: Scope,
    seen: &mut Vec<String>,
    deps: &mut Vec<RawDep>,
) {
    let norm = Coordinate::new(Ecosystem::Pypi, name).name;
    if seen.contains(&norm) {
        return;
    }
    if seen.len() > out.limits.max_indirection {
        out.warn(
            f.at(None),
            DiagCode::DepthCap,
            "include-group chain too deep",
        );
        return;
    }
    seen.push(norm.clone());
    step(1);
    let Some(v) = groups.get(&norm) else {
        out.warn(
            f.at(None),
            DiagCode::ParseError,
            format!("include-group {name:?} is not defined"),
        );
        return;
    };
    let unread = |out: &mut Out<'_>, line: u32| {
        out.info(
            f.at(Some(line)),
            DiagCode::UnevaluatedExpression,
            NON_STRING,
        );
    };
    let Some(items) = v.as_arr() else {
        unread(out, v.line());
        return;
    };
    for it in items {
        if let Some(s) = it.as_str() {
            match parse_pep508(s) {
                Some(r) => deps.push(RawDep {
                    group: Some(norm.clone()),
                    ..RawDep::from_pep508(r, scope, it.line())
                }),
                None => out.warn(
                    f.at(Some(it.line())),
                    DiagCode::ParseError,
                    format!("not a PEP 508 requirement: {s:?}"),
                ),
            }
        } else if let Some(inc) = it.get("include-group").and_then(|x| x.as_str()) {
            dependency_group(out, f, groups, inc, scope, seen, deps);
        } else {
            unread(out, it.line());
        }
    }
}

/// A Poetry dependency table: `name = "^1.2"`, `name = { version, optional,
/// path, git, url }`, or an array of those (multiple-constraint form). It gives
/// a row for each version, or, when one of the entries is a place, a row for
/// each place that says all of them. An entry for versions of Python that
/// `pythons` does not have is told by a row of its own.
fn poetry_table(
    out: &mut Out<'_>,
    f: &SourceFile,
    v: Option<&toml_lite::Value>,
    scope: Scope,
    pythons: &mut Pythons,
    deps: &mut Vec<RawDep>,
) {
    let Some(entries) = v.and_then(|v| v.as_table()) else {
        return;
    };
    for (name, val) in entries {
        if name.eq_ignore_ascii_case("python") {
            continue;
        }
        let mut one = |v: Option<&toml_lite::Value>, out: &mut Out<'_>| {
            let mut d = RawDep::new(name, scope, val.line());
            d.poetry = true;
            match v {
                Some(toml_lite::Value::Str(s, _)) => d.spec = Some(s.clone()),
                Some(t @ toml_lite::Value::Table(..)) => {
                    let text = |k: &str| t.get(k).and_then(|x| x.as_str());
                    d.spec = text("version").map(str::to_string);
                    if t.get("optional").is_some_and(|x| x.is_true()) {
                        d.scope = Scope::Optional.max(scope);
                    }
                    let (markers, python) = (text("markers"), text("python"));
                    let limits = [markers, python, text("platform")];
                    d.marker = limits.into_iter().flatten().next().map(str::to_string);
                    let on = text("platform").map(|p| format!("sys_platform == '{p}'"));
                    d.limits = Some((
                        markers.map(str::to_string).or(on),
                        python.map(str::to_string),
                    ));
                    if pythons.leave_out(markers, python) {
                        let python = python.map(|p| format!("python {p}"));
                        let all = markers.map(str::to_string).into_iter().chain(python);
                        d.left_out = Some(all.collect::<Vec<_>>().join(" and "));
                    }
                    let extras = t.get("extras").and_then(|x| x.as_arr()).unwrap_or(&[]);
                    d.extras = extras
                        .iter()
                        .filter_map(|x| x.as_str())
                        .map(norm_py)
                        .collect();
                }
                _ => out.info(
                    f.at(Some(val.line())),
                    DiagCode::ParseError,
                    format!("unrecognized Poetry dependency value for {name}"),
                ),
            }
            d
        };
        let items = poetry_items(val);
        if items.is_empty() {
            deps.push(one(None, out));
            continue;
        }
        // Which entry counts is decided by platform and version of Python.
        let mut s = UvSource::default();
        let mut rows: Vec<RawDep> = Vec::with_capacity(items.len());
        let mut bounds: Vec<String> = Vec::new();
        let mut each: Vec<RawDep> = Vec::new();
        for v in items {
            let d = one(Some(v), out);
            if d.left_out.is_some() {
                deps.push(d);
                continue;
            }
            let place = UvPlace::of(v);
            if place.is_none() {
                bounds.push(d.spec.clone().unwrap_or_else(|| "*".into()));
            }
            each.push(d.clone().at(place.as_ref()));
            s.take(place);
            rows.push(d);
        }
        if s.places.is_empty() {
            deps.extend(rows);
            continue;
        }
        let spec = (!bounds.is_empty()).then(|| bounds.join(" || "));
        let Some(first) = rows.into_iter().min_by_key(|d| d.scope) else {
            continue;
        };
        let all = RawDep { spec, ..first };
        // There are at most as many copies as entries, and few of them.
        let mut room = usize::MAX;
        let from = deps.len();
        all.take_places(&s, &str::to_string, &mut room, deps);
        stand_for(&mut deps[from..], each);
        if s.more {
            out.info(
                f.at(Some(val.line())),
                DiagCode::PackagePlace,
                not_in_full::SOURCES,
            );
        }
    }
}

/// A section name and its `(key, value, line)` entries.
type IniSection = (String, Vec<(String, String, u32)>);

/// A minimal configparser: sections, `key = value` / `key: value`, indented
/// continuation lines, `#`/`;` comment lines.
fn parse_ini(text: &str) -> Vec<IniSection> {
    let mut sections: Vec<IniSection> = vec![(String::new(), Vec::new())];
    // Blank and comment lines since the last value line: a continuation
    // after them keeps one empty segment each, so a list item's offset in
    // the value stays its line offset from the key.
    let mut skipped = 0usize;
    for (i, raw) in text.lines().enumerate() {
        let lineno = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            skipped += 1;
            continue;
        }
        let gap = std::mem::take(&mut skipped);
        let indented = raw.starts_with([' ', '\t']);
        if indented {
            if let Some((_, entries)) = sections.last_mut() {
                if let Some((_, v, _)) = entries.last_mut() {
                    for _ in 0..gap {
                        v.push('\n');
                    }
                    v.push('\n');
                    v.push_str(t);
                    continue;
                }
            }
        }
        if let Some(name) = t.strip_prefix('[').and_then(|x| x.split_once(']')) {
            sections.push((name.0.trim().to_ascii_lowercase(), Vec::new()));
            continue;
        }
        let split = t.find(['=', ':']);
        if let Some(i) = split {
            let (k, v) = (t[..i].trim(), t[i + 1..].trim());
            if let Some((_, entries)) = sections.last_mut() {
                entries.push((
                    k.to_ascii_lowercase().replace('-', "_"),
                    v.to_string(),
                    lineno,
                ));
            }
        }
    }
    sections
}

/// setuptools' list syntax for requirements: one per line, or on one line
/// with `;` between them. A `,` there is part of a version range; only a
/// piece that is no requirement as it stands is split at it.
fn ini_list(v: &str) -> Vec<(usize, &str)> {
    if v.contains('\n') {
        return v
            .split('\n')
            .enumerate()
            .map(|(i, s)| (i, s.trim()))
            .filter(|(_, s)| !s.is_empty() && !s.starts_with('#'))
            .collect();
    }
    let mut items = Vec::new();
    let mut rest = v;
    while !rest.is_empty() {
        // The piece up to the next `;`, and past it when a marker follows:
        // only a marker has quotes.
        let mut end = rest.find(';').unwrap_or(rest.len());
        if let Some(after) = rest.get(end + 1..) {
            let next = after.find(';').unwrap_or(after.len());
            if after[..next].contains(['\'', '"']) {
                end += 1 + next;
            }
        }
        let piece = rest[..end].trim();
        if parse_pep508(piece).is_some() {
            items.push((0, piece));
        } else {
            let parts = piece.split(',').map(str::trim).filter(|s| !s.is_empty());
            items.extend(parts.map(|s| (0, s)));
        }
        rest = rest.get(end + 1..).unwrap_or("");
    }
    items
}

fn parse_setup_cfg(f: &SourceFile, text: &str, read: &HashSet<&str>, out: &mut Out<'_>) -> PyFacts {
    let mut facts = PyFacts::default();
    let sections = parse_ini(text);
    let add = |out: &mut Out<'_>, v: &str, line: u32, scope: Scope, deps: &mut Vec<RawDep>| {
        if let Some(files) = v.trim_start().strip_prefix("file:") {
            let msg = if own_requirements(f, files.split(','), read) {
                "requirements loaded from a file: directive; the file is read on its own"
            } else {
                "requirements loaded from a file: directive are not followed"
            };
            out.info(f.at(Some(line)), DiagCode::UnevaluatedExpression, msg);
            return;
        }
        for (off, item) in ini_list(v) {
            let l = line.saturating_add(u32::try_from(off).unwrap_or(0));
            match parse_pep508(item) {
                Some(r) => deps.push(RawDep::from_pep508(r, scope, l)),
                None => out.warn(
                    f.at(Some(l)),
                    DiagCode::ParseError,
                    format!("not a PEP 508 requirement: {item:?}"),
                ),
            }
        }
    };
    if let Some((_, entries)) = sections.iter().find(|s| tox_section(s)) {
        out.info(
            f.at(entries.first().map(|(_, _, line)| *line)),
            DiagCode::UnevaluatedExpression,
            not_in_full::SECTION,
        );
    }
    for (sec, entries) in &sections {
        for (k, v, line) in entries {
            match (sec.as_str(), k.as_str()) {
                ("metadata", "name") => facts.name = Some((v.clone(), Some(*line))),
                ("metadata", "version") => {
                    if v.starts_with("attr:") || v.starts_with("file:") {
                        out.info(
                            f.at(Some(*line)),
                            DiagCode::UnevaluatedExpression,
                            "version is computed by setuptools",
                        );
                    } else {
                        facts.version = Some(v.clone());
                    }
                }
                ("options", "python_requires") => facts.python = Some(v.clone()),
                // `[metadata]` is that of pbr.
                ("options", "install_requires") | ("metadata", "requires_dist") => {
                    add(out, v, *line, Scope::Compile, &mut facts.deps)
                }
                ("options", "tests_require") | ("backwards_compat", "tests_require") => {
                    add(out, v, *line, Scope::Test, &mut facts.deps)
                }
                ("options", "setup_requires") | ("metadata", "setup_requires_dist") => {
                    add(out, v, *line, Scope::Build, &mut facts.deps)
                }
                // `[extras]` is that of pbr.
                ("options.extras_require" | "extras", _) => {
                    add(out, v, *line, Scope::Optional, &mut facts.deps)
                }
                _ => {}
            }
        }
    }
    facts.leave_out();
    facts
}

// --- setup.py: a Python tokenizer, read for literals only -----------------

/// What a `[project]` table settles, so that a setup.py beside it cannot:
/// setuptools refuses or ignores the argument unless `dynamic` names it.
#[derive(Debug, Clone, Copy, Default)]
struct Fixed {
    dependencies: bool,
    extras: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PyTok {
    Ident(String),
    /// A string literal; `literal` is false for f-strings.
    Str {
        val: String,
        literal: bool,
    },
    Punct(u8),
    Other,
}

fn py_tokens(src: &str, max_tokens: usize) -> Vec<(PyTok, u32)> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let mut line = 1u32;
    while i < b.len() && toks.len() < max_tokens {
        let c = b[i];
        match c {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' | b'\x0c' => i += 1,
            b'\\' => i += 1,
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let start_line = line;
                let (val, ni, nl) = py_string(b, i, false, line);
                i = ni;
                line = nl;
                toks.push((PyTok::Str { val, literal: true }, start_line));
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                let s = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80)
                {
                    i += 1;
                }
                let word = String::from_utf8_lossy(&b[s..i]).into_owned();
                let lw = word.to_ascii_lowercase();
                let is_prefix = matches!(
                    lw.as_str(),
                    "r" | "b" | "u" | "f" | "rb" | "br" | "fr" | "rf" | "t" | "tr" | "rt"
                );
                if is_prefix && i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                    let start_line = line;
                    let (val, ni, nl) = py_string(b, i, lw.contains('r'), line);
                    i = ni;
                    line = nl;
                    let literal = !lw.contains('f') && !lw.contains('t');
                    toks.push((PyTok::Str { val, literal }, start_line));
                } else {
                    toks.push((PyTok::Ident(word), line));
                }
            }
            c if c.is_ascii_digit() => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_')
                {
                    i += 1;
                }
                toks.push((PyTok::Other, line));
            }
            c => {
                toks.push((PyTok::Punct(c), line));
                i += 1;
            }
        }
    }
    toks
}

/// Read a string starting at the quote at `i`. Returns (value, next index,
/// line). Unterminated strings end at end of line (single) or input (triple).
fn py_string(b: &[u8], mut i: usize, raw: bool, mut line: u32) -> (String, usize, u32) {
    let q = b[i];
    let triple = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
    i += if triple { 3 } else { 1 };
    let mut val = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c == q {
            if !triple {
                i += 1;
                break;
            }
            if b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q) {
                i += 3;
                break;
            }
        }
        if c == b'\n' {
            line += 1;
            if !triple {
                i += 1;
                break;
            }
        }
        if c == b'\\' && i + 1 < b.len() {
            let n = b[i + 1];
            if n == b'\n' {
                line += 1;
            }
            if raw {
                val.push(c);
                val.push(n);
            } else {
                match n {
                    b'n' => val.push(b'\n'),
                    b't' => val.push(b'\t'),
                    b'\\' | b'\'' | b'"' => val.push(n),
                    b'\n' => {}
                    _ => {
                        val.push(c);
                        val.push(n);
                    }
                }
            }
            i += 2;
            continue;
        }
        val.push(c);
        i += 1;
    }
    (String::from_utf8_lossy(&val).into_owned(), i, line)
}

/// Concatenated adjacent literals starting at `i`: (value, next index), or
/// `None` if the first token is not a plain literal.
fn literal_run(toks: &[(PyTok, u32)], mut i: usize) -> Option<(String, usize)> {
    let mut s = String::new();
    let mut any = false;
    while let Some((PyTok::Str { val, literal }, _)) = toks.get(i) {
        if !literal {
            return None;
        }
        s.push_str(val);
        any = true;
        i += 1;
    }
    any.then_some((s, i))
}

fn is_punct(toks: &[(PyTok, u32)], i: usize, c: u8) -> bool {
    matches!(toks.get(i), Some((PyTok::Punct(p), _)) if *p == c)
}

/// The arguments of `setup(...)` that name packages.
const SETUP_REQUIREMENTS: [&str; 4] = [
    "install_requires",
    "extras_require",
    "tests_require",
    "setup_requires",
];

/// Most tokens of `if C else Y` that are looked at for the `else`.
const MAX_CONDITION: usize = 256;

/// Most `**name` arguments of the `setup(...)` calls of a file whose variable
/// is looked up. Any other may name a package.
const MAX_MAPPINGS: usize = 16;

/// Whether the expression that ends before `i` goes on: with an operator,
/// a call, or `X if C else Y`. (`if C:` is the next statement.)
fn continues(toks: &[(PyTok, u32)], i: usize) -> bool {
    match toks.get(i) {
        Some((PyTok::Punct(c), _)) => !matches!(c, b',' | b')' | b']' | b'}' | b'@' | b';'),
        Some((PyTok::Ident(w), _)) if w == "or" || w == "and" => true,
        // One that is longer than any real one goes on, for all we know.
        Some((PyTok::Ident(w), _)) if w == "if" => toks[i + 1..]
            .iter()
            .take(MAX_CONDITION)
            .inspect(|_| step(1))
            .find_map(|(t, _)| match t {
                PyTok::Ident(w) if w == "else" => Some(true),
                PyTok::Punct(b':') => Some(false),
                _ => None,
            })
            .unwrap_or(true),
        _ => false,
    }
}

/// Whether the `{...}` or `dict(...)` at `i` has only literal keys, none of
/// which names packages, and is the whole expression.
fn plain_mapping(toks: &[(PyTok, u32)], i: usize) -> bool {
    let call = matches!(toks.get(i), Some((PyTok::Ident(n), _)) if n == "dict");
    let open = if call { i + 1 } else { i };
    if !is_punct(toks, open, if call { b'(' } else { b'{' }) {
        return false;
    }
    let mut depth = 0usize;
    // The start of an entry, where its key is.
    let mut entry = true;
    for (j, (tok, _)) in toks.iter().enumerate().skip(open) {
        match tok {
            PyTok::Punct(b'(' | b'[' | b'{') if j == open || !(depth == 1 && entry) => depth += 1,
            PyTok::Punct(b')' | b']' | b'}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return !continues(toks, j + 1);
                }
            }
            PyTok::Punct(b',') if depth == 1 => entry = true,
            _ if depth == 1 && entry => {
                let key = match (tok, call) {
                    (PyTok::Str { val, literal: true }, false) if is_punct(toks, j + 1, b':') => {
                        val
                    }
                    (PyTok::Ident(k), true) if is_punct(toks, j + 1, b'=') => k,
                    _ => return false,
                };
                if SETUP_REQUIREMENTS.contains(&key.as_str()) {
                    return false;
                }
                entry = false;
            }
            _ => {}
        }
    }
    false
}

/// Whether the mapping whose `setup(**...)` argument starts at `i` names no
/// package for certain: a literal one, or a variable that the file only
/// gives literal mappings and literal keys. Any other use of the variable
/// could add a key.
fn mapping_names_no_package(toks: &[(PyTok, u32)], i: usize, looked_up: &mut usize) -> bool {
    if plain_mapping(toks, i) {
        return true;
    }
    let Some((PyTok::Ident(name), _)) = toks.get(i) else {
        return false;
    };
    if !is_punct(toks, i + 1, b',') && !is_punct(toks, i + 1, b')') {
        return false;
    }
    if *looked_up >= MAX_MAPPINGS {
        return false;
    }
    *looked_up += 1;
    let mut given = false;
    for (j, (tok, _)) in toks.iter().enumerate() {
        step(1);
        if j == i || !matches!(tok, PyTok::Ident(n) if n == name) {
            continue;
        }
        let assigned = is_punct(toks, j + 1, b'=') && !is_punct(toks, j + 2, b'=');
        let key = match toks.get(j + 2) {
            Some((PyTok::Str { val, literal: true }, _))
                if is_punct(toks, j + 1, b'[') && is_punct(toks, j + 3, b']') =>
            {
                Some(val)
            }
            _ => None,
        };
        let dotted = j > 0 && is_punct(toks, j - 1, b'.');
        match key {
            _ if dotted => return false,
            Some(k) if !SETUP_REQUIREMENTS.contains(&k.as_str()) => {}
            None if assigned && plain_mapping(toks, j + 2) => given = true,
            _ => return false,
        }
    }
    given
}

fn parse_setup_py(
    f: &SourceFile,
    text: &str,
    need_name: bool,
    fixed: Fixed,
    out: &mut Out<'_>,
) -> PyFacts {
    let mut facts = PyFacts::default();
    let max = out.limits.max_facts_per_file.saturating_mul(10);
    let toks = py_tokens(text, max);
    if toks.len() >= max {
        out.warn(
            f.at(None),
            DiagCode::CountCap,
            format!("more than {max} tokens in this file; the rest were not read"),
        );
    }
    let mut looked_up = 0usize;
    let mut depth = 0usize;
    let mut setup_depth: Option<usize> = None;
    let mut saw_setup = false;
    let mut i = 0usize;
    while i < toks.len() {
        let (tok, line) = &toks[i];
        match tok {
            PyTok::Punct(b'(' | b'[' | b'{') => {
                if setup_depth.is_none()
                    && is_punct(&toks, i, b'(')
                    && matches!(toks.get(i.wrapping_sub(1)), Some((PyTok::Ident(n), _)) if n == "setup")
                    && i > 0
                {
                    setup_depth = Some(depth);
                    saw_setup = true;
                }
                depth += 1;
            }
            PyTok::Punct(b')' | b']' | b'}') => {
                depth = depth.saturating_sub(1);
                if setup_depth == Some(depth) {
                    setup_depth = None;
                }
            }
            // `setup(**kw)`: the mapping can hold any argument. (`2**3` has an
            // operand before it.)
            PyTok::Punct(b'*')
                if setup_depth.is_some_and(|d| depth == d + 1)
                    && is_punct(&toks, i + 1, b'*')
                    && i > 0
                    && (is_punct(&toks, i - 1, b'(') || is_punct(&toks, i - 1, b','))
                    && !(fixed.dependencies && fixed.extras)
                    && !mapping_names_no_package(&toks, i + 2, &mut looked_up) =>
            {
                out.info(
                    f.at(Some(*line)),
                    DiagCode::UnevaluatedExpression,
                    "setup(**...) is not extracted (setup.py is never evaluated)",
                );
            }
            // setuptools takes these from pyproject.toml.
            PyTok::Ident(k)
                if setup_depth.is_some_and(|d| depth == d + 1)
                    && is_punct(&toks, i + 1, b'=')
                    && !is_punct(&toks, i + 2, b'=')
                    && ((k == "extras_require" && fixed.extras)
                        || (k == "install_requires"
                            && fixed.dependencies
                            && !is_punct(&toks, i + 2, b'[')
                            && !is_punct(&toks, i + 2, b'('))) => {}
            PyTok::Ident(k)
                if setup_depth.is_some_and(|d| depth == d + 1)
                    && is_punct(&toks, i + 1, b'=')
                    && !is_punct(&toks, i + 2, b'=') =>
            {
                let line = *line;
                match k.as_str() {
                    "name" => match literal_run(&toks, i + 2) {
                        Some((v, j)) if is_punct(&toks, j, b',') || is_punct(&toks, j, b')') => {
                            if facts.name.is_none() {
                                facts.name = Some((v, Some(line)));
                            }
                        }
                        _ => out.info(
                            f.at(Some(line)),
                            DiagCode::UnevaluatedExpression,
                            "setup(name=...) is not a string literal",
                        ),
                    },
                    "python_requires" => {
                        facts.python = literal_run(&toks, i + 2)
                            .filter(|(_, j)| is_punct(&toks, *j, b',') || is_punct(&toks, *j, b')'))
                            .map(|(v, _)| v);
                    }
                    "install_requires" => {
                        setup_requires_list(&toks, i + 2, line, f, out, &mut facts.deps);
                    }
                    // An empty list or table declares nothing.
                    "extras_require" | "tests_require" | "setup_requires"
                        if matches!(
                            (toks.get(i + 2), toks.get(i + 3)),
                            (Some((PyTok::Punct(b'['), _)), Some((PyTok::Punct(b']'), _)))
                                | (Some((PyTok::Punct(b'{'), _)), Some((PyTok::Punct(b'}'), _)))
                        ) && (is_punct(&toks, i + 4, b',') || is_punct(&toks, i + 4, b')')) => {}
                    "extras_require" | "tests_require" | "setup_requires" => out.info(
                        f.at(Some(line)),
                        DiagCode::UnevaluatedExpression,
                        format!("setup({k}=...) is not extracted (setup.py is never evaluated)"),
                    ),
                    _ => {}
                }
            }
            _ => {}
        }
        i += 1;
    }
    if need_name && facts.name.is_none() {
        let msg = if saw_setup {
            NO_PYTHON_NAME
        } else {
            NO_SETUP_CALL
        };
        out.info(f.at(None), DiagCode::UnevaluatedExpression, msg);
    }
    facts.leave_out();
    facts
}

fn setup_requires_list(
    toks: &[(PyTok, u32)],
    mut i: usize,
    line: u32,
    f: &SourceFile,
    out: &mut Out<'_>,
    deps: &mut Vec<RawDep>,
) {
    let close = match toks.get(i) {
        Some((PyTok::Punct(b'['), _)) => b']',
        Some((PyTok::Punct(b'('), _)) => b')',
        _ => {
            out.info(
                f.at(Some(line)),
                DiagCode::UnevaluatedExpression,
                "install_requires is not a literal list",
            );
            return;
        }
    };
    i += 1;
    loop {
        if is_punct(toks, i, close) {
            // `[...] + MORE`
            if !is_punct(toks, i + 1, b',') && !is_punct(toks, i + 1, b')') {
                out.info(
                    f.at(Some(line)),
                    DiagCode::UnevaluatedExpression,
                    "install_requires is not a plain literal list",
                );
            }
            return;
        }
        let item_line = toks.get(i).map_or(line, |t| t.1);
        let Some((v, j)) = literal_run(toks, i) else {
            out.info(
                f.at(Some(item_line)),
                DiagCode::UnevaluatedExpression,
                "install_requires contains a non-literal entry; the rest is not extracted",
            );
            return;
        };
        match parse_pep508(&v) {
            Some(r) => deps.push(RawDep::from_pep508(r, Scope::Compile, item_line)),
            None => out.warn(
                f.at(Some(item_line)),
                DiagCode::ParseError,
                format!("not a PEP 508 requirement: {v:?}"),
            ),
        }
        i = j;
        if is_punct(toks, i, b',') {
            i += 1;
        } else if !is_punct(toks, i, close) {
            out.info(
                f.at(Some(item_line)),
                DiagCode::UnevaluatedExpression,
                "install_requires is not a plain literal list",
            );
            return;
        }
    }
}

// --- lockfiles -------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct LockPkg {
    raw_name: String,
    line: u32,
    /// A local project (editable/virtual/directory), e.g. `.`.
    local: Option<String>,
    /// Where it comes from, when that is not a registry: a URL (`git+` before
    /// one of git), or the path of an archive.
    elsewhere: Option<String>,
    /// uv: a member of the workspace that the lockfile is for.
    member: bool,
    extras: LockExtras,
}

/// What the manifests of a module ask for, for the scopes of its lockfile.
struct Asked {
    scope: Scope,
    /// It is optional, and no extra of the manifest has it.
    lone: bool,
    /// The group of Poetry that it is in.
    group: Option<String>,
    /// It is in a table of Poetry, which Poetry 1 reads too.
    poetry: bool,
    /// Only some versions of Poetry ask for it: those that do not read the lists of
    /// the project, or, for [`Self::refuse`], those that go by the groups.
    older: bool,
    /// Poetry: the bound of a requirement that names a place.
    bound: Option<Range>,
    /// It is asked for only when that many before it are nowhere.
    last_of: usize,
    need: Need,
}

impl Asked {
    /// `None` for one that is for the environment of the build, which is not
    /// locked. A requirement that no version of Python of the project has leads
    /// nowhere: its marker says so.
    fn of(dir: &str, d: &RawDep, conditions: &mut Conditions, poetry: bool) -> Option<Asked> {
        if d.pin || d.scope == Scope::Build || d.name.is_empty() || d.by == AskedBy::Nobody {
            return None;
        }
        let url = d.url.clone().map(UvPlace::Url);
        let place = url.or_else(|| d.path.clone().map(UvPlace::Path));
        let place = place.and_then(|p| place_of(dir, "", &p));
        // For uv the bound is that of a requirement which may have a place.
        let placed = place.is_some() || d.sourced.is_some() && !poetry;
        let bound = d.spec.as_deref().filter(|_| d.left_out.is_none());
        let bound = bound.and_then(|b| parse_range(Ecosystem::Pypi, b));
        let (held, bound) = match placed {
            true => (bound.filter(|_| poetry), None),
            false => (None, bound),
        };
        let when = match &d.limits {
            Some((markers, python)) => conditions.add(markers.as_deref(), python.as_deref()),
            None => conditions.add(d.marker.as_deref(), None),
        };
        Some(Asked {
            scope: d.scope,
            lone: d.lone,
            group: d.group.clone().filter(|g| g != MAIN),
            poetry: d.poetry,
            older: d.by == AskedBy::Older,
            bound: held,
            last_of: 0,
            need: Need {
                name: norm_py(&d.name),
                bound,
                when,
                extras: d.extras.iter().map(|e| norm_py(e)).collect(),
                // Not the place that another requirement for it names.
                place,
                ..Need::default()
            },
        })
    }

    /// What the rows `deps` of a manifest ask for. A list with a place in it asks
    /// for each of its entries.
    fn of_all<'d>(
        dir: &str,
        deps: impl Iterator<Item = &'d RawDep>,
        conditions: &mut Conditions,
        poetry: bool,
    ) -> Vec<Asked> {
        let mut out = Vec::new();
        let mut deps: Vec<&RawDep> = deps.collect();
        deps.sort_by_key(|d| d.after && poetry);
        for d in deps {
            let Some(each) = d.each.as_ref().filter(|_| poetry) else {
                out.extend(Asked::of(dir, d, conditions, poetry));
                continue;
            };
            let from = out.len();
            for one in each {
                let one = RawDep {
                    scope: d.scope,
                    lone: d.lone,
                    group: d.group.clone(),
                    left_out: d.left_out.clone(),
                    by: d.by,
                    ..one.clone()
                };
                out.extend(Asked::of(dir, &one, conditions, poetry));
            }
            // Of a requirement of `[project]` with a marker the last one is that
            // itself: [`enriched`].
            if !each.is_empty() && !d.poetry && d.marker.is_some() {
                let others = out.len().saturating_sub(from + 1);
                if let Some(own) = out.last_mut() {
                    own.last_of = others;
                }
            }
        }
        out
    }

    /// Mark those of `all` that do not admit the version which the lockfile has from
    /// the place that they name. A Poetry that chooses the versions again leaves the
    /// package out then, and one that goes by the groups installs it.
    fn refuse(all: &mut [Asked], entries: &[Entry]) {
        if all.iter().all(|a| a.bound.is_none()) {
            return;
        }
        let mut versions: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
        for p in entries {
            if let (Some(place), Some(version)) = (&p.place, &p.version) {
                versions.entry((&p.name, place)).or_default().push(version);
            }
        }
        for a in all {
            let (Some(bound), Some(place)) = (&a.bound, &a.need.place) else {
                continue;
            };
            let refuses = |v: &&str| {
                let version = Version::parse(Ecosystem::Pypi, v);
                version.is_some_and(|v| bound.admits(&v) == Some(false))
            };
            let there = versions.get(&(a.need.name.as_str(), place.as_str()));
            a.older |= there.is_some_and(|all| all.iter().all(refuses));
        }
    }

    /// Of a requirements file only the name counts.
    fn of_row(d: &Dependency) -> Asked {
        Asked {
            scope: d.scope,
            lone: false,
            group: None,
            poetry: false,
            older: false,
            bound: None,
            last_of: 0,
            need: Need {
                name: d.coordinate.name.clone(),
                ..Need::default()
            },
        }
    }
}

/// What a lockfile says of the extras of a package.
#[derive(Debug, Clone)]
enum LockExtras {
    /// Those whose packages it lists.
    Listed(HashSet<String>),
    /// Each that pulls in something, with the packages; `None`: one of these
    /// is asked for with an extra of its own.
    Known(HashMap<String, Option<Vec<String>>>),
}

impl Default for LockExtras {
    fn default() -> Self {
        LockExtras::Listed(HashSet::new())
    }
}

impl LockExtras {
    /// Whether the packages that `extra` pulls in are among those of the
    /// lockfile.
    fn listed(&self, extra: &str, by_name: &HashMap<&str, Vec<usize>>) -> bool {
        match self {
            LockExtras::Listed(all) => all.contains(extra),
            LockExtras::Known(all) => match all.get(extra) {
                None => true,
                Some(None) => false,
                Some(Some(needs)) => needs.iter().all(|n| by_name.contains_key(n.as_str())),
            },
        }
    }
}

/// Stands for a source of a kind that is not known.
const UNKNOWN_SOURCE: &str = "unknown source";

/// Whether a Python version or requirement names where the package comes
/// from (`1.2.0 @ git+https://...`): its number is then not that of the
/// package of this name in a registry.
pub(crate) fn has_place(value: &str) -> bool {
    value.starts_with("@ ") || value.contains(" @ ")
}

fn norm_py(s: &str) -> String {
    Coordinate::new(Ecosystem::Pypi, s).name
}

/// The packages of a `uv.lock`: what the answer says of each, and what the
/// search for its scopes reads.
fn uv_packages(root: &toml_lite::Value, conditions: &mut Conditions) -> (Vec<LockPkg>, Vec<Entry>) {
    let mut names = |v: Option<&toml_lite::Value>| -> Vec<Need> {
        let one = |d: &toml_lite::Value| {
            let text = |k: &str| d.get(k).and_then(|x| x.as_str());
            Some(Need {
                name: norm_py(text("name")?),
                version: text("version").map(str::to_string),
                when: conditions.add(text("marker"), None),
                extras: names_in(d.get("extra")),
                ..Need::default()
            })
        };
        let all = v.and_then(|v| v.as_arr()).unwrap_or(&[]).iter();
        all.filter_map(one).collect()
    };
    let members = root.path(&["manifest", "members"]);
    let members = members.and_then(|v| v.as_arr()).unwrap_or(&[]).iter();
    let members: HashSet<String> = members.filter_map(|m| m.as_str()).map(norm_py).collect();
    let asked = uv_extras(root);
    let (mut out, mut entries) = (Vec::new(), Vec::new());
    for p in root.get("package").and_then(|v| v.as_arr()).unwrap_or(&[]) {
        let Some(n) = p.get("name") else { continue };
        let Some(raw) = n.as_str() else { continue };
        let source = p.get("source");
        let local = source.and_then(|s| {
            ["editable", "virtual", "directory"]
                .iter()
                .find_map(|k| s.get(k).and_then(|x| x.as_str()).map(str::to_string))
        });
        let elsewhere = source.filter(|s| s.get("registry").is_none()).map(|s| {
            let text = |k: &str| s.get(k).and_then(|x| x.as_str());
            match text("git") {
                Some(git) => format!("git+{git}"),
                None => text("url")
                    .or(text("path"))
                    .unwrap_or(UNKNOWN_SOURCE)
                    .into(),
            }
        });
        out.push(LockPkg {
            raw_name: raw.to_string(),
            line: n.line(),
            local,
            elsewhere,
            member: members.contains(&norm_py(raw)),
            extras: LockExtras::Listed(asked.get(&norm_py(raw)).cloned().unwrap_or_default()),
        });
        let mut lists = |key: &str| -> Vec<(String, Vec<Need>)> {
            let all = table_of(p, &[key]).iter();
            all.map(|(k, v)| (norm_py(k), names(Some(v)))).collect()
        };
        let optional = lists("optional-dependencies");
        let dev = lists("dev-dependencies");
        entries.push(Entry {
            name: norm_py(raw),
            version: p
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            deps: names(p.get("dependencies")),
            optional,
            dev,
            ..Entry::default()
        });
    }
    (out, entries)
}

/// The sets of extras and groups in conflict of a `uv.lock`.
fn uv_conflicts(root: &toml_lite::Value) -> Vec<Vec<String>> {
    let item = |v: &toml_lite::Value| {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str());
        let package = norm_py(text("package")?);
        let of = |kind: &str| Some(conflict_item(kind, &package, &norm_py(text(kind)?)));
        of("extra").or_else(|| of("group"))
    };
    let sets = root
        .get("conflicts")
        .and_then(|c| c.as_arr())
        .unwrap_or(&[]);
    let sets = sets.iter().map(|s| s.as_arr().unwrap_or(&[]));
    sets.map(|s| s.iter().filter_map(item).collect()).collect()
}

/// The extras, by package, whose packages a `uv.lock` lists: it has them for
/// one that is asked for, and an extra that pulls in nothing (for the versions
/// of Python it is for) is only among the requirements of a member. One that is
/// asked for under a marker may not have been looked at.
fn uv_extras(root: &toml_lite::Value) -> HashMap<String, HashSet<String>> {
    let mut all: HashMap<String, HashSet<String>> = HashMap::new();
    for p in root.get("package").and_then(|v| v.as_arr()).unwrap_or(&[]) {
        let name = |v: &toml_lite::Value| v.get("name").and_then(|n| n.as_str()).map(norm_py);
        let own = table_of(p, &["optional-dependencies"]);
        if let (Some(n), false) = (name(p), own.is_empty()) {
            let extras = own.iter().map(|(e, _)| norm_py(e));
            all.entry(n).or_default().extend(extras);
        }
        let dev = table_of(p, &["metadata", "requires-dev"]).iter();
        let lists = p.path(&["metadata", "requires-dist"]).into_iter();
        for r in lists.chain(dev.map(|(_, v)| v)) {
            for r in r.as_arr().unwrap_or(&[]) {
                let extras = r.get("extras").and_then(|e| e.as_arr());
                if let (Some(n), Some(extras), None) = (name(r), extras, r.get("marker")) {
                    let extras = extras.iter().filter_map(|e| e.as_str()).map(norm_py);
                    all.entry(n).or_default().extend(extras);
                }
            }
        }
    }
    all
}

/// Most entries of one version of a package that a further one is compared with.
const MAX_TWINS: usize = 8;

/// [`uv_packages`] of a `poetry.lock` in the folder `dir`.
fn poetry_packages(
    dir: &str,
    root: &toml_lite::Value,
    conditions: &mut Conditions,
) -> (Vec<LockPkg>, Vec<Entry>) {
    let (mut out, mut entries) = (Vec::new(), Vec::new());
    // Poetry lists the extras of every package from its first version of the
    // format on, but for those that pull in nothing.
    let lists_extras = root.path(&["metadata", "lock-version"]).is_some();
    let mut known: HashMap<(String, Option<String>), Vec<_>> = HashMap::new();
    for p in root.get("package").and_then(|v| v.as_arr()).unwrap_or(&[]) {
        let Some(n) = p.get("name") else { continue };
        let Some(raw) = n.as_str() else { continue };
        let local = p.get("source").and_then(|s| {
            let ty = s.get("type").and_then(|x| x.as_str())?;
            (ty == "directory").then(|| {
                s.get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or(".")
                    .to_string()
            })
        });
        // `legacy` is an index of another name; no source is PyPI.
        let elsewhere = p.get("source").and_then(|s| {
            let text = |k: &str| s.get(k).and_then(|x| x.as_str());
            let url = text("url").unwrap_or(UNKNOWN_SOURCE);
            match text("type") {
                Some("legacy") => None,
                Some("git") => {
                    let rev = text("resolved_reference").or(text("reference"));
                    Some(at_revision(url, rev))
                }
                _ => Some(url.to_string()),
            }
        });
        let pkg = LockPkg {
            raw_name: raw.to_string(),
            line: n.line(),
            local: local.clone(),
            elsewhere,
            extras: match lists_extras {
                true => LockExtras::Known(
                    table_of(p, &["extras"])
                        .iter()
                        .map(|(e, needs)| (norm_py(e), poetry_extra(needs)))
                        .collect(),
                ),
                false => LockExtras::default(),
            },
            member: false,
        };
        let extras = table_of(p, &["extras"]).iter();
        // A project in a folder writes its paths from there.
        let from = local.as_deref().unwrap_or_default();
        let entry = Entry {
            name: norm_py(raw),
            version: p
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            deps: table_of(p, &["dependencies"])
                .iter()
                .flat_map(|(k, v)| poetry_needs((dir, from), k, v, conditions))
                .collect(),
            extras: lists_extras.then(|| {
                extras
                    .map(|(e, needs)| (norm_py(e), poetry_extra_names(needs)))
                    .collect()
            }),
            own: extras_of_itself(&norm_py(raw), p),
            groups: locked_groups(p, conditions),
            python: conditions.add(None, p.get("python-versions").and_then(|v| v.as_str())),
            extra: p.get("optional").is_some_and(|v| v.is_true()),
            place: p.get("source").and_then(|s| {
                let text = |k: &str| s.get(k).and_then(|x| x.as_str());
                let at = text("url").unwrap_or(UNKNOWN_SOURCE);
                // As long as [`UvPlace::of`] keeps one.
                let place = match text("type") {
                    Some("legacy") => return None,
                    Some("git") => UvPlace::Url(short_place(at_revision(at, None))),
                    Some("url") => UvPlace::Url(short_place(at.into())),
                    _ => UvPlace::Path(short_place(match text("subdirectory") {
                        Some(sub) => format!("{at}/{sub}"),
                        None => at.into(),
                    })),
                };
                place_of(dir, "", &place)
            }),
            ..Entry::default()
        };
        // One that the lockfile lists twice is one: Poetry takes either.
        let source = p.get("source").map(|s| {
            let text = |k: &str| s.get(k).and_then(|x| x.as_str()).map(str::to_string);
            [
                "type",
                "url",
                "reference",
                "resolved_reference",
                "subdirectory",
            ]
            .map(text)
        });
        let twins = known.entry((entry.name.clone(), entry.version.clone()));
        let twins: &mut Vec<(usize, _)> = twins.or_default();
        if twins
            .iter()
            .any(|(i, s)| *s == source && entries[*i] == entry)
        {
            continue;
        }
        if twins.len() < MAX_TWINS {
            twins.push((entries.len(), source));
        }
        out.push(pkg);
        entries.push(entry);
    }
    (out, entries)
}

/// The groups that an entry of a `poetry.lock` is for. One that no version of
/// Python of the project needs it in is listed too, with the marker `<empty>`.
fn locked_groups(p: &toml_lite::Value, conditions: &mut Conditions) -> Groups {
    let Some(groups) = p.get("groups").and_then(|g| g.as_arr()) else {
        let category = p.get("category").and_then(|v| v.as_str());
        return category.map_or(Groups::Unsaid, |c| Groups::Category(c == MAIN));
    };
    let markers = p.get("markers");
    let one = markers.and_then(|m| m.as_str());
    let groups = groups.iter().filter_map(|g| g.as_str());
    let said = groups.map(|g| {
        let marker = one.or_else(|| markers?.get(g)?.as_str());
        (norm_py(g), conditions.add(marker, None))
    });
    Groups::Said(said.collect())
}

/// A place as requirements and the entries of a `poetry.lock` are compared by it, as
/// Poetry does: a repository without a revision, and a path from the root of the
/// repository that has the lockfile in the folder `dir`. `from` is the folder that
/// a relative path starts from. The case of a host, and a `.git` or a slash at the
/// end of a URL, tell two places apart: Poetry compares the texts.
fn place_of(dir: &str, from: &str, place: &UvPlace) -> Option<String> {
    let url = match place {
        UvPlace::Member => return None,
        UvPlace::Path(p) => return Some(path_from(dir, from, p)),
        UvPlace::Url(url) => url.split('#').next().unwrap_or_default(),
    };
    let Some(git) = url.strip_prefix("git+") else {
        // `left @ ../left` and `left @ file:../left` name a path.
        let path = url.strip_prefix("file:").unwrap_or(url);
        return Some(match path.contains("://") || path.starts_with("//") {
            true => url.to_string(),
            false => path_from(dir, from, path),
        });
    };
    let (scheme, rest) = match git.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        // Poetry 2 writes `git@host:left.git` as a URL.
        None => ("ssh://".to_string(), git),
    };
    // An `@` can also stand before the host, and a `:` in a password.
    let rest = match rest.rsplit_once('@') {
        Some((repo, _)) if repo.contains('/') => repo,
        _ => rest,
    };
    let of_user = rest.find('/').map_or(rest, |end| &rest[..end]);
    let of_user = of_user.rfind('@').map_or(0, |at| at + 1);
    let (user, rest) = rest.split_at(of_user);
    // `git@host:folder/left.git` is `git@host/folder/left.git`, but for a port.
    let rest = match rest.split_once(':') {
        Some((host, path)) if !host.contains('/') => {
            let port = path.split('/').next().unwrap_or_default();
            match !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                true => rest.to_string(),
                false => format!("{host}/{}", path.trim_start_matches([':', '/'])),
            }
        }
        _ => rest.to_string(),
    };
    Some(format!("git+{scheme}{user}{rest}"))
}

/// The path `p` from the folder `from` of the folder `dir`, as short as it can be.
/// What is above the root of the repository starts with `..`.
fn path_from(dir: &str, from: &str, p: &str) -> String {
    let all = [dir, from, p].map(|p| p.trim().replace('\\', "/"));
    // One that is absolute does not start from a folder.
    let is_absolute = |p: &String| p.starts_with(['/', '~']) || p.get(1..2) == Some(":");
    let first = all.iter().rposition(is_absolute).unwrap_or(0);
    let mut out: Vec<&str> = Vec::new();
    for s in all[first..].iter().flat_map(|p| p.split('/')) {
        match s {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let root = if all[first].starts_with('/') { "/" } else { "" };
    format!("{root}{}", out.join("/"))
}

/// What a package of a `poetry.lock` in `dir` needs of `name`; its paths start
/// from the folder `from`.
fn poetry_needs(
    (dir, from): (&str, &str),
    name: &str,
    val: &toml_lite::Value,
    conditions: &mut Conditions,
) -> Vec<Need> {
    let one = |v: &toml_lite::Value| {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str());
        let bound = v.as_str().or_else(|| text("version"));
        let when = conditions.add(text("markers"), text("python"));
        let of_extras = conditions.extras_of(when).iter();
        let mut of_extras: Vec<String> = of_extras.map(|e| norm_py(e)).collect();
        of_extras.sort_unstable();
        Need {
            name: norm_py(name),
            version: None,
            bound: bound.and_then(|b| parse_range(Ecosystem::Pypi, b)),
            when,
            extras: names_in(v.get("extras")),
            optional: v.get("optional").is_some_and(|o| o.is_true()) || !of_extras.is_empty(),
            of_extras,
            place: UvPlace::of(v).and_then(|p| place_of(dir, from, &p)),
        }
    };
    poetry_items(val).iter().map(one).collect()
}

/// A list of names, normalized.
fn names_in(list: Option<&toml_lite::Value>) -> Vec<String> {
    let all = list.and_then(|e| e.as_arr()).unwrap_or(&[]).iter();
    all.filter_map(|e| e.as_str()).map(norm_py).collect()
}

/// The names in an extra of a `poetry.lock`.
fn poetry_extra_names(needs: &toml_lite::Value) -> Vec<String> {
    let needs = needs.as_arr().unwrap_or(&[]).iter();
    let name = |n: &str| {
        let end = n.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)));
        norm_py(&n[..end.unwrap_or(n.len())])
    };
    needs.filter_map(|n| n.as_str()).map(name).collect()
}

/// The extras of the package `p` of a `poetry.lock` that name others of its own
/// (`all = ["dask[array,frame]"]`), with these.
fn extras_of_itself(name: &str, p: &toml_lite::Value) -> HashMap<String, Vec<String>> {
    let of_one = |need: &str| -> Vec<String> {
        let Some((of, rest)) = need.split_once('[') else {
            return Vec::new();
        };
        let Some((names, _)) = rest.split_once(']').filter(|_| norm_py(of) == name) else {
            return Vec::new();
        };
        names.split(',').map(norm_py).collect()
    };
    let mut all = HashMap::new();
    for (extra, needs) in table_of(p, &["extras"]) {
        let needs = needs.as_arr().unwrap_or(&[]).iter();
        let own: Vec<String> = needs.filter_map(|n| n.as_str()).flat_map(of_one).collect();
        // Of two that are one name the last one counts, as with Poetry.
        match own.is_empty() {
            true => all.remove(&norm_py(extra)),
            false => all.insert(norm_py(extra), own),
        };
    }
    all
}

/// The packages of an extra in a `poetry.lock` (`["tomli (>=1) ; marker"]`);
/// `None` when they are not all known.
fn poetry_extra(needs: &toml_lite::Value) -> Option<Vec<String>> {
    let needs = needs.as_arr()?.iter().map(|n| {
        let n = n.as_str()?;
        let end = n.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)));
        let (name, rest) = n.split_at(end.unwrap_or(n.len()));
        (!name.is_empty() && !rest.trim_start().starts_with('[')).then(|| norm_py(name))
    });
    needs.collect()
}

/// The extras of the project that have what `a` asks for, by what the lockfile
/// says of them; `None` for what is not optional, and where only the manifest
/// has an extra for it.
fn extras_with(a: &Asked, extras: &[(String, Vec<String>)]) -> Option<Vec<String>> {
    if a.scope != Scope::Optional {
        return None;
    }
    let all = extras.iter().filter(|(_, has)| has.contains(&a.need.name));
    let all: Vec<String> = all.map(|(e, _)| e.clone()).collect();
    (a.lone || !all.is_empty()).then_some(all)
}

/// What the project, its extras and its groups ask for, and the other members
/// of its workspace; with `older` also what only an older Poetry reads. An entry
/// of a `uv.lock` for the project itself says it with the version; what that does
/// not have is asked for by the manifests alone.
fn lock_starts<'p>(
    pkgs: &[LockPkg],
    entries: &'p [Entry],
    root: &[bool],
    declared: &'p [Asked],
    extras: &[(String, Vec<String>)],
    older: bool,
) -> Vec<Start<'p>> {
    let mut starts = Vec::new();
    let mut has: HashSet<(bool, Scope, &str)> = HashSet::new();
    let run = |s: Scope| match s {
        Scope::Compile => Scope::Runtime,
        s => s,
    };
    for ((pkg, p), root) in pkgs.iter().zip(entries).zip(root) {
        if !root && !pkg.member {
            continue;
        }
        let mut add = |scope: Scope, needs: &'p [Need], item: Option<String>| {
            if *root {
                has.extend(needs.iter().map(|n| (true, run(scope), n.name.as_str())));
            }
            starts.push(Start {
                scope,
                needs: needs.iter().collect(),
                own: *root,
                group: None,
                extras: None,
                item,
                poetry: false,
            });
        };
        let main = if *root {
            Scope::Compile
        } else {
            Scope::Runtime
        };
        add(main, &p.deps, None);
        for (e, needs) in &p.optional {
            let item = conflict_item("extra", &p.name, e);
            add(Scope::Optional, needs, Some(item));
        }
        for (g, needs) in &p.dev {
            let item = conflict_item("group", &p.name, g);
            add(group_scope(g), needs, Some(item));
        }
    }
    for a in declared.iter().filter(|a| older || !a.older) {
        if !has.contains(&(true, run(a.scope), a.need.name.as_str())) {
            starts.push(Start {
                scope: a.scope,
                needs: vec![&a.need],
                own: true,
                group: a.group.clone(),
                extras: extras_with(a, extras),
                item: None,
                poetry: a.poetry,
            });
        }
    }
    starts
}

/// A lockfile as it is read.
struct Lock {
    pkgs: Vec<LockPkg>,
    /// Of each of `pkgs`, for the search.
    entries: Vec<Entry>,
    envs: Envs,
    /// uv: the extras and groups of which only one can be there, by the names
    /// that they have in a marker.
    conflicts: Vec<Vec<String>>,
    /// Poetry: the extras of the project, with the names of their packages.
    extras: Vec<(String, Vec<String>)>,
    poetry: bool,
}

fn emit_lock(
    out: &mut Out<'_>,
    f: &SourceFile,
    info: &PyModuleInfo,
    lock: Lock,
    declared: &[Asked],
    asked: &HashMap<String, BTreeSet<String>>,
    dir_modules: &HashMap<String, PyModuleInfo>,
) {
    let (pkgs, entries) = (&lock.pkgs, &lock.entries);
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, p) in entries.iter().enumerate() {
        by_name.entry(p.name.as_str()).or_default().push(i);
    }
    let is_root = |(pkg, p): (&LockPkg, &Entry)| {
        pkg.local.as_deref() == Some(".") || info.name.as_deref() == Some(p.name.as_str())
    };
    let root: Vec<bool> = pkgs.iter().zip(entries).map(is_root).collect();
    let uses_with = |older: bool, envs: Envs| {
        let starts = lock_starts(pkgs, entries, &root, declared, &lock.extras, older);
        let (conflicts, poetry) = (&lock.conflicts, lock.poetry);
        uses(entries, &by_name, &root, &starts, envs, conflicts, poetry)
    };
    let (mut used, mut cut, mut envs) = uses_with(false, lock.envs);
    if declared.iter().any(|a| a.older) {
        // What only an older Poetry installs, or only a newer one, is not certain.
        envs.forget();
        let (with, more, _) = uses_with(true, envs);
        used = used
            .into_iter()
            .zip(with)
            .map(|(a, b)| a.or_by(b))
            .collect();
        cut |= more;
    }
    if cut {
        out.warn(
            f.at(None),
            DiagCode::CountCap,
            "lock graph traversal budget exhausted",
        );
    }
    if lock.poetry {
        let place = |i: usize| {
            let (version, p) = (entries[i].version.as_deref(), &pkgs[i]);
            (version, p.local.as_deref(), p.elsewhere.as_deref())
        };
        for all in by_name.values().filter(|all| all.len() > 1) {
            agree(all, &mut used, place);
        }
    }
    // Of an entry that may be there or another one of its name: these versions,
    // by scope. Beside one that is certain it may be none of them.
    let mut one_of: HashMap<(usize, Scope), String> = HashMap::new();
    let how = |i: usize, scope: Scope| match &used[i] {
        Use::In(s) => s.get(&scope).copied(),
        _ => None,
    };
    for all in by_name.values().filter(|all| all.len() > 1) {
        let scopes = all.iter().filter_map(|i| match &used[*i] {
            Use::In(s) => Some(s.keys().copied()),
            _ => None,
        });
        let scopes: BTreeSet<Scope> = scopes.flatten().collect();
        for scope in scopes {
            // What the project needs itself is there when it runs.
            let of = |i: usize| match scope {
                Scope::Compile => how(i, scope).or(how(i, Scope::Runtime)),
                Scope::Runtime => how(i, scope).or(how(i, Scope::Compile)),
                _ => how(i, scope),
            };
            let there: Vec<usize> = all.iter().copied().filter(|i| of(*i).is_some()).collect();
            if there.iter().any(|i| of(*i) != Some(Certainty::Open)) {
                continue;
            }
            let versions: BTreeSet<&str> = there
                .iter()
                .filter(|i| pkgs[**i].elsewhere.is_none())
                .filter_map(|i| entries[*i].version.as_deref())
                .collect();
            // The rows of one file have few versions of a package.
            if versions.len() == there.len() && (2..=MAX_VERSIONS).contains(&there.len()) {
                let text = versions.into_iter().collect::<Vec<_>>().join(" || ");
                one_of.extend(there.into_iter().map(|i| ((i, scope), text.clone())));
            }
        }
    }
    let by_name = &by_name;
    // The projects of this snapshot that the module declares have a row that
    // says where they are.
    let rows = out.o.dependencies.iter();
    let known: HashSet<String> = rows
        .filter(|d| d.module == info.idx && d.source == DepSource::Declared)
        .filter(|d| matches!(d.target, Resolution::InternalResolved { .. }))
        .map(|d| d.coordinate.name.clone())
        .collect();
    let needed: HashSet<&str> = entries
        .iter()
        .flat_map(|p| {
            let more = p.optional.iter().chain(&p.dev).flat_map(|(_, needs)| needs);
            let all = p.deps.iter().chain(more);
            all.map(|n| n.name.as_str()).filter(|n| *n != p.name)
        })
        .collect();
    for (i, (p, used)) in pkgs.iter().zip(used).enumerate() {
        let Entry { name, version, .. } = &entries[i];
        if root[i] || name.is_empty() {
            continue;
        }
        // uv lists every member of a workspace, also one that nothing uses.
        let unused = p.member && !needed.contains(name.as_str());
        // Beside a second entry of the name, that row does not say it all.
        let only = by_name.get(name.as_str()).is_none_or(|v| v.len() < 2);
        if p.local.is_some() && (unused || only && known.contains(name)) {
            continue;
        }
        // The version of what is at a URL or a path says nothing of the
        // package that a registry has under this name.
        let project = p.local.as_deref().and_then(|at| {
            let dir = join_norm(dirname(&f.path), at)?;
            dir_modules.get(&dir).filter(|m| m.idx != info.idx)
        });
        let (locked_version, target) = match p.local.as_ref().or(p.elsewhere.as_ref()) {
            None => (version.clone(), Resolution::Pending),
            Some(at) => {
                let version = version.as_deref().unwrap_or_default();
                let reason = match at.contains("://") || at.starts_with("git+") {
                    true => direct_url_reason(at),
                    false => format!("local path dependency: {at}"),
                };
                let version = format!("{version} @ {at}").trim().to_string();
                let target = match project {
                    Some(m) => Resolution::InternalResolved { module: m.idx },
                    None => Resolution::Unresolved { reason },
                };
                (Some(version), target)
            }
        };
        let qualified = |why: &str| {
            let version = locked_version.as_deref().unwrap_or_default();
            Some(format!("{version}; {why}").trim().to_string())
        };
        let rows: Vec<(Scope, Option<String>)> = match used {
            Use::In(scopes) => {
                let version = |scope: Scope, there: Certainty| match there {
                    Certainty::Certain => locked_version.clone(),
                    Certainty::ByTool if lock.poetry => qualified(BY_POETRY),
                    Certainty::ByTool => qualified(BY_UV),
                    Certainty::PastLimit => qualified(PAST_LIMIT),
                    Certainty::Open => match one_of.get(&(i, scope)) {
                        None => qualified(PERHAPS),
                        all => all.cloned(),
                    },
                };
                scopes
                    .into_iter()
                    .map(|(s, there)| (s, version(s, there)))
                    .collect()
            }
            Use::Unknown => vec![(Scope::Dev, locked_version)],
            Use::Nowhere(scope) => vec![(scope, qualified(NOWHERE))],
        };
        let row = Dependency {
            use_unknown: false,
            published: None,
            module: info.idx,
            coordinate: Coordinate::new(Ecosystem::Pypi, &p.raw_name),
            raw_name: with_extras(
                &p.raw_name,
                asked
                    .get(name)
                    .into_iter()
                    .flatten()
                    .filter(|e| p.extras.listed(e, by_name)),
            ),
            constraint: None,
            locked_version: None,
            scope: Scope::Dev,
            source: DepSource::Locked,
            target,
            provenance: f.at(Some(p.line)),
        };
        for (scope, locked_version) in rows {
            out.dep(Dependency {
                scope,
                locked_version,
                ..row.clone()
            });
        }
    }
}

// ---------------------------------------------------------------------------
// NuGet / MSBuild
// ---------------------------------------------------------------------------

/// How the note on an import ends whose file was not among those read.
const NOT_READ: &str = " was not read";
/// And on one whose path holds an expression that is not evaluated.
const NEEDS_EVALUATION: &str = " needs evaluation";
/// And on one whose path leads out of the repository.
const OUTSIDE: &str = " points outside the repository";

/// The project SDKs that come with the toolset. Any other is a package.
const SHIPPED: &[&str] = &[
    "FSharp.NET.Sdk",
    "Microsoft.Docker.Sdk",
    "Microsoft.NET.Sdk",
    "Microsoft.NET.Sdk.BlazorWebAssembly",
    "Microsoft.NET.Sdk.Publish",
    "Microsoft.NET.Sdk.Razor",
    "Microsoft.NET.Sdk.StaticWebAssets",
    "Microsoft.NET.Sdk.Web",
    "Microsoft.NET.Sdk.Web.ProjectSystem",
    "Microsoft.NET.Sdk.WebAssembly",
    "Microsoft.NET.Sdk.WindowsDesktop",
    "Microsoft.NET.Sdk.Worker",
];

/// A property value and where it was set.
#[derive(Debug, Clone)]
struct Prop<'f> {
    value: String,
    file: Option<&'f SourceFile>,
    line: u32,
    /// The value had a raw `$(...)` that could not be substituted.
    unresolved: bool,
    /// A conditional assignment that was not decided may have changed (or
    /// not made) this value, so a condition cannot rely on it.
    uncertain: bool,
    /// The other values that it can have then; empty when it may not be set.
    alts: Vec<String>,
}

#[derive(Debug, Clone)]
struct Item<'f> {
    include: String,
    /// Every version that it can have. Which one applies depends on a
    /// condition that is not decided (the target framework, the
    /// configuration) when there is more than one.
    version: Vec<String>,
    version_override: Vec<String>,
    analyzer: bool,
    /// `IncludeAssets` / `ExcludeAssets` / `PrivateAssets` as written
    /// (agent-tools §5.2); an `Update` that sets one replaces it.
    assets: crate::nuget_published::AssetMeta,
    file: &'f SourceFile,
    line: u32,
    /// Its place among all items, for a later `Remove`.
    seq: usize,
    /// It stands under a condition, so not every build may have it.
    conditional: bool,
    /// Whether it is there, or what it is, depends on something that is not
    /// evaluated: its row says so.
    open: bool,
    /// The builds of the project that have it for certain, by a bit for each of
    /// [`Eval::frameworks`]. Without one no tool takes it for a use.
    on: u16,
    /// One that may not apply sets `assets`.
    assets_open: bool,
    /// It is a `GlobalPackageReference`.
    global: bool,
    /// The SDK adds it, with a version that only the SDK knows.
    of_sdk: bool,
    /// And it is the earlier release that package validation downloads.
    baseline: bool,
    /// And not where the project has a reference of its own.
    implicit: bool,
}

/// What one or more `Update` items do to a value of the items before them.
#[derive(Debug, Clone, Default)]
struct Edit {
    values: Vec<String>,
    /// The value before them does not count any more.
    replaces: bool,
}

impl Edit {
    /// Put an `Update` that stands before these in front of them.
    fn after(&mut self, values: &[String], certain: bool) {
        if self.replaces || values.is_empty() {
            return;
        }
        let mut all = values.to_vec();
        assign(&mut all, std::mem::take(&mut self.values), false);
        self.values = all;
        self.replaces = certain;
    }

    fn apply(&self, have: &mut Vec<String>) {
        if self.values.is_empty() {
            return;
        }
        if !self.replaces && have.is_empty() {
            have.push(String::new());
        }
        assign(have, self.values.clone(), self.replaces);
    }
}

/// An `Update` item: what it gives to the items before it that it names.
#[derive(Debug)]
struct Update {
    seq: usize,
    /// The values, and whether they are given for certain.
    version: (Vec<String>, bool),
    version_override: (Vec<String>, bool),
    assets: crate::nuget_published::AssetMeta,
    /// It applies for certain.
    certain: bool,
    /// Not all of `assets` are certain.
    assets_open: bool,
}

/// The `Update` items of one kind and id that stand after an item, together.
#[derive(Debug, Default)]
struct Updates {
    /// Those that are not yet part of the fields below, in order.
    before: Vec<std::rc::Rc<Update>>,
    version: Edit,
    version_override: Edit,
    assets: crate::nuget_published::AssetMeta,
    /// One that may not apply sets which assets are used.
    assets_open: bool,
}

impl Updates {
    /// Change `it`. The items come last first, so that every `Update` is
    /// looked at once, however many items it changes.
    fn apply(&mut self, it: &mut Item<'_>) {
        while let Some(u) = self.before.pop_if(|u| u.seq > it.seq) {
            step(1);
            self.assets_open |= u.assets_open;
            self.version.after(&u.version.0, u.version.1);
            self.version_override
                .after(&u.version_override.0, u.version_override.1);
            for (have, new) in [
                (&mut self.assets.include, &u.assets.include),
                (&mut self.assets.exclude, &u.assets.exclude),
                (&mut self.assets.private, &u.assets.private),
            ] {
                if new.is_none() || have.is_some() {
                    continue;
                }
                match u.certain {
                    true => have.clone_from(new),
                    false => self.assets_open = true,
                }
            }
        }
        self.version.apply(&mut it.version);
        self.version_override.apply(&mut it.version_override);
        for (have, new) in [
            (&mut it.assets.include, &self.assets.include),
            (&mut it.assets.exclude, &self.assets.exclude),
            (&mut it.assets.private, &self.assets.private),
        ] {
            if new.is_some() {
                have.clone_from(new);
            }
        }
        it.assets_open |= self.assets_open;
        it.conditional |= self.assets_open;
    }
}

/// The items of one `<ItemGroup>`, for when every property is known (MSBuild
/// evaluates every property before any item).
#[derive(Debug, Clone)]
struct Group<'d, 'f> {
    file: &'f SourceFile,
    doc: &'d xml_lite::Doc,
    elem: &'d xml_lite::Elem,
    /// It is under a condition that is not decided.
    unsure: bool,
    /// The frameworks for which that holds all the same.
    on: Vec<String>,
}

/// Most frameworks of a project for which its conditions are looked at.
const MAX_TARGETS: usize = 16;
/// Most versions that are kept for one package of a project.
const MAX_VERSIONS: usize = 16;
/// Stands last among the versions when there are more than are kept, or one
/// that is not known.
const MORE: &str = "...";

/// Add the values of one more assignment: they replace the ones before when
/// it is certain, and are more possible ones when not. After
/// [`MAX_VERSIONS`] of them there is only [`MORE`].
fn assign(have: &mut Vec<String>, new: Vec<String>, certain: bool) {
    if certain {
        have.clear();
    }
    for v in new {
        step(have.len());
        if have.len() > MAX_VERSIONS {
            return;
        }
        if !have.contains(&v) {
            let full = have.len() == MAX_VERSIONS;
            have.push(if full { MORE.into() } else { v });
        }
    }
}

/// The versions `all` as one requirement; `None` for none.
fn any_of(all: &[String]) -> Option<String> {
    let set: Vec<&str> = all.iter().map(String::as_str).collect();
    let set: Vec<&str> = set.into_iter().filter(|v| !v.is_empty()).collect();
    (!set.is_empty()).then(|| set.join(" || "))
}

/// Whether `s` holds an expression that was not evaluated: a property, other
/// items or metadata.
fn is_computed(s: &str) -> bool {
    ["$(", "@(", "%("].iter().any(|x| s.contains(x))
}

impl Item<'_> {
    fn prov(&self) -> Provenance {
        // No line names what the SDK adds.
        self.file.at((!self.of_sdk).then_some(self.line))
    }

    /// Where its row is from; `written` for one that a file has.
    fn source(&self, written: DepSource) -> DepSource {
        match (self.of_sdk, self.baseline) {
            (_, true) => DepSource::SdkBaseline,
            (true, false) => DepSource::Sdk,
            (false, false) => written,
        }
    }

    /// `PrivateAssets` has `all`: nothing of it reaches a user of the package.
    fn private_all(&self) -> bool {
        let private = self.assets.private.as_deref().unwrap_or("");
        let mut all = private.split(';');
        !self.assets_open && all.any(|x| x.trim().eq_ignore_ascii_case("all"))
    }
}

/// The parsed XML of every NuGet file, with a case-insensitive path index.
#[derive(Debug)]
struct NetCx<'f> {
    docs: HashMap<String, (&'f SourceFile, xml_lite::Doc)>,
    lower: HashMap<String, String>,
    /// Lowercased names of every property some read MSBuild file sets.
    defined: HashSet<String>,
    /// The files of each folder, in the order in which a pattern gives them.
    dirs: HashMap<String, Vec<String>>,
    /// The folders by their lowercased names.
    lower_dirs: HashMap<String, Vec<String>>,
    /// Symbolic links and submodules: what is there is not known.
    away: HashSet<String>,
    /// The files that could not be read. Each has a note that says so.
    unread: HashSet<String>,
    /// The folders with a `Directory.Build.rsp`, and whether it can set a
    /// property.
    options: HashMap<String, bool>,
    /// The components of ASP.NET, by path.
    razor: BTreeSet<String>,
    /// [`NetCx::away`] in order.
    links: BTreeSet<String>,
    /// What is left of [`Limits::max_steps`]: one is about one element or a
    /// short text.
    left: Budget,
}

/// Most bytes of a value that is put together.
const MAX_VALUE: usize = 64 * 1024;
/// What an item costs that is kept.
const ITEM: usize = 50;
/// Most bytes of an id or a version. No package has a longer one.
const MAX_ID: usize = 1024;
/// Deepest nesting of expressions in one text.
const MAX_CALLS: usize = 16;

/// What is at a path of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
enum There {
    /// This file.
    File(String),
    /// This file, whose name differs in case: some systems find it.
    OtherCase(String),
    /// It is in a submodule or behind a symbolic link.
    Away,
    /// No file that was read.
    Nothing,
}

impl NetCx<'_> {
    fn spend(&self, n: usize) -> bool {
        self.left.spend(n)
    }

    fn spend_text(&self, n: usize) -> bool {
        self.left.spend_text(n)
    }

    fn there(&self, path: &str) -> There {
        if !self.spend_text(path.len()) {
            return There::Away;
        }
        if self.docs.contains_key(path) || self.unread.contains(path) {
            return There::File(path.to_string());
        }
        let away = |d: &str| {
            self.spend_text(d.len());
            self.away.contains(d)
        };
        if !self.away.is_empty() && ups(path).any(away) {
            return There::Away;
        }
        match self.lower.get(&path.to_ascii_lowercase()) {
            Some(p) => There::OtherCase(p.clone()),
            None => There::Nothing,
        }
    }

    /// Whether a component of ASP.NET is among the files that a project in
    /// `dir` takes by default. `None` when that is not known.
    fn has_razor(&self, dir: &str) -> Option<bool> {
        let below = match dir {
            "" => String::new(),
            dir => format!("{dir}/"),
        };
        let inside = |all: &BTreeSet<String>| {
            let mut found = Some(false);
            let all = all.range(below.clone()..);
            for path in all.map_while(|p| p.strip_prefix(&below)) {
                if !self.spend_text(path.len()) {
                    return None;
                }
                let folders = dirname(path);
                // What is in a folder with such a name is left out.
                if folders.split('/').any(|d| d.starts_with('.')) {
                    continue;
                }
                // Those of the build and of other tools are left out too, by
                // some of the SDKs or in some places.
                let other = ["bin", "obj", "node_modules", "bower_components"];
                let other = |d: &str| other.iter().any(|o| d.eq_ignore_ascii_case(o));
                if !folders.split('/').any(other) {
                    return Some(true);
                }
                found = None;
            }
            found
        };
        // A link or a submodule can have one.
        match inside(&self.razor) {
            Some(false) if inside(&self.links) != Some(false) => None,
            known => known,
        }
    }

    /// `name` in `dir` or the nearest ancestor that has it.
    fn find_up(&self, dir: &str, name: &str) -> There {
        let at = |d: &str| match d {
            "" => self.there(name),
            d => self.there(&format!("{d}/{name}")),
        };
        let mut all = ups(dir).map(at);
        all.find(|t| *t != There::Nothing).unwrap_or(There::Nothing)
    }
}

/// The files that an import names.
#[derive(Debug)]
struct Imported {
    files: Vec<String>,
    /// When the import applies, each of `files` is imported for certain.
    sure: bool,
    /// Something that it names has no file here.
    gap: Option<Gap>,
}

/// Why an import, or a part of it, leads to no file that was read.
#[derive(Debug)]
struct Gap {
    msg: String,
    /// A build may have the file all the same. Otherwise it is known that the
    /// repository has none at that place.
    open: bool,
}

impl Default for Imported {
    fn default() -> Self {
        Imported {
            files: Vec::new(),
            sure: true,
            gap: None,
        }
    }
}

impl Imported {
    /// One more gap; one that is open counts before the others.
    fn miss(&mut self, msg: String, open: bool) {
        if self.gap.as_ref().is_none_or(|g| open && !g.open) {
            self.gap = Some(Gap { msg, open });
        }
    }

    fn unknown(msg: String) -> Self {
        let mut out = Imported::default();
        out.miss(msg, true);
        out
    }
}

/// How often a file was read for a project.
#[derive(Debug, Default)]
struct Visit {
    times: usize,
    /// One of the imports applies for certain. MSBuild leaves out the later
    /// ones.
    certain: bool,
    /// It is being read: MSBuild leaves out an import of it in itself.
    open: bool,
}

/// Most times that a file is read for one project. After an import that may
/// not apply, the next one can be the first.
const MAX_VISITS: usize = 3;

/// Where a project has the files of the SDK, and with them the shared files
/// of the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Form {
    /// `Sdk="..."`: around the project file. So it is taken for a project
    /// that imports nothing of the toolset.
    #[default]
    Around,
    /// `<Import Project="Sdk.props" Sdk="..."/>`: at that place.
    Imports,
    /// An older project, which imports the files of the toolset by a path.
    Old,
}

/// The form of the project `doc`.
fn form_of(doc: &xml_lite::Doc) -> Form {
    let named = |e: &xml_lite::Elem| e.attr("sdk").is_some_and(|s| !s.trim().is_empty());
    let around = |root: &xml_lite::Elem| named(root) || doc.children(root).any(|e| e.name == "sdk");
    if doc.root().is_some_and(around) {
        return Form::Around;
    }
    let imports = doc.elems.iter().filter(|e| e.name == "import");
    let mut out = Form::Around;
    for e in imports {
        let project = e.attr("project").unwrap_or("");
        match toolset_file(project, e.attr("sdk")) {
            Some(_) if named(e) => return Form::Imports,
            Some(_) => out = Form::Old,
            None => {}
        }
    }
    out
}

/// The two files of the toolset that import shared files of the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolsetFile {
    /// `Directory.Build.props` and `Directory.Packages.props`.
    Props,
    /// `Directory.Build.targets`.
    Targets,
}

/// Which of them the import of `project`, from `sdk` or by a path, is.
fn toolset_file(project: &str, sdk: Option<&str>) -> Option<ToolsetFile> {
    let path = project.trim().to_ascii_lowercase().replace('\\', "/");
    if sdk.is_some_and(|s| !s.trim().is_empty()) {
        return match path.as_str() {
            "sdk.props" => Some(ToolsetFile::Props),
            "sdk.targets" => Some(ToolsetFile::Targets),
            _ => None,
        };
    }
    if !is_toolset(&path) {
        return None;
    }
    match path.rsplit('/').next()? {
        "microsoft.common.props" => Some(ToolsetFile::Props),
        "microsoft.csharp.targets"
        | "microsoft.visualbasic.targets"
        | "microsoft.fsharp.targets"
        | "microsoft.common.targets" => Some(ToolsetFile::Targets),
        _ => None,
    }
}

/// `s` without the escapes of MSBuild (`%2E` is `.`).
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some((&c, tail)) = rest.split_first() {
        let hex = |i: usize| char::from(*tail.get(i)?).to_digit(16);
        let code = hex(0).zip(hex(1)).filter(|_| c == b'%');
        match code.and_then(|(a, b)| u8::try_from(a * 16 + b).ok()) {
            Some(b) if b.is_ascii() => {
                out.push(b);
                rest = tail.get(2..).unwrap_or_default();
            }
            _ => {
                out.push(c);
                rest = tail;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// By what MSBuild compares two items of the project in `dir`: a path is the
/// same in all its spellings.
fn key_of(kind: &str, dir: &str, id: &str) -> String {
    let path = (kind == "projectreference").then(|| join_norm(dir, id));
    path.flatten()
        .unwrap_or_else(|| id.to_string())
        .to_ascii_lowercase()
}

/// A `Remove`. Under a condition that is not decided it takes nothing away:
/// another build may use the package. The rows of its items say so.
#[derive(Debug)]
struct Removal {
    /// The item's element name.
    kind: String,
    ids: Vec<String>,
    /// It takes away the items before this one.
    seq: usize,
    certain: bool,
    /// The builds in which it may, by a bit as in [`Item::on`].
    on: u16,
}

/// The last item of a kind that changes others which it does not name in a
/// way that is evaluated (`Update="@(Other)"`, `Remove="Some.*"`).
#[derive(Debug, Clone, Copy, Default)]
struct Blanket {
    /// It takes them away or sets a version.
    open: usize,
    /// It sets a version.
    version: usize,
    /// It sets which assets are used.
    assets: usize,
}

/// The switches for the packages that the SDK adds to an F# project.
const NO_FSHARP_CORE: &str = "disableimplicitfsharpcorereference";
const NO_VALUE_TUPLE: &str = "disableimplicitsystemvaluetuplereference";

/// The id in a [`Removal`] of every item of its kind.
const ALL: &str = "*";

/// Most values that are kept for one name of a project. With more, any name
/// can be the one.
const MAX_NAMES: usize = 8;

/// The values that `PackageId` or `AssemblyName` can have: one that a
/// condition may set does not replace the ones before it.
#[derive(Debug, Default)]
struct Values {
    /// As they are evaluated; empty for the default.
    all: Vec<String>,
    /// One of them is set for certain, so the default is only one of `all`.
    sure: bool,
}

impl Values {
    fn with_default(&self) -> impl Iterator<Item = &str> {
        let default = (!self.sure).then_some("");
        self.all.iter().map(String::as_str).chain(default)
    }

    /// One more assignment, which may have any of `values`.
    fn assign(&mut self, values: Vec<String>, certain: bool) {
        if certain {
            self.all.clear();
            self.sure = true;
        }
        for v in values {
            if self.all.len() <= MAX_NAMES && !self.all.contains(&v) {
                self.all.push(v);
            }
        }
    }
}

/// `v` with [`computed_name::ANY`] for what was not evaluated.
fn known_of(v: &str) -> String {
    let known = || {
        let (start, rest) = v.split_once("$(")?;
        let (_, end) = rest.rsplit_once(')')?;
        Some(format!("{start}{}{end}", computed_name::ANY))
    };
    match v.contains("$(") {
        true => known().unwrap_or_else(|| computed_name::ANY.into()),
        false => v.into(),
    }
}

/// A project's evaluation state.
#[derive(Debug, Default)]
struct Eval<'f> {
    /// Items and removals seen so far.
    seq: usize,
    /// Within a condition that is not decided: the frameworks for which the code
    /// there is evaluated for certain.
    on: Option<Vec<String>>,
    removals: Vec<Removal>,
    /// By kind and lowercased id.
    updates: HashMap<(String, String), Updates>,
    blankets: HashMap<String, Blanket>,
    props: HashMap<String, Prop<'f>>,
    package_refs: Vec<Item<'f>>,
    project_refs: Vec<Item<'f>>,
    /// `GlobalPackageReference` items that are not yet package references.
    global_refs: Vec<Item<'f>>,
    /// `PackageDownload` items, and project SDKs that are packages.
    tools: Vec<Item<'f>>,
    /// `DotNetCliToolReference` items: the tools of older projects.
    cli_tools: Vec<Item<'f>>,
    /// Lowercased id -> central `PackageVersion`.
    package_versions: HashMap<String, Item<'f>>,
    /// Those of which the first item gives no version, if it applies.
    unversioned: HashSet<String>,
    /// A `PackageVersion` whose id is not known can be the first of any id.
    any_version: bool,
    visited: HashMap<String, Visit>,
    /// The project file, and its folder.
    project: Option<&'f SourceFile>,
    dir: String,
    form: Form,
    /// The files of the SDK before the project, and those after it, were
    /// passed; and the place among the item groups where NuGet makes package
    /// references of the global ones.
    started: bool,
    finished: bool,
    globals_at: usize,
    /// The place among the item groups of the packages that the SDK adds.
    sdk_at: Option<usize>,
    /// The SDK adds those of F#; and whether that is certain.
    fsharp: Option<bool>,
    /// The SDKs that the project names.
    sdks: sdk_packages::Sdks,
    /// A file that the SDK reads after its own sets one of the properties by
    /// which it has decided on its packages by then.
    late: bool,
    /// An item adds content that can be a component of ASP.NET, or takes some
    /// away.
    content: bool,
    /// The lists of the SDK, by which it finds its packages, that the
    /// repository adds to or takes from (`KnownILLinkPack`).
    known: sdk_packages::Known,
    /// It uses `MSTest.Sdk`: the versions of it, and whether that is certain.
    mstest: Option<(Vec<String>, bool)>,
    /// `TargetFrameworks`, where the project gives `TargetFramework` a value
    /// too. A build for each of them has its name as the value of that,
    /// whatever a file says.
    inner: Option<Prop<'f>>,
    /// The project gives `TargetFramework` a value, and is built for one alone:
    /// before that it has none.
    one_framework: bool,
    /// Read it once more, with that.
    again: bool,
    /// A condition asked for it before it had one.
    early: std::cell::Cell<bool>,
    /// An import that was not followed came after its value.
    framework_open: bool,
    /// The kinds of items with a version in an `ItemDefinitionGroup`.
    defaults: HashSet<String>,
    /// The file that is evaluated.
    here: Option<String>,
    /// `PrunePackageReference` ids (lowercased; `*` when not literal).
    prune_items: Vec<String>,
    package_id: Values,
    assembly_name: Values,
    /// The SDK has given `AssemblyName` its default: it does so before the
    /// project file, and older projects get it after all of theirs.
    named: bool,
    /// An import was not followed: its path is not known, or it is of an SDK
    /// that is a package.
    blind: bool,
    /// A `Directory.Packages.props` was read: without one NuGet does not take
    /// versions from `PackageVersion` items. `None`: perhaps.
    packages_file: Option<bool>,
}

/// Every value that `s` can have, the first one that was set first, and
/// whether nothing stayed raw. A property with more than one value gives one
/// for each; with too many together it stays raw.
fn interp_all(s: &str, props: &HashMap<String, Prop<'_>>) -> (Vec<String>, bool) {
    if !s.contains("$(") {
        return (vec![s.to_string()], true);
    }
    let mut several = false;
    let (v, ok) = interp_into(s, props, &mut several);
    if !several {
        return (vec![v], ok);
    }
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for after in s.split("$(").skip(1) {
        let end = after.find([')', '.', '(']).unwrap_or(after.len());
        let name = after[..end].trim().to_ascii_lowercase();
        if seen.insert(name.clone()) {
            names.push(name);
        }
    }
    let is_open = |n: &&String| props.get(*n).is_some_and(|p| !p.alts.is_empty());
    let open: Vec<&String> = names.iter().filter(is_open).collect();
    let ways = open.iter().fold(1usize, |n, name| {
        n.saturating_mul(props.get(*name).map_or(1, |p| p.alts.len() + 1))
    });
    if ways > MAX_NAMES {
        return (vec![s.to_string()], false);
    }
    // Only what `s` mentions: the table can be long.
    let mut named: HashMap<String, Prop<'_>> = names
        .iter()
        .filter_map(|n| Some((n.clone(), props.get(n)?.clone())))
        .collect();
    let (mut all, mut ok) = (Vec::new(), true);
    for way in 0..ways {
        let mut rest = way;
        for name in &open {
            let (Some(p), Some(one)) = (props.get(*name), named.get_mut(*name)) else {
                continue;
            };
            let n = p.alts.len() + 1;
            let v = (rest % n).checked_sub(1).and_then(|i| p.alts.get(i));
            one.value.clone_from(v.unwrap_or(&p.value));
            one.unresolved = one.value.contains("$(");
            rest /= n;
        }
        let (v, k) = interp(s, &named);
        ok &= k;
        if !all.contains(&v) {
            all.push(v);
        }
    }
    (all, ok)
}

/// Substitute `$(Name)` from `props`. Property functions (`$([...]::...)`,
/// `$(X.Substring(...))`) and unknown names stay raw; the bool is false if
/// anything stayed raw.
fn interp(s: &str, props: &HashMap<String, Prop<'_>>) -> (String, bool) {
    interp_into(s, props, &mut false)
}

/// [`interp`], which sets `several` when a property that it uses can have
/// another value too.
fn interp_into(s: &str, props: &HashMap<String, Prop<'_>>, several: &mut bool) -> (String, bool) {
    if calls(s) > MAX_CALLS {
        return (s.to_string(), false);
    }
    let mut out = String::with_capacity(s.len());
    let mut ok = true;
    let mut rest = s;
    while let Some(i) = rest.find("$(") {
        out.push_str(&rest[..i]);
        if out.len() > MAX_VALUE {
            return (s.to_string(), false);
        }
        let after = &rest[i + 2..];
        let end = closing(after);
        let Some(end) = end else {
            out.push_str(&rest[i..]);
            return (out, false);
        };
        let name = after[..end].trim();
        let simple = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let func = if name.starts_with('[') {
            prop_function(name, props, several)
        } else {
            None
        };
        match (
            func,
            props.get(&name.to_ascii_lowercase()).filter(|_| simple),
        ) {
            (Some(v), _) => out.push_str(&v),
            (None, Some(p)) => {
                out.push_str(&p.value);
                ok &= !p.unresolved;
                *several |= !p.alts.is_empty();
            }
            (None, None) => {
                out.push_str(&rest[i..i + 2 + end + 1]);
                ok = false;
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    (out, ok)
}

/// Evaluate the pure path property functions whose result depends only on
/// their arguments: `[System.IO.Path]::Combine`, and `GetFullPath`,
/// `[MSBuild]::NormalizeDirectory` / `NormalizePath` /
/// `EnsureTrailingSlash` when the path is rooted. A rooted path here starts
/// with `/` and is relative to the repository root, as
/// `$(MSBuildThisFileDirectory)` is. `None` (left raw, unresolved) for
/// anything else: other functions, a relative path that would depend on the
/// process's working directory, a path above the root, an argument that is
/// not a literal or a fully substituted property, or trailing member calls.
fn prop_function(
    expr: &str,
    props: &HashMap<String, Prop<'_>>,
    several: &mut bool,
) -> Option<String> {
    if let Some(dir) = parent_folder(expr, props, several) {
        return Some(dir);
    }
    let close = expr.find("]::")?;
    let class = expr[1..close].trim().to_ascii_lowercase();
    let rest = &expr[close + 3..];
    let open = rest.find('(')?;
    let method = rest[..open].trim().to_ascii_lowercase();
    let inner = rest[open + 1..].strip_suffix(')')?;
    // `inner` must be exactly the argument list: reject `F(a).Replace(b)`
    // and `F(a)(b)`, whose `)` the split above would hide.
    let mut depth = 0i32;
    let mut quote = None;
    for c in inner.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    let args = func_args(inner, props, several)?;
    let is_sep = |c: char| c == '/' || c == '\\';
    let combine = |args: &[String]| {
        let mut acc = String::new();
        for a in args.iter().filter(|a| !a.is_empty()) {
            if a.starts_with(is_sep) || a.get(1..2) == Some(":") {
                acc.clear();
            } else if !acc.is_empty() && !acc.ends_with(is_sep) {
                acc.push('/');
            }
            acc.push_str(a);
        }
        acc
    };
    // A rooted path, normalized; `None` when relative or above the root.
    let full = |p: &str, dir: bool| -> Option<String> {
        if !p.starts_with(is_sep) {
            return None;
        }
        let n = join_norm("", p)?;
        let mut r = format!("/{n}");
        if (dir || p.ends_with(is_sep)) && !r.ends_with('/') {
            r.push('/');
        }
        Some(r)
    };
    match (class.as_str(), method.as_str()) {
        ("system.io.path", "combine") if !args.is_empty() => Some(combine(&args)),
        ("system.io.path", "getfullpath") if args.len() == 1 => full(&args[0], false),
        ("msbuild", "normalizedirectory") if !args.is_empty() => full(&combine(&args), true),
        ("msbuild", "normalizepath") if !args.is_empty() => full(&combine(&args), false),
        ("msbuild", "ensuretrailingslash") if args.len() == 1 => {
            let a = &args[0];
            Some(if a.is_empty() || a.ends_with(is_sep) {
                a.clone()
            } else {
                format!("{a}/")
            })
        }
        _ => None,
    }
}

/// `[System.IO.Directory]::GetParent(path)`, with any number of `.Parent`,
/// and `.FullName` at the end.
fn parent_folder(
    expr: &str,
    props: &HashMap<String, Prop<'_>>,
    several: &mut bool,
) -> Option<String> {
    const CALL: &str = "[system.io.directory]::getparent(";
    let lower = expr.to_ascii_lowercase();
    let mut call = lower.strip_prefix(CALL)?.strip_suffix(".fullname")?;
    let mut above = 0usize;
    while let Some(c) = call.strip_suffix(".parent") {
        call = c;
        above += 1;
    }
    let end = CALL.len() + call.strip_suffix(')')?.len();
    let args = func_args(expr.get(CALL.len()..end)?, props, several)?;
    let [path] = args.as_slice() else { return None };
    let path = path.replace('\\', "/");
    // Of `/a/b/` it gives `/a/b`.
    let dir = path.strip_prefix('/')?.rsplit_once('/').map_or("", |d| d.0);
    let mut dir = join_norm("", dir)?;
    for _ in 0..above {
        if dir.is_empty() {
            return None;
        }
        dir = dirname(&dir).to_string();
    }
    Some(format!("/{dir}"))
}

/// How deep the `$(...)` in `s` are nested.
fn calls(s: &str) -> usize {
    if !s.contains("$(") {
        return 0;
    }
    let (mut open, mut deep, mut most) = (Vec::new(), 0usize, 0usize);
    let mut last = b' ';
    for &c in s.as_bytes() {
        if c == b'(' {
            open.push(last == b'$');
            deep += usize::from(last == b'$');
            most = most.max(deep);
        } else if c == b')' && open.pop() == Some(true) {
            deep -= 1;
        }
        last = c;
    }
    most
}

/// Where the `)` is that closes the `$(` before `s`.
fn closing(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The arguments of a property function as they are written.
fn split_args(inner: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0usize, None, 0usize);
    for (i, c) in inner.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return None;
    }
    parts.push(&inner[start..]);
    Some(parts)
}

/// Whether the file at `path` is of a kind that is looked at: when it is not
/// there, no such file is.
pub(crate) fn may_be_read(path: &str) -> bool {
    let kinds = [".props", ".targets", ".projitems"];
    ends_with_any(path, &kinds) || is_msbuild_project(path) || is_user_file(path)
}

/// A property function's arguments: quoted strings (with `$(...)` substituted
/// inside) or bare `$(...)` expressions. `None` if any argument stays raw.
fn func_args(
    inner: &str,
    props: &HashMap<String, Prop<'_>>,
    several: &mut bool,
) -> Option<Vec<String>> {
    let parts = split_args(inner)?;
    if parts.len() == 1 && parts[0].trim().is_empty() {
        return Some(Vec::new());
    }
    parts
        .into_iter()
        .map(|a| {
            let a = a.trim();
            let body = match a.chars().next() {
                Some(q @ ('\'' | '"' | '`')) => a.strip_prefix(q)?.strip_suffix(q)?,
                // A bare argument must be one property expression.
                _ if a.starts_with("$(") && a.ends_with(')') => a,
                _ => return None,
            };
            let (v, ok) = interp_into(body, props, several);
            (ok && !v.contains('%')).then_some(v)
        })
        .collect()
}

/// An item's metadata, as attribute or child element.
/// The properties that the files of the SDK set, one in a line. After the name
/// stands `!` when the SDK may give it another value than the project did, or
/// the build engine, an inner build or the command line may; and `@` when the
/// value is the path of a file that the SDK imports. With no mark the SDK has
/// a default for it, so one that no file here sets is not empty.
const SDK_PROPERTIES: &str = include_str!("msbuild_sdk_properties.txt");

/// What the SDK does with a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfSdk {
    Default,
    Sets,
    Imports,
}

fn of_sdk(name: &str) -> Option<OfSdk> {
    static ALL: std::sync::OnceLock<HashMap<&str, OfSdk>> = std::sync::OnceLock::new();
    let all = ALL.get_or_init(|| {
        let one = |l: &'static str| {
            let marks = [('!', OfSdk::Sets), ('@', OfSdk::Imports)];
            let of = marks
                .iter()
                .find_map(|(m, of)| Some((l.strip_suffix(*m)?, *of)));
            of.unwrap_or((l, OfSdk::Default))
        };
        SDK_PROPERTIES.lines().map(one).collect()
    });
    all.get(name).copied()
}

/// Whether one build of a project has another value for the property than the
/// next, whatever a file gives as its default.
fn varies(name: &str) -> bool {
    matches!(
        name,
        "configuration" | "platform" | "runtimeidentifier" | "ci" | "tf_build" | "github_actions"
    )
}

/// Whether the environment gives the property a value.
fn of_environment(name: &str) -> bool {
    matches!(name, "home" | "path" | "user" | "username" | "temp" | "tmp")
}

/// A property's value for a condition: `None` when it cannot be known
/// statically (see [`SDK_PROPERTIES`], `MSBuild*`, an unevaluated
/// value, or a name no read file ever sets, which the SDK, a package or the
/// environment may set). A property some read file sets but this
/// project's evaluation never reached is empty, as in MSBuild, unless it is
/// `blind`: an import that was not followed may lead to that file. So is a
/// name that the toolset sets only later: once it does, `props` has it.
fn cond_prop(
    props: &HashMap<String, Prop<'_>>,
    defined: &HashSet<String>,
    blind: bool,
    name: &str,
) -> Option<String> {
    let n = name.to_ascii_lowercase();
    if of_environment(&n) {
        return None;
    }
    // The project's own name is fixed by its file; other `MSBuild*`
    // properties depend on the file being evaluated or the engine.
    if n == "msbuildprojectname" {
        return props.get(&n).map(|p| p.value.clone());
    }
    let sdk = of_sdk(&n);
    if n.starts_with("msbuild") || varies(&n) || sdk == Some(OfSdk::Sets) {
        return None;
    }
    match props.get(&n) {
        Some(p) if p.unresolved || p.uncertain => None,
        Some(p) => Some(p.value.clone()),
        None if blind => None,
        None if matches!(n.as_str(), "assemblyname" | "rootnamespace" | "targetname") => {
            Some(String::new())
        }
        None if sdk.is_some() => None,
        None if defined.contains(&n) => Some(String::new()),
        None => None,
    }
}

/// Whether an import by `path` leads to a file of the toolset, which sets no
/// property of the repository.
fn is_toolset(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    crate::facts::manifests::TOOLSET
        .iter()
        .any(|t| path.starts_with(t))
}

/// The items (by lowercased name) that name a package or a project.
fn is_reference(kind: &str) -> bool {
    matches!(
        kind,
        "packagereference"
            | "projectreference"
            | "packageversion"
            | "globalpackagereference"
            | "packagedownload"
            | "dotnetclitoolreference"
    )
}

/// An item's metadata, as attribute or child element.
fn item_meta<'d>(doc: &'d xml_lite::Doc, it: &'d xml_lite::Elem, name: &str) -> Option<&'d str> {
    it.attr(name).or_else(|| {
        doc.children(it)
            .find(|c| c.name == name)
            .map(|c| c.text.trim())
    })
}

impl<'f> Eval<'f> {
    /// Change the items as every later `Update` says, and take away those that
    /// a later `Remove` names: the global references, or all the others.
    fn settle(&mut self, globals: bool) {
        // By kind and id: the place of the last one, and of the last one that
        // is not certain.
        let mut removed: HashMap<(&str, String), [usize; 2]> = HashMap::new();
        // The builds in which one of the latter may count.
        let mut taken: HashMap<(&str, &str), u16> = HashMap::new();
        for r in &self.removals {
            step(1);
            for id in &r.ids {
                step(1);
                let last = removed.entry((r.kind.as_str(), id.clone())).or_default();
                let last = &mut last[usize::from(!r.certain)];
                *last = r.seq.max(*last);
                if !r.certain {
                    *taken.entry((r.kind.as_str(), id)).or_default() |= r.on;
                }
            }
        }
        let of_globals = [("globalpackagereference", &mut self.global_refs)];
        let of_all = [
            ("packagereference", &mut self.package_refs),
            ("projectreference", &mut self.project_refs),
            ("packagedownload", &mut self.tools),
            ("dotnetclitoolreference", &mut self.cli_tools),
        ];
        let all = match globals {
            true => of_globals.into_iter().collect::<Vec<_>>(),
            false => of_all.into_iter().collect(),
        };
        for (kind, items) in all {
            let last = |id: &str| removed.get(&(kind, id.to_string())).copied();
            let all = last(ALL).unwrap_or_default();
            let blanket = self.blankets.get(kind).copied().unwrap_or_default();
            items.retain_mut(|it| {
                step(1);
                let id = key_of(kind, &self.dir, &it.include);
                let [gone, perhaps] = last(&id).unwrap_or_default();
                it.open |= perhaps.max(all[1]).max(blanket.open) > it.seq;
                if blanket.open > it.seq {
                    it.on = 0;
                }
                for (last, id) in [(perhaps, id.as_str()), (all[1], ALL)] {
                    if last > it.seq {
                        it.on &= !taken.get(&(kind, id)).copied().unwrap_or(0);
                    }
                }
                it.conditional |= it.open || blanket.assets > it.seq;
                gone.max(all[0]) <= it.seq
            });
            for it in items.iter_mut().rev() {
                step(1);
                let key = (kind.to_string(), key_of(kind, &self.dir, &it.include));
                if let Some(u) = self.updates.get_mut(&key) {
                    u.apply(it);
                }
                if blanket.version > it.seq {
                    for of in [&mut it.version, &mut it.version_override] {
                        if of.is_empty() {
                            of.push(String::new());
                        }
                        assign(of, vec![MORE.into()], false);
                    }
                }
            }
        }
    }

    /// No item is certain.
    fn open_all(&mut self) {
        let packages = self.package_refs.iter_mut().chain(&mut self.project_refs);
        for it in packages.chain(&mut self.tools).chain(&mut self.cli_tools) {
            it.open = true;
            it.on = 0;
            it.conditional = true;
        }
    }

    /// What the later items make of the central versions.
    fn settle_versions(&mut self) {
        let blanket = self.blankets.get("packageversion").copied();
        let last = blanket.unwrap_or_default();
        for it in self.package_versions.values_mut() {
            it.open |= last.open > it.seq;
            if last.version > it.seq {
                assign(&mut it.version, vec![MORE.into()], false);
            }
        }
    }

    /// The condition of `elem` in `file` against the current properties;
    /// `Some(true)` without one. `own` is the property that the element sets:
    /// what the repository gave it so far is known, also for one that the SDK
    /// or the command line may set (`'$(Version)' == ''`).
    fn decide(
        &self,
        cx: &NetCx<'_>,
        file: &str,
        elem: &xml_lite::Elem,
        own: Option<&str>,
    ) -> Option<bool> {
        self.decide_for(cx, file, elem, own, None)
    }

    /// The same in the build for the framework `target`.
    fn decide_for(
        &self,
        cx: &NetCx<'_>,
        file: &str,
        elem: &xml_lite::Elem,
        own: Option<&str>,
        target: Option<&str>,
    ) -> Option<bool> {
        let Some(cond) = elem.attr("condition") else {
            return Some(true);
        };
        if cond.trim().is_empty() {
            return Some(true);
        }
        if !cx.spend_text(cond.len()) {
            return None;
        }
        let value = |name: &str| {
            if target.is_some() && name.eq_ignore_ascii_case("targetframework") {
                return target.map(str::to_string);
            }
            if own.is_some_and(|own| own.eq_ignore_ascii_case(name)) {
                let name = name.to_ascii_lowercase();
                return match self.props.get(&name) {
                    // An import that was not followed may have set it.
                    None if self.blind => None,
                    // So may the SDK have, once it was passed.
                    None if self.named && of_sdk(&name) == Some(OfSdk::Default) => None,
                    None => Some(String::new()),
                    Some(p) if p.unresolved || p.uncertain => None,
                    Some(p) => Some(p.value.clone()),
                };
            }
            if name.eq_ignore_ascii_case("targetframework") {
                return self.framework();
            }
            cond_prop(&self.props, &cx.defined, self.blind, name)
        };
        let prop = |name: &str| value(name).filter(|v| cx.spend_text(v.len()));
        // MSBuild looks from the folder of the file for an import, and from
        // that of the project for all others.
        let base = match elem.name.as_str() {
            "import" | "importgroup" => dirname(file),
            _ => &self.dir,
        };
        // A file that was not read may be there all the same.
        let there = |path: &str| {
            if path.is_empty() {
                return Some(false);
            }
            let odd = path.trim() != path
                || path.ends_with(['/', '\\'])
                || path.contains(['*', '?', ';', '%']);
            let at = join_norm(base, path).filter(|_| !odd)?;
            matches!(cx.there(&at), There::File(_)).then_some(true)
        };
        let exists = |path: &str| {
            // One that starts at the root of the machine.
            if path.starts_with('/') {
                return None;
            }
            let (all, ok) = self.values(cx, path);
            let mut all = all.iter().filter(|_| ok).map(|p| there(p));
            let first = all.next()??;
            all.all(|x| x == Some(first)).then_some(first)
        };
        msbuild_cond::eval(cond, &prop, &exists)
    }

    /// [`interp_all`] with the properties so far. Each value is one that is
    /// paid for.
    fn values(&self, cx: &NetCx<'_>, s: &str) -> (Vec<String>, bool) {
        let (all, ok) = interp_all(&self.without_unset(s), &self.props);
        cx.spend_text(s.len() + all.iter().map(String::len).sum::<usize>());
        (all, ok)
    }

    /// Whether `s` is a property that no file here gives a value, so that it is
    /// empty unless the command line or the environment sets it.
    fn is_unset(&self, s: &str) -> bool {
        let name = s.trim().strip_prefix("$(");
        let Some(name) = name.and_then(|n| n.strip_suffix(')')) else {
            return false;
        };
        let name = name.trim().to_ascii_lowercase();
        let mut chars = name.bytes();
        !self.blind
            && !name.is_empty()
            && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && !self.props.contains_key(&name)
            && of_sdk(&name).is_none()
            && !varies(&name)
            && !of_environment(&name)
            && !name.starts_with("msbuild")
    }

    /// The list `s` with nothing in place of an entry that is a property
    /// without a value (`$(Shared);Left`). Where no entry is left, `s` stays:
    /// somebody has to set the property then.
    fn without_unset<'s>(&self, s: &'s str) -> std::borrow::Cow<'s, str> {
        use std::borrow::Cow;
        if self.blind || !s.contains(';') || !s.contains("$(") {
            return Cow::Borrowed(s);
        }
        let all: Vec<&str> = s.split(';').collect();
        let left: Vec<&str> = all
            .iter()
            .map(|e| if self.is_unset(e) { "" } else { *e })
            .collect();
        match left.iter().all(|e| e.trim().is_empty()) {
            true => Cow::Borrowed(s),
            false => Cow::Owned(left.join(";")),
        }
    }

    /// An import was not followed: see [`Self::blind`].
    fn lose_sight(&mut self) {
        self.blind = true;
        self.framework_open = true;
    }

    /// The value of `TargetFramework` at this place, when the project is built for
    /// one framework and it is known. With a list of them nothing sets it here: see
    /// [`Self::inner`]. What comes after an import that was not followed can be another
    /// one.
    fn framework(&self) -> Option<String> {
        let blank = |p: &Prop<'_>| p.value.trim().is_empty() && p.alts.is_empty();
        let several = self
            .props
            .get("targetframeworks")
            .is_some_and(|p| !blank(p));
        if self.inner.is_some() || several {
            return None;
        }
        match self.props.get("targetframework") {
            Some(p) if p.unresolved || p.uncertain || self.framework_open => None,
            Some(p) => Some(p.value.clone()),
            None if self.one_framework && !self.blind => Some(String::new()),
            None => {
                self.early.set(true);
                None
            }
        }
    }

    fn set_builtin(&mut self, name: &str, value: String) {
        self.props.insert(
            name.to_string(),
            Prop {
                value,
                file: None,
                line: 0,
                unresolved: false,
                uncertain: false,
                alts: Vec::new(),
            },
        );
    }

    /// Give `AssemblyName` the default `stem` where it has no value. An SDK
    /// does the same for `RootNamespace`.
    fn default_name(&mut self, stem: &str, of_sdk: bool) {
        self.named = true;
        if of_sdk && !self.props.contains_key("rootnamespace") {
            self.set_builtin("rootnamespace", stem.to_string());
        }
        match self.props.get_mut("assemblyname") {
            Some(p) => {
                for v in std::iter::once(&mut p.value).chain(&mut p.alts) {
                    if v.trim().is_empty() {
                        *v = stem.to_string();
                    }
                }
            }
            None => self.set_builtin("assemblyname", stem.to_string()),
        }
    }

    /// Set the property `name` to `values`, for certain or perhaps.
    fn set(
        &mut self,
        f: &'f SourceFile,
        name: &str,
        line: u32,
        mut values: Vec<String>,
        certain: bool,
    ) {
        self.late |= self.finished && sdk_packages::counts_early(name);
        if varies(name) || values.iter().any(|v| v.len() > MAX_VALUE) {
            values = vec![format!("$({name})")];
        }
        if certain && name == "targetframework" {
            self.framework_open = false;
        }
        if certain && values.len() == 1 {
            let value = values.remove(0);
            let prop = Prop {
                unresolved: value.contains("$("),
                uncertain: false,
                value,
                file: Some(f),
                line,
                alts: Vec::new(),
            };
            self.props.insert(name.to_string(), prop);
            return;
        }
        let mut all = Vec::new();
        let old = self.props.get(name);
        if !certain {
            // It keeps what it had, or stays without a value.
            match old {
                Some(p) => {
                    all.push(p.value.clone());
                    all.extend(p.alts.iter().cloned());
                }
                None => all.extend(values.first().cloned()),
            }
        }
        assign(&mut all, values, false);
        if !certain && old.is_none() {
            assign(&mut all, vec![String::new()], false);
        }
        if all.len() > MAX_NAMES {
            all = vec![format!("$({name})")];
        }
        let from = old.filter(|_| !certain);
        let (file, line) = from.map_or((Some(f), line), |p| (p.file, p.line));
        let value = all.remove(0);
        let prop = Prop {
            unresolved: value.contains("$("),
            uncertain: !all.is_empty(),
            value,
            file,
            line,
            alts: all,
        };
        self.props.insert(name.to_string(), prop);
    }

    fn prop(&self, name: &str) -> Option<&Prop<'f>> {
        self.props.get(name).filter(|p| !p.value.trim().is_empty())
    }

    /// The files that the toolset imports by the property `name`, and whether
    /// they are certain: the nearest `file` unless the repository sets it.
    fn path_of(
        &mut self,
        cx: &NetCx<'f>,
        project: &'f SourceFile,
        name: &str,
        file: Option<&str>,
        out: &mut Out<'_>,
    ) -> (Vec<String>, bool) {
        let mut found = Vec::new();
        let given = self.prop(name).cloned();
        let mut all: Vec<&str> = Vec::new();
        match &given {
            None => all.push(""),
            Some(p) => {
                all.push(&p.value);
                all.extend(p.alts.iter().map(String::as_str));
            }
        }
        let mut sure = all.len() == 1;
        let from = given.as_ref().and_then(|p| Some((p.file?, p.line)));
        let at = from.map_or_else(|| project.at(None), |(f, line)| f.at(Some(line)));
        for v in all {
            if v.trim().is_empty() {
                match file.map_or(There::Nothing, |f| cx.find_up(dirname(&project.path), f)) {
                    There::File(p) => found.push(p),
                    There::OtherCase(p) => {
                        found.push(p);
                        sure = false;
                    }
                    There::Away => {
                        self.lose_sight();
                        let code = DiagCode::UnevaluatedExpression;
                        out.info(project.at(None), code, not_in_full::IMPORT);
                    }
                    There::Nothing => {}
                }
                continue;
            }
            let here = self.imported(cx, &project.path, v);
            found.extend(here.files);
            sure &= here.sure;
            if let Some(gap) = here.gap {
                self.lose_sight();
                out.info(at.clone(), DiagCode::UnevaluatedExpression, gap.msg);
            }
        }
        (found, sure)
    }

    /// Whether the switch `name` is `true`, as MSBuild compares it; `unset`
    /// where it has no value, and `None` when it is not known.
    fn switch(&self, name: &str, unset: Option<bool>) -> Option<bool> {
        let Some(p) = self.props.get(name) else {
            return unset;
        };
        if p.unresolved {
            return None;
        }
        let on = |v: &String| match v.trim().is_empty() {
            true => unset,
            false => Some(msbuild_cond::is_true(v)),
        };
        let first = on(&p.value);
        p.alts.iter().all(|v| on(v) == first).then_some(first)?
    }

    /// What the SDK imports before the project: the shared files with the
    /// properties and with the central versions.
    fn start<'d>(
        &mut self,
        cx: &'d NetCx<'f>,
        unsure: bool,
        groups: &mut Vec<Group<'d, 'f>>,
        out: &mut Out<'_>,
    ) {
        let Some(f) = self.project else { return };
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        const PROPS: &str = "Directory.Build.props";
        self.set_builtin("_directorybuildpropsfile", PROPS.into());
        let on = self.switch("importdirectorybuildprops", Some(true));
        if on != Some(false) {
            let (paths, sure) = self.path_of(cx, f, "directorybuildpropspath", Some(PROPS), out);
            for p in &paths {
                self.set_builtin("_directorybuildpropsbasepath", format!("/{}", dirname(p)));
                self.set_builtin("directorybuildpropspath", format!("/{p}"));
                let unsure = unsure || on.is_none() || !sure;
                self.eval_file(cx, p, 1, unsure, groups, out);
            }
        }
        let on = self.switch("importdirectorypackagesprops", Some(true));
        self.packages_file = Some(false);
        if on != Some(false) {
            const PACKAGES: Option<&str> = Some("Directory.Packages.props");
            let (paths, sure) = self.path_of(cx, f, "directorypackagespropspath", PACKAGES, out);
            let unsure = unsure || on.is_none() || !sure;
            for p in &paths {
                self.eval_file(cx, p, 1, unsure, groups, out);
            }
            // The SDK asks the same once more after it.
            let on = self.switch("importdirectorypackagesprops", Some(true));
            self.packages_file = match on.filter(|_| !unsure) {
                _ if paths.is_empty() => Some(false),
                on => on,
            };
        }
        self.extensions(cx, f, ".props", groups, out);
        if self.form != Form::Old {
            self.default_name(stem_of(&f.path), true);
            self.start_fsharp(f, unsure);
        }
        self.sdk_at = Some(groups.len());
    }

    /// The files in `obj` that the toolset imports by the name of the
    /// project (`obj/App.csproj.x.props`). A restore does not import them, so
    /// they never count for certain, and it writes its own (`*.nuget.g.*`).
    fn extensions<'d>(
        &mut self,
        cx: &'d NetCx<'f>,
        f: &'f SourceFile,
        end: &str,
        groups: &mut Vec<Group<'d, 'f>>,
        out: &mut Out<'_>,
    ) {
        let names = ["msbuildprojectextensionspath", "baseintermediateoutputpath"];
        let set = names.iter().find_map(|n| self.prop(n));
        let dir = match set {
            None => Some("obj".to_string()),
            // The place of the build's own files, mostly outside of the tree.
            Some(p) => (!p.unresolved && p.alts.is_empty()).then(|| p.value.clone()),
        };
        let Some(dir) = dir.and_then(|d| join_norm(&self.dir, &d)) else {
            return;
        };
        let start = format!("{}.", basename(&f.path).to_ascii_lowercase());
        for p in cx.dirs.get(&dir).into_iter().flatten() {
            cx.spend(1);
            let name = basename(p).to_ascii_lowercase();
            if name.starts_with(&start) && name.ends_with(end) && !name.contains(".nuget.g.") {
                self.eval_file(cx, p, 1, true, groups, out);
            }
        }
    }

    /// F#: the switches for the packages that the SDK adds have their default,
    /// which depends on what was read so far.
    fn start_fsharp(&mut self, f: &SourceFile, unsure: bool) {
        if !ends_with_any(&f.path, &[".fsproj"]) {
            return;
        }
        self.fsharp = Some(!unsure);
        let unset = (!self.blind).then_some(false);
        let central = self.switch("managepackageversionscentrally", unset);
        for name in [NO_FSHARP_CORE, NO_VALUE_TUPLE] {
            if central == Some(false) || self.prop(name).is_some() {
                continue;
            }
            self.set_builtin(name, "true".into());
            if let (None, Some(p)) = (central, self.props.get_mut(name)) {
                p.uncertain = true;
                p.alts.push(String::new());
            }
        }
    }

    /// The package references that the SDK adds to an F# project. They stand
    /// before those of the project, which can change them.
    fn take_fsharp(&mut self, cx: &NetCx<'f>) {
        let Some(sure) = self.fsharp else { return };
        // What was not followed can switch them off, or be another SDK.
        let sure = sure && !self.blind;
        let unset = sure.then_some(false);
        if let off @ (None | Some(false)) = self.switch(NO_FSHARP_CORE, unset) {
            let version = self.prop("fsharpcoreimplicitpackageversion");
            let version = version.map(|p| self.values(cx, &p.value).0);
            let sure = sure && off.is_some();
            self.add_of_sdk("FSharp.Core", version.unwrap_or_default(), sure);
        }
        if self.without_tuples(cx) && self.switch(NO_VALUE_TUPLE, unset) != Some(true) {
            // Only the build for that framework has it.
            self.add_of_sdk("System.ValueTuple", Vec::new(), false);
        }
    }

    /// A package reference that the SDK adds.
    fn add_of_sdk(&mut self, name: &str, version: Vec<String>, sure: bool) {
        let Some(file) = self.project else { return };
        self.package_refs.push(Item {
            include: name.into(),
            version,
            version_override: Vec::new(),
            analyzer: false,
            assets: Default::default(),
            file,
            line: 0,
            seq: self.seq,
            conditional: !sure,
            open: !sure,
            assets_open: false,
            global: false,
            of_sdk: true,
            baseline: false,
            implicit: false,
            on: u16::MAX,
        });
    }

    /// Of a package that the SDK adds and the project names once more, NuGet
    /// takes one of the two.
    fn note_twice(&mut self) {
        let ids: Vec<String> = self
            .package_refs
            .iter()
            .filter(|it| it.of_sdk)
            .map(|it| it.include.clone())
            .collect();
        for id in ids {
            let own = |it: &Item<'_>| !it.of_sdk && it.include.eq_ignore_ascii_case(&id);
            if self.package_refs.iter().any(|it| own(it) && !it.open) {
                self.package_refs
                    .retain(|it| !it.implicit || !it.include.eq_ignore_ascii_case(&id));
            }
            let same = |it: &&mut Item<'_>| it.include.eq_ignore_ascii_case(&id);
            let all: Vec<&mut Item<'_>> = self.package_refs.iter_mut().filter(same).collect();
            if all.len() > 1 {
                for it in all {
                    it.open = true;
                    it.conditional = true;
                }
            }
        }
    }

    /// The packages that an SDK adds for some frameworks, where that of the
    /// project is not known: one that the project changes has a row.
    fn take_changed(&mut self, cx: &NetCx<'f>) {
        if self.form == Form::Old || !self.without_target(cx) {
            return;
        }
        for name in ["NETStandard.Library", "Microsoft.NETCore.App"] {
            let id = name.to_ascii_lowercase();
            let key = ("packagereference".to_string(), id);
            let sets = |u: &Updates| u.before.iter().any(|u| !u.version.0.is_empty());
            let has = |it: &Item<'_>| it.include.eq_ignore_ascii_case(name);
            if self.updates.get(&key).is_some_and(sets) && !self.package_refs.iter().any(has) {
                self.add_implicit(name, Vec::new(), false, false);
                if let Some(it) = self.package_refs.last_mut() {
                    it.seq = 0;
                }
            }
        }
    }

    /// What the SDK does after the project: NuGet's own items, and the import
    /// of `Directory.Build.targets`.
    fn finish<'d>(
        &mut self,
        cx: &'d NetCx<'f>,
        unsure: bool,
        groups: &mut Vec<Group<'d, 'f>>,
        out: &mut Out<'_>,
    ) {
        let Some(f) = self.project else { return };
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        if !self.named {
            self.default_name(stem_of(&f.path), false);
        }
        match cx.there(&format!("{}.user", f.path)) {
            There::File(p) => self.eval_file(cx, &p, 1, unsure, groups, out),
            There::OtherCase(p) => self.eval_file(cx, &p, 1, true, groups, out),
            There::Away => {
                self.lose_sight();
                let code = DiagCode::UnevaluatedExpression;
                out.info(f.at(None), code, not_in_full::IMPORT);
            }
            There::Nothing => {}
        }
        self.extensions(cx, f, ".targets", groups, out);
        if !self.props.contains_key("targetname") {
            let name = self.props.get("assemblyname").cloned();
            self.props
                .extend(name.map(|p| ("targetname".to_string(), p)));
        }
        const FILE: &str = "_directorybuildtargetsfile";
        if !self.props.contains_key(FILE) {
            self.set_builtin(FILE, "Directory.Build.targets".into());
        }
        self.globals_at = groups.len();
        let on = self.switch("importdirectorybuildtargets", Some(true));
        if on == Some(false) {
            return;
        }
        let named = self.props.get(FILE).filter(|p| !p.unresolved);
        let name = named.map(|p| p.value.clone());
        let place = "directorybuildtargetspath";
        let (paths, sure) = self.path_of(cx, f, place, name.as_deref(), out);
        for p in &paths {
            self.set_builtin("_directorybuildtargetsbasepath", format!("/{}", dirname(p)));
            self.set_builtin("directorybuildtargetspath", format!("/{p}"));
            let unsure = unsure || on.is_none() || !sure;
            self.eval_file(cx, p, 1, unsure, groups, out);
        }
    }

    /// Whether NuGet takes the versions from `PackageVersion` items: `None`
    /// when that is not known.
    fn central(&self) -> Option<bool> {
        // A file that was not followed may set it.
        let unset = (!self.blind).then_some(false);
        let on = self.switch("managepackageversionscentrally", unset);
        match (on, self.packages_file) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    }

    /// The versions of the package reference `r`.
    fn versions(&self, r: &Item<'f>) -> Versions {
        let own = |all: &[String]| all.iter().any(|v| !v.is_empty());
        // In place of an empty value the next one counts.
        let or = |first: &[String], next: &[String]| {
            let mut all = Vec::new();
            for v in first {
                let next = if v.is_empty() { next } else { &[][..] };
                let v = std::slice::from_ref(v);
                assign(
                    &mut all,
                    if next.is_empty() { v } else { next }.to_vec(),
                    false,
                );
            }
            if first.is_empty() { next.to_vec() } else { all }
        };
        if r.of_sdk && !own(&r.version) && !own(&r.version_override) {
            return Versions {
                all: Vec::new(),
                central: false,
                sure: !r.open,
            };
        }
        let of_center = self.package_versions.get(&r.include.to_ascii_lowercase());
        let central = of_center.map_or(&[][..], |pv| &pv.version);
        let (over, given) = (&r.version_override, &r.version);
        let mut sure = !r.open;
        let all = match self.central() {
            Some(true) => {
                let all = or(over, &or(given, central));
                let settled = |all: &[String]| own(all) && !all.iter().any(String::is_empty);
                sure &= settled(over) || settled(given) || !of_center.is_some_and(|pv| pv.open);
                all
            }
            Some(false) if own(given) => given.clone(),
            // NuGet uses neither of them then, as far as this is known.
            state => {
                let mut all = or(over, &or(given, central));
                if state.is_none() && own(given) {
                    assign(&mut all, given.clone(), false);
                }
                sure &= !own(over) && !own(central);
                all
            }
        };
        sure &= all.len() < 2;
        Versions {
            all,
            central: !own(over) && !own(given),
            sure,
        }
    }

    /// Walk the file at `path`; `unsure` when its import is not decided.
    fn eval_file<'d>(
        &mut self,
        cx: &'d NetCx<'f>,
        path: &str,
        depth: usize,
        unsure: bool,
        groups: &mut Vec<Group<'d, 'f>>,
        out: &mut Out<'_>,
    ) {
        let Some((f, doc)) = cx.docs.get(path) else {
            self.lose_sight();
            out.carry(path, true);
            return;
        };
        let f: &'f SourceFile = f;
        let last = self.visited.entry(path.to_string()).or_default();
        if last.certain || last.open || last.times > MAX_VISITS {
            return;
        }
        last.times += 1;
        last.certain = !unsure;
        // After one that may have applied, this one may be left out.
        let unsure = unsure || last.times > 1;
        if last.times > MAX_VISITS {
            self.lose_sight();
            out.info(
                f.at(None),
                DiagCode::UnevaluatedExpression,
                not_in_full::IMPORT,
            );
            return;
        }
        if depth > out.limits.max_indirection {
            out.warn(
                f.at(None),
                DiagCode::DepthCap,
                format!(
                    "MSBuild import chain deeper than {}",
                    out.limits.max_indirection
                ),
            );
            return;
        }
        let Some(root) = doc.root().filter(|_| cx.spend(1)) else {
            return;
        };
        for s in root.attr("sdk").unwrap_or("").split(';') {
            self.sdk(f, root, s, None, unsure, out);
        }
        let from = self.at(Some(path));
        let open = |ev: &mut Self, open| {
            if let Some(v) = ev.visited.get_mut(path) {
                v.open = open;
            }
        };
        open(self, true);
        self.walk(cx, f, doc, root, unsure, depth, groups, out);
        open(self, false);
        self.at(from.as_deref());
    }

    /// Set the properties that name the file which is evaluated; gives the one
    /// before.
    fn at(&mut self, path: Option<&str>) -> Option<String> {
        let last = std::mem::replace(&mut self.here, path.map(str::to_string));
        if last == self.here {
            return last;
        }
        let name = path.map_or("", basename);
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        for (prop, value) in [
            (
                "msbuildthisfiledirectory",
                path.map(|p| format!("/{}/", dirname(p))),
            ),
            ("msbuildthisfile", path.map(|_| name.to_string())),
            ("msbuildthisfilename", path.map(|_| stem.to_string())),
            ("msbuildthisfileextension", path.map(|_| format!(".{ext}"))),
            ("msbuildthisfilefullpath", path.map(|p| format!("/{p}"))),
        ] {
            match value {
                Some(v) => self.set_builtin(prop, v),
                None => {
                    self.props.remove(prop);
                }
            }
        }
        last
    }

    /// The properties and imports of `elem`, in order; its item groups are
    /// kept in `groups`. `unsure` when it is under a condition that is not
    /// decided.
    #[allow(clippy::too_many_arguments)]
    fn walk<'d>(
        &mut self,
        cx: &'d NetCx<'f>,
        f: &'f SourceFile,
        doc: &'d xml_lite::Doc,
        elem: &'d xml_lite::Elem,
        unsure: bool,
        depth: usize,
        groups: &mut Vec<Group<'d, 'f>>,
        out: &mut Out<'_>,
    ) {
        for child in doc.children(elem) {
            if !cx.spend(1) {
                return;
            }
            match child.name.as_str() {
                "propertygroup" => {
                    let group = self.decide(cx, &f.path, child, None);
                    if group == Some(false) {
                        continue;
                    }
                    for p in doc.children(child).take_while(|_| cx.spend(1)) {
                        if self.inner.is_some() && p.name == "targetframework" {
                            continue;
                        }
                        // Properties are evaluated in order, so a property's
                        // own condition is decided against the table so far.
                        let own = self.decide(cx, &f.path, p, Some(&p.name));
                        if own == Some(false) {
                            continue;
                        }
                        let certain = !unsure && group == Some(true) && own == Some(true);
                        // Space alone is no value; beside one it is a part.
                        let blank = p.text.trim().is_empty();
                        let text = if blank { "" } else { p.text.as_str() };
                        let (values, _) = match p.children.is_empty() {
                            true => match self.path_above(cx, &f.path, text) {
                                Some(path) => (vec![path], true),
                                None => self.values(cx, text),
                            },
                            // The elements in it are its value.
                            false => (vec![format!("$({})", p.name)], false),
                        };
                        self.name_value(&p.name, p.text.trim(), &values, certain);
                        self.set(f, &p.name, p.line, values, certain);
                    }
                }
                "itemgroup" => groups.push(Group {
                    file: f,
                    doc,
                    elem: child,
                    unsure,
                    on: match unsure {
                        true => self.on.clone().unwrap_or_default(),
                        false => Vec::new(),
                    },
                }),
                "sdk" => {
                    let name = child.attr("name").unwrap_or("");
                    self.sdk(f, child, name, child.attr("version"), unsure, out);
                }
                "import" => {
                    let mut decided = self.decide(cx, &f.path, child, None);
                    if decided == Some(false) {
                        continue;
                    }
                    let proj = child.attr("project").unwrap_or("");
                    let sdk = child.attr("sdk").filter(|s| !s.trim().is_empty());
                    // The condition on a file of the toolset is that it exists.
                    let perhaps = unsure || (sdk.is_some() && decided.is_none());
                    let around = self.on.clone();
                    if decided.is_none() {
                        self.on = Some(self.holds_on(cx, &f.path, child));
                    }
                    match toolset_file(proj, sdk) {
                        Some(_) if sdk.is_some() && self.form != Form::Imports => {
                            // The shared files were read before all others.
                            self.lose_sight();
                            let code = DiagCode::UnevaluatedExpression;
                            out.info(f.at(Some(child.line)), code, not_in_full::IMPORT);
                        }
                        Some(ToolsetFile::Props) => self.start(cx, perhaps, groups, out),
                        Some(ToolsetFile::Targets) => {
                            if sdk.is_none() {
                                // It imports the other one when it is missing.
                                self.start(cx, perhaps, groups, out);
                            }
                            self.finish(cx, perhaps, groups, out);
                        }
                        None => {}
                    }
                    self.on = around;
                    if let Some(s) = sdk {
                        let unsure = unsure || decided.is_none();
                        self.sdk(f, child, s, child.attr("version"), unsure, out);
                        continue;
                    }
                    if child.attr("project").is_none() {
                        continue;
                    }
                    let found = match proj.trim_start().starts_with('/') {
                        // It starts at the root of the machine.
                        true => Imported::unknown(format!("import {proj:?}{OUTSIDE}")),
                        false => self.imported(cx, &f.path, proj),
                    };
                    let known = found.gap.as_ref().is_none_or(|g| !g.open);
                    // `'$([MSBuild]::GetPathOfFileAbove(...))' != ''` of the
                    // path itself, which is known.
                    let condition = child.attr("condition").unwrap_or("");
                    let itself = |c: &str| {
                        c.trim()
                            .strip_prefix('\'')
                            .and_then(|c| c.strip_prefix(proj)?.strip_prefix('\''))
                            .is_some_and(|c| c.replace(' ', "") == "!=''")
                    };
                    if decided.is_none() && known && itself(condition) {
                        decided = Some(true);
                    }
                    let guarded = unsure || decided.is_none();
                    let around = self.on.clone();
                    if !found.sure {
                        self.on = Some(Vec::new());
                    } else if decided.is_none() {
                        self.on = Some(self.holds_on(cx, &f.path, child));
                    }
                    for p in &found.files {
                        let unsure = guarded || !found.sure;
                        self.eval_file(cx, p, depth + 1, unsure, groups, out);
                    }
                    self.on = around;
                    let Some(gap) = found.gap else { continue };
                    let computed = gap.msg.ends_with(NEEDS_EVALUATION);
                    let asks = condition.to_ascii_lowercase().contains("exists(");
                    let msg = match guarded {
                        false => gap.msg,
                        // It is known that the repository does not have it,
                        // so the condition is there for another build.
                        true if !gap.open => continue,
                        true if computed => format!("conditional {}; not imported", gap.msg),
                        // Beside the repository there is nothing of it.
                        true if asks && gap.msg.ends_with(OUTSIDE) => continue,
                        true => not_in_full::IMPORT.into(),
                    };
                    if !is_toolset(proj) && gap.open {
                        self.lose_sight();
                    }
                    out.info(f.at(Some(child.line)), DiagCode::UnevaluatedExpression, msg);
                }
                "itemdefinitiongroup" => {
                    if self.decide(cx, &f.path, child, None) == Some(false) {
                        continue;
                    }
                    for of in doc.children(child).filter(|c| is_reference(&c.name)) {
                        let mut set = ["version", "versionoverride"].iter();
                        if set.any(|n| item_meta(doc, of, n).is_some()) {
                            self.defaults.insert(of.name.clone());
                        }
                    }
                }
                "choose" => {
                    // The first branch whose condition holds applies.
                    let mut open = unsure;
                    let around = self.on.clone();
                    // The frameworks for which none of those before may.
                    let mut left = around.clone().unwrap_or_else(|| self.frameworks());
                    for branch in doc.children(child) {
                        let holds = match branch.name.as_str() {
                            "when" => self.decide(cx, &f.path, branch, None),
                            "otherwise" => Some(true),
                            _ => continue,
                        };
                        if holds == Some(false) {
                            continue;
                        }
                        open |= holds.is_none();
                        let of = |t: &String| match branch.name.as_str() {
                            "when" => self.decide_for(cx, &f.path, branch, None, Some(t)),
                            _ => Some(true),
                        };
                        let of: Vec<(String, Option<bool>)> =
                            left.drain(..).map(|t| (t.clone(), of(&t))).collect();
                        let some = |is| of.iter().filter(move |t| t.1 == is).map(|t| t.0.clone());
                        left = some(Some(false)).collect();
                        self.on = Some(some(Some(true)).collect());
                        self.walk(cx, f, doc, branch, open, depth, groups, out);
                        if holds == Some(true) {
                            break;
                        }
                    }
                    self.on = around;
                }
                "importgroup" => {
                    let decided = self.decide(cx, &f.path, child, None);
                    if decided != Some(false) {
                        let around = self.on.clone();
                        if decided.is_none() {
                            self.on = Some(self.holds_on(cx, &f.path, child));
                        }
                        let unsure = unsure || decided.is_none();
                        self.walk(cx, f, doc, child, unsure, depth, groups, out);
                        self.on = around;
                    }
                }
                // The items of a target are made when it runs, if it does. One
                // that only takes away leaves what is declared.
                "target" => {
                    let makes = |it: &&xml_lite::Elem| {
                        cx.spend(1);
                        let sets = |n| item_meta(doc, it, n).is_some();
                        match it.name.as_str() {
                            // What a task gives.
                            "output" => {
                                let of = it.attr("itemname").unwrap_or("").to_ascii_lowercase();
                                of.contains(['$', '@']) || is_reference(&of)
                            }
                            kind if !is_reference(kind) || it.attr("remove").is_some() => false,
                            // A reference without a central version says so.
                            "packageversion" => it.attr("update").is_some() && sets("version"),
                            _ => {
                                it.attr("include").is_some()
                                    || sets("version")
                                    || sets("versionoverride")
                            }
                        }
                    };
                    let inside = || doc.children(child).flat_map(|g| doc.children(g));
                    for it in inside().take_while(|_| cx.spend(1)) {
                        self.known.take(doc, it);
                    }
                    if let Some(it) = inside().find(makes) {
                        out.info(
                            f.at(Some(it.line)),
                            DiagCode::UnevaluatedExpression,
                            not_in_full::SECTION,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    /// Keep what the property `name` can be, when it is one that names the
    /// package. `certain` is whether its condition holds for certain.
    fn name_value(&mut self, name: &str, raw: &str, values: &[String], certain: bool) {
        let package = name == "packageid";
        if !package && name != "assemblyname" {
            return;
        }
        let values = if package && !self.named && raw.eq_ignore_ascii_case("$(assemblyname)") {
            // Not set yet, it is empty here: the package then has the
            // assembly name of the end, as with no `PackageId`.
            self.assembly_name.with_default().map(Into::into).collect()
        } else {
            values.iter().map(|v| v.trim().to_string()).collect()
        };
        let of = match package {
            true => &mut self.package_id,
            false => &mut self.assembly_name,
        };
        of.assign(values, certain);
    }

    /// The names that the package of the project `stem` can have.
    fn package_names(&self, stem: &str) -> BTreeSet<String> {
        let assembly = || {
            let all = self.assembly_name.with_default();
            all.map(|v| known_of(if v.is_empty() { stem } else { v }))
        };
        let mut out = BTreeSet::new();
        for v in self.package_id.with_default() {
            if v.is_empty() {
                out.extend(assembly());
            } else {
                out.insert(known_of(v));
            }
        }
        if out.len() > MAX_NAMES {
            return BTreeSet::from([computed_name::ANY.to_string()]);
        }
        out
    }

    /// Keep the project SDK `raw` (`Name` or `Name/1.0.0`) when it is a
    /// package. Without a version, one of the names below comes with the
    /// toolset; for any other, `global.json` has it.
    fn sdk(
        &mut self,
        f: &'f SourceFile,
        at: &xml_lite::Elem,
        raw: &str,
        version: Option<&str>,
        conditional: bool,
        out: &mut Out<'_>,
    ) {
        let (name, inline) = match raw.trim().split_once('/') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            // It stands for a folder there.
            None => (raw.trim().trim_end_matches('\\'), None),
        };
        let version = inline.or(version);
        let shipped = SHIPPED.iter().any(|s| s.eq_ignore_ascii_case(name));
        if name.is_empty() || (shipped && version.is_none()) {
            return;
        }
        // Its files are in the package. They can set any property, and add
        // packages.
        if !shipped {
            self.lose_sight();
        }
        if name.eq_ignore_ascii_case("MSTest.Sdk") {
            let version = version.map(|v| interp_all(v, &self.props).0);
            self.mstest = Some((version.unwrap_or_default(), !conditional));
        }
        if !shipped && sdk_packages::may_add(name) {
            let code = DiagCode::UnevaluatedExpression;
            out.info(f.at(Some(at.line)), code, not_in_full::OF_SDK);
        }
        self.seq += 1;
        self.tools.push(Item {
            include: interp(name, &self.props).0,
            version: version.map_or_else(Vec::new, |v| interp_all(v, &self.props).0),
            version_override: Vec::new(),
            analyzer: false,
            assets: Default::default(),
            file: f,
            line: at.line,
            seq: self.seq,
            conditional,
            open: conditional,
            on: if conditional { 0 } else { u16::MAX },
            assets_open: false,
            global: false,
            of_sdk: false,
            baseline: false,
            implicit: false,
        });
    }

    /// What the path `raw` of an import in the file `this` leads to. Only a
    /// path that is understood in full, to a kind of file that is read, says
    /// that the repository does not have it.
    fn imported(&self, cx: &NetCx<'f>, this: &str, raw: &str) -> Imported {
        if let Some(found) = self.file_above(cx, this, raw) {
            return found;
        }
        let (values, ok) = self.values(cx, raw);
        if !ok {
            return Imported::unknown(format!("import {raw:?}{NEEDS_EVALUATION}"));
        }
        let mut out = Imported {
            sure: values.len() == 1,
            ..Imported::default()
        };
        for v in &values {
            let mut named = v.split(';').map(str::trim).filter(|p| !p.is_empty());
            for p in named.by_ref() {
                self.at_path(cx, this, raw, &unescape(p), &mut out);
            }
            // Beside another value, one without a path is no import.
            if v.trim().is_empty() && values.len() == 1 {
                out.miss(format!("imported file {v:?}{NOT_READ}"), false);
            }
        }
        out
    }

    /// Add the files at `path`, which can be a pattern, to `out`.
    fn at_path(&self, cx: &NetCx<'f>, this: &str, raw: &str, path: &str, out: &mut Imported) {
        let Some(p) = join_norm(dirname(this), path) else {
            return out.miss(format!("import {raw:?}{OUTSIDE}"), true);
        };
        let not_read = || format!("imported file {p:?}{NOT_READ}");
        if !p.contains(['*', '?']) {
            return match cx.there(&p) {
                There::File(p) => out.files.push(p),
                There::OtherCase(p) => {
                    out.files.push(p);
                    out.sure = false;
                }
                There::Away => out.miss(not_read(), true),
                There::Nothing => out.miss(not_read(), !may_be_read(&p)),
            };
        }
        let (dir, name) = p.rsplit_once('/').unwrap_or(("", &p));
        if dir.contains(['*', '?']) || cx.there(dir) == There::Away {
            return out.miss(not_read(), true);
        }
        if name.len() > MAX_ID {
            return out.miss(not_read(), true);
        }
        // Not every system finds a folder that is written in another case.
        let same = cx.lower_dirs.get(&dir.to_ascii_lowercase());
        let all = same.into_iter().flatten().flat_map(|d| {
            let files = cx.dirs.get(d).into_iter().flatten();
            files.map(move |f| (d == dir, f))
        });
        for (same_dir, f) in all {
            if !cx.spend_text(name.len() * basename(f).len()) {
                return out.miss(not_read(), true);
            }
            let b = basename(f);
            // Bounded by the length of both. What is not known may match.
            let named = |name: &str, b: &str| {
                part_matches(name, b, &mut Work::new(MAX_STEPS)).unwrap_or(true)
            };
            if same_dir && named(name, b) {
                out.files.push(f.clone());
            } else if named(&name.to_ascii_lowercase(), &b.to_ascii_lowercase()) {
                out.files.push(f.clone());
                out.sure = false;
            }
        }
        // It can name files of a kind that is not read.
        if !may_be_read(name) {
            out.miss(not_read(), true);
        }
    }

    /// The import `$([MSBuild]::GetPathOfFileAbove('name', 'from'))`, or
    /// `$([MSBuild]::GetDirectoryNameOfFileAbove('from', 'name'))/rest`.
    /// `None` when it is neither, or needs evaluation.
    fn file_above(&self, cx: &NetCx<'f>, this: &str, raw: &str) -> Option<Imported> {
        let raw = raw.trim();
        let close = raw.strip_prefix("$(").and_then(closing)? + 2;
        let (call, rest) = (raw.get(2..close)?.trim(), raw.get(close + 1..)?);
        let (method, args) = call.split_once('(')?;
        let args = split_args(args.strip_suffix(')')?)?;
        let args: Option<Vec<String>> = args
            .into_iter()
            .map(|a| {
                let a = a.trim();
                let quoted = |q: char| a.strip_prefix(q)?.strip_suffix(q);
                let a = ['\'', '"', '`'].into_iter().find_map(quoted).unwrap_or(a);
                self.one_value(a)
            })
            .collect();
        let args = args?;
        let method = method.replace(' ', "").to_ascii_lowercase();
        let (name, from) = match (method.as_str(), args.as_slice()) {
            ("[msbuild]::getpathoffileabove", [name]) => (name, ""),
            ("[msbuild]::getpathoffileabove", [name, from]) => (name, from.as_str()),
            ("[msbuild]::getdirectorynameoffileabove", [from, name]) => (name, from.as_str()),
            _ => return None,
        };
        let name = name.trim();
        if name.is_empty() || name.contains(['/', '\\', '*', '?', ';', '%']) {
            return None;
        }
        let itself = method.ends_with("getpathoffileabove");
        let rest = match itself {
            true if rest.is_empty() => String::new(),
            true => return None,
            false => self.one_value(rest)?.replace('\\', "/"),
        };
        if !itself && !rest.starts_with('/') {
            return None;
        }
        let mut out = Imported::default();
        // Above the root of the repository there is none.
        let Some(from) = join_norm(dirname(this), from) else {
            return Some(out);
        };
        let not_read = || format!("imported file {name:?}{NOT_READ}");
        let above = cx.find_up(&from, name);
        let dir = match &above {
            There::File(p) | There::OtherCase(p) => Some(dirname(p)),
            _ => None,
        };
        out.sure = matches!(above, There::File(_) | There::Nothing);
        if above == There::Away {
            out.miss(not_read(), true);
        }
        if itself {
            match above {
                There::File(p) | There::OtherCase(p) => out.files.push(p),
                There::Nothing if !may_be_read(name) => out.miss(not_read(), true),
                _ => {}
            }
            return Some(out);
        }
        let with_rest = |dir: &str| {
            let mut found = Imported::default();
            for p in rest.split(';').map(str::trim).filter(|p| !p.is_empty()) {
                // Only the first path of a list is in the folder.
                let p = match p.starts_with('/') {
                    true => format!("/{dir}{p}"),
                    false => p.to_string(),
                };
                self.at_path(cx, this, raw, &unescape(&p), &mut found);
            }
            found
        };
        if let Some(dir) = dir {
            let mut found = with_rest(dir);
            found.sure &= out.sure;
            return Some(found);
        }
        if above == There::Away || may_be_read(name) {
            return Some(out);
        }
        // Whether `name` is there is not known. It must be above a file for
        // the build to work, so where only one folder has the file, that is it.
        let mut all = ups(&from).map(with_rest).filter(|i| !i.files.is_empty());
        let Some(first) = all.next() else {
            return Some(Imported::unknown(not_read()));
        };
        match all.next() {
            None => Some(first),
            Some(second) => {
                let more = [second].into_iter().chain(all).flat_map(|i| i.files);
                out.files = first.files.into_iter().chain(more).collect();
                out.sure = false;
                out.miss(not_read(), true);
                Some(out)
            }
        }
    }

    /// The value of `$([MSBuild]::GetPathOfFileAbove(...))`, when it is known.
    fn path_above(&self, cx: &NetCx<'f>, this: &str, text: &str) -> Option<String> {
        let call = text.to_ascii_lowercase();
        if !call.contains("::getpathoffileabove(") {
            return None;
        }
        let found = self.file_above(cx, this, text)?;
        let known = found.sure && found.gap.is_none();
        let path = found.files.first().map(|p| format!("/{p}"));
        known.then(|| path.unwrap_or_default())
    }

    /// The only value that `s` can have.
    fn one_value(&self, s: &str) -> Option<String> {
        let mut several = false;
        let (v, ok) = interp_into(s, &self.props, &mut several);
        (ok && !several).then_some(v)
    }

    /// Note the files of the repository that the SDK imports because a
    /// property names them.
    fn note_hooks(&mut self, out: &mut Out<'_>) {
        let mut found: Vec<(&SourceFile, u32)> = Vec::new();
        for (name, p) in &self.props {
            let Some(file) = p.file.filter(|_| of_sdk(name) == Some(OfSdk::Imports)) else {
                continue;
            };
            let mut all = std::iter::once(&p.value).chain(&p.alts);
            if all.any(|v| !v.trim().is_empty() && !is_toolset(v)) {
                found.push((file, p.line));
            }
        }
        found.sort_by(|a, b| (&a.0.path, a.1).cmp(&(&b.0.path, b.1)));
        for (file, line) in found {
            self.lose_sight();
            let code = DiagCode::UnevaluatedExpression;
            out.info(file.at(Some(line)), code, not_in_full::IMPORT);
        }
    }

    /// NuGet makes a package reference and a central version of every
    /// `GlobalPackageReference`, where the versions are central.
    fn take_globals(&mut self) {
        self.settle(true);
        let mut on = self.switch("managepackageversionscentrally", Some(false));
        if on == Some(false) && self.blind {
            // The SDK package that does the same has no such switch.
            on = None;
        }
        let used = self.switch("restoreenableglobalpackagereference", Some(true));
        let all = std::mem::take(&mut self.global_refs);
        if on == Some(false) || used == Some(false) {
            return;
        }
        let certain = on.is_some() && used.is_some();
        for mut it in all {
            self.seq += 1;
            it.seq = self.seq;
            it.global = true;
            it.open |= !certain;
            it.on *= u16::from(certain);
            it.conditional |= it.open;
            let version = Item {
                version: std::mem::take(&mut it.version),
                ..it.clone()
            };
            self.central_version(version);
            self.package_refs.push(it);
        }
    }

    /// One more `PackageVersion`. NuGet takes the first one of an id.
    fn central_version(&mut self, mut item: Item<'f>) {
        let key = item.include.to_ascii_lowercase();
        if self.any_version && !self.package_versions.contains_key(&key) {
            item.open = true;
            assign(&mut item.version, vec![MORE.into()], false);
        }
        let Some(have) = self.package_versions.get_mut(&key) else {
            if item.open {
                if item.version.iter().all(String::is_empty) {
                    self.unversioned.insert(key.clone());
                }
                // It may have none.
                assign(&mut item.version, vec![String::new()], false);
            }
            self.package_versions.insert(key, item);
            return;
        };
        if !have.open {
            return;
        }
        if !item.open {
            if !self.unversioned.contains(&key) {
                have.version.retain(|v| !v.is_empty());
            }
            have.open = false;
        }
        assign(&mut have.version, item.version, false);
    }

    /// The frameworks that the project is built for in any case, one after the
    /// other.
    fn frameworks(&self) -> Vec<String> {
        let Some(p) = self.props.get("targetframeworks") else {
            return Vec::new();
        };
        // What is not known in a list can only add to it. One that need not be set
        // has an empty value among the others.
        let list = |s: &str| -> Vec<String> {
            let all = s.split(';').map(str::trim);
            let all = all.filter(|t| !t.is_empty() && !t.contains(['$', '%', '@']));
            all.map(str::to_string).collect()
        };
        let mut all = list(&p.value);
        for other in &p.alts {
            let other = list(other);
            all.retain(|t| other.contains(t));
        }
        all.truncate(MAX_TARGETS);
        all
    }

    /// The builds in which the item `it` of `g` is there for certain, and those in
    /// which it may be, by a bit for each of `all`. Without a list of
    /// frameworks there is one build.
    fn builds(
        &self,
        cx: &NetCx<'_>,
        g: &Group<'_, '_>,
        it: &xml_lite::Elem,
        certain: bool,
        all: &[String],
    ) -> [u16; 2] {
        if certain || all.is_empty() {
            return [if certain { u16::MAX } else { 0 }, u16::MAX];
        }
        // The bits without a framework say nothing.
        let n = u32::try_from(all.len()).unwrap_or(u32::MAX);
        let [mut on, mut may] = [0, u16::MAX.checked_shl(n).unwrap_or(0)];
        for (i, t) in all.iter().enumerate() {
            let holds = |of| self.decide_for(cx, &g.file.path, of, None, Some(t));
            let both = [holds(g.elem), holds(it)];
            let there = !g.unsure || g.on.contains(t);
            on |= u16::from(there && both == [Some(true); 2]) << i;
            may |= u16::from(!both.contains(&Some(false))) << i;
        }
        [on, may]
    }

    /// Those of the frameworks that the code around has for certain for which
    /// `elem`, whose condition is not decided, holds.
    fn holds_on(&self, cx: &NetCx<'_>, file: &str, elem: &xml_lite::Elem) -> Vec<String> {
        let mut all = self.on.clone().unwrap_or_else(|| self.frameworks());
        all.retain(|t| self.decide_for(cx, file, elem, None, Some(t)) == Some(true));
        all
    }

    /// The items of `groups`, with every property as it is at the end.
    fn items(&mut self, cx: &NetCx<'f>, groups: &[Group<'_, 'f>]) {
        let targets = self.frameworks();
        for (i, g) in groups.iter().enumerate() {
            if Some(i) == self.sdk_at {
                self.take_framework(cx);
                self.take_fsharp(cx);
            }
            if i == self.globals_at {
                self.take_globals();
            }
            let path = &g.file.path;
            self.at(Some(path));
            let of_group = self.decide(cx, path, g.elem, None);
            if of_group == Some(false) {
                continue;
            }
            let written = g.elem.attr("condition").is_some();
            for it in g.doc.children(g.elem).take_while(|_| cx.spend(1)) {
                let own = self.decide(cx, path, it, None);
                if own != Some(false) {
                    let certain = !g.unsure && of_group == Some(true) && own == Some(true);
                    let conditional = written || it.attr("condition").is_some();
                    let on = self.builds(cx, g, it, certain, &targets);
                    self.item(cx, g.file, g.doc, it, (certain, on), conditional);
                }
            }
        }
        if self.sdk_at.is_some_and(|at| at >= groups.len()) {
            self.take_framework(cx);
            self.take_fsharp(cx);
        }
        if self.globals_at >= groups.len() {
            self.take_globals();
        }
        self.take_changed(cx);
        self.at(None);
    }

    /// Every value of an item's metadata, as attribute or child elements, and
    /// whether one of them is given for certain.
    fn meta(
        &self,
        cx: &NetCx<'_>,
        file: &str,
        doc: &xml_lite::Doc,
        it: &xml_lite::Elem,
        name: &str,
    ) -> (Vec<String>, bool) {
        let mut all = Vec::new();
        let mut given = false;
        let values = |v: &str| -> Vec<String> {
            let all = self.values(cx, v).0;
            let one = |v: &String| match v.len() > MAX_ID {
                true => MORE.to_string(),
                false => unescape(v.trim()),
            };
            all.iter().map(one).collect()
        };
        if let Some(v) = it.attr(name) {
            assign(&mut all, values(v), true);
            given = true;
        }
        for c in doc.children(it).filter(|c| c.name == name) {
            let decided = self.decide(cx, file, c, None);
            if decided != Some(false) {
                assign(&mut all, values(&c.text), decided == Some(true));
                given |= decided == Some(true);
            }
        }
        (all, given)
    }

    /// One item whose condition is not false. `certain` when it holds; beside
    /// that, what [`Self::builds`] says of it.
    fn item(
        &mut self,
        cx: &NetCx<'_>,
        f: &'f SourceFile,
        doc: &xml_lite::Doc,
        it: &xml_lite::Elem,
        (certain, [mut on, may]): (bool, [u16; 2]),
        conditional: bool,
    ) {
        let kind = it.name.as_str();
        self.seq += 1;
        if kind == "prunepackagereference" {
            match it.attr("include").map(|s| interp_all(s, &self.props)) {
                Some((all, true)) if !all.iter().any(|v| v.contains("%(") || v.contains("@(")) => {
                    let ids = all.iter().flat_map(|v| v.split(';'));
                    self.prune_items
                        .extend(ids.map(|x| x.trim().to_ascii_lowercase()));
                }
                _ => self.prune_items.push("*".into()),
            }
            return;
        }
        if kind == "content" {
            let mut names = ["include", "remove"].iter().filter_map(|n| it.attr(n));
            self.content |= names.any(may_name_razor);
        }
        if !is_reference(kind) {
            self.known.take(doc, it);
            return;
        }
        let mut version = self.meta(cx, &f.path, doc, it, "version");
        let mut version_override = self.meta(cx, &f.path, doc, it, "versionoverride");
        let mut assets_open = false;
        let mut asset = |name| {
            let (mut all, given) = self.meta(cx, &f.path, doc, it, name);
            assets_open |= all.len() > 1 || (!given && !all.is_empty());
            all.pop()
        };
        let assets = crate::nuget_published::AssetMeta {
            include: asset("includeassets"),
            exclude: asset("excludeassets"),
            private: asset("privateassets"),
        };
        let analyzer = item_meta(doc, it, "outputitemtype")
            .is_some_and(|v| v.eq_ignore_ascii_case("analyzer"))
            || item_meta(doc, it, "referenceoutputassembly")
                .is_some_and(|v| v.eq_ignore_ascii_case("false"));
        // Every id that it can name.
        let ids = |s: &str| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for all in self.values(cx, s).0 {
                for id in all.split(';').map(str::trim).filter(|x| !x.is_empty()) {
                    if !cx.spend(1) {
                        return out;
                    }
                    let id = if id.len() > MAX_ID { "$(...)" } else { id };
                    if !conditional || seen.insert(id.to_string()) {
                        out.push(id.to_string());
                    }
                }
            }
            out
        };
        // It stands for others by a pattern or an expression.
        let loose = |id: &str| id.contains(['*', '?']) || is_computed(id);
        let key = |id: &str| key_of(kind, &self.dir, &unescape(id));
        let one = |s: &str| interp_all(s, &self.props).0.len() == 1;
        if let Some(rm) = it.attr("remove") {
            // It takes away those that have the same metadata, not the same id.
            if it.attr("matchonmetadata").is_some() {
                self.blankets.entry(kind.into()).or_default().open = self.seq;
                return;
            }
            let certain = certain && one(rm);
            let same_kind = format!("@({kind})");
            let mut named = Vec::new();
            for id in ids(rm) {
                // For a path it is one of the folder of the project.
                let every = id == ALL && kind != "projectreference";
                if every || id.replace(' ', "").eq_ignore_ascii_case(&same_kind) {
                    named.push(ALL.to_string());
                } else if loose(&id) {
                    self.blankets.entry(kind.into()).or_default().open = self.seq;
                } else {
                    named.push(key(&id));
                }
            }
            if kind != "packageversion" {
                self.removals.push(Removal {
                    kind: kind.to_string(),
                    ids: named,
                    seq: self.seq,
                    certain,
                    on: may,
                });
                return;
            }
            // A central version: the reference to it stays.
            for id in named {
                match (certain, id.as_str()) {
                    (true, ALL) => self.package_versions.clear(),
                    (true, id) => {
                        self.package_versions.remove(id);
                    }
                    (false, ALL) => {
                        self.blankets.entry(kind.into()).or_default().open = self.seq;
                    }
                    (false, id) => {
                        if let Some(pv) = self.package_versions.get_mut(id) {
                            assign(&mut pv.version, vec![String::new()], false);
                            pv.open = true;
                        }
                    }
                }
            }
            return;
        }
        if let Some(up) = it.attr("update") {
            let certain = certain && one(up);
            let sets_version = !version.0.is_empty() || !version_override.0.is_empty();
            let sets_assets = [&assets.include, &assets.exclude, &assets.private];
            let sets_assets = sets_assets.iter().any(|a| a.is_some());
            let ids = ids(up);
            version.1 &= certain;
            version_override.1 &= certain;
            let update = std::rc::Rc::new(Update {
                seq: self.seq,
                version,
                version_override,
                assets,
                certain,
                assets_open,
            });
            let ids: Vec<(bool, String)> = ids.iter().map(|id| (loose(id), key(id))).collect();
            for (loose, id) in ids {
                step(1);
                if loose {
                    let all = self.blankets.entry(kind.into()).or_default();
                    if sets_version {
                        all.open = self.seq;
                        all.version = self.seq;
                    }
                    if sets_assets {
                        all.assets = self.seq;
                    }
                } else if kind != "packageversion" {
                    let of_id = self.updates.entry((kind.into(), id)).or_default();
                    of_id.before.push(update.clone());
                } else if let Some(pv) = self.package_versions.get_mut(&id)
                    && !update.version.0.is_empty()
                {
                    let (version, certain) = &update.version;
                    if !certain && pv.version.is_empty() {
                        pv.version.push(String::new());
                    }
                    assign(&mut pv.version, version.clone(), *certain);
                }
            }
            return;
        }
        let Some(inc) = it.attr("include") else {
            return;
        };
        let mut certain = certain && one(inc);
        on *= u16::from(one(inc));
        if self.defaults.contains(kind) && !version.1 {
            // The definition of its kind may give it one.
            assign(&mut version.0, vec![MORE.into()], false);
            certain = false;
        }
        let [version, version_override] = [version, version_override].map(|(mut all, given)| {
            // It may have none.
            if !given && !all.is_empty() {
                all.insert(0, String::new());
            }
            all
        });
        let mut left_out = HashSet::new();
        if let Some(ex) = it.attr("exclude") {
            let ids = ids(ex);
            let read = one(ex) && !ids.iter().any(|x| loose(x));
            certain &= read;
            on *= u16::from(read);
            if one(ex) {
                left_out.extend(ids.iter().map(|x| key(x)));
            }
        }
        let named: Vec<String> = ids(inc)
            .into_iter()
            .filter(|id| !left_out.contains(&key(id)))
            // What it stands for is told by its expression.
            .map(|id| if loose(&id) { id } else { unescape(&id) })
            .collect();
        for id in named {
            // What is kept of it: the id and its versions.
            let kept = version.iter().chain(&version_override).map(String::len);
            if !cx.spend(ITEM + (id.len() + kept.sum::<usize>()) / 4) {
                return;
            }
            if kind == "packageversion" && loose(&id) {
                // It can be of any package that has none before it.
                if !std::mem::replace(&mut self.any_version, true) {
                    for pv in self.package_versions.values_mut().filter(|pv| pv.open) {
                        assign(&mut pv.version, vec![MORE.into()], false);
                    }
                }
                continue;
            }
            let item = Item {
                include: id,
                version: version.clone(),
                version_override: version_override.clone(),
                analyzer,
                assets: assets.clone(),
                file: f,
                seq: self.seq,
                // The `Include="..."` line, which names the reference.
                line: it.attr_line("include").unwrap_or(it.line),
                conditional: conditional || !certain || assets_open,
                open: !certain,
                on,
                assets_open,
                global: false,
                of_sdk: false,
                baseline: false,
                implicit: false,
            };
            match kind {
                "packagereference" => self.package_refs.push(item),
                "projectreference" => self.project_refs.push(item),
                "globalpackagereference" => self.global_refs.push(item),
                "packagedownload" => self.tools.push(item),
                "dotnetclitoolreference" => self.cli_tools.push(item),
                _ => self.central_version(item),
            }
        }
    }
}

/// Every version that a package reference can have.
#[derive(Debug)]
struct Versions {
    all: Vec<String>,
    /// They are those of its `PackageVersion`.
    central: bool,
    /// There is one, and the reference has it in every build.
    sure: bool,
}

/// What a project refers to. The rest of its evaluation is not kept: the
/// properties of thousands of projects take much memory.
#[derive(Debug)]
struct Refs<'f> {
    /// With the versions that [`Eval::versions`] gives.
    packages: Vec<(Item<'f>, Versions)>,
    projects: Vec<Item<'f>>,
    globals: Vec<(Item<'f>, Versions)>,
    /// Project SDKs and tools.
    tools: Vec<Item<'f>>,
}

#[derive(Debug)]
struct ProjDraft<'f> {
    file: &'f SourceFile,
    /// It has no SDK.
    old: bool,
    refs: Refs<'f>,
    id: String,
    id_prov: Provenance,
    confidence: Confidence,
    version: Option<String>,
    packable: bool,
    scope: Scope,
    /// A literal `PackageId` written in the project file itself.
    own_id: bool,
    /// `PackageId` set anywhere (own file or imported).
    explicit_id: bool,
    /// NuGet package metadata (`Authors`, `PackageLicense*`, ...) in the
    /// project file itself / anywhere.
    own_meta: bool,
    meta: bool,
    /// An explicit packing opt-in (`IsPackable`, `GeneratePackageOnBuild`
    /// or `PackAsTool` true).
    opt_in: bool,
    /// Literal packing properties (agent-tools §5.2).
    pack: crate::nuget_published::ProjectPack,
    /// The project's own `DevelopmentDependency`.
    dev: Option<bool>,
}

/// Properties that only matter when a project is packed.
const PACKAGE_META: &[&str] = &[
    "authors",
    "packagelicenseexpression",
    "packagelicensefile",
    "packageprojecturl",
    "repositoryurl",
    "packagetags",
    "packagedescription",
    "packagereadmefile",
    "packageicon",
];

fn stem_of(path: &str) -> &str {
    let b = basename(path);
    b.rsplit_once('.').map_or(b, |(s, _)| s)
}

fn is_test_stem(stem: &str) -> bool {
    let s = stem.to_ascii_lowercase();
    [
        "tests",
        ".test",
        "specs",
        ".testing",
        "testapp",
        ".fuzz",
        "fuzztests",
    ]
    .iter()
    .any(|sfx| s.ends_with(sfx))
}

fn is_bench_stem(stem: &str) -> bool {
    let s = stem.to_ascii_lowercase();
    s.ends_with("benchmarks") || s.ends_with("benchmark") || s.ends_with(".perf")
}

/// The project `f` with all that it imports. `inner`: see [`Eval::inner`].
fn evaluate<'f>(
    cx: &NetCx<'f>,
    f: &'f SourceFile,
    inner: Option<Prop<'f>>,
    one_framework: bool,
    out: &mut Out<'_>,
) -> Eval<'f> {
    let dir = dirname(&f.path);
    let stem = stem_of(&f.path);
    let mut ev = Eval {
        project: Some(f),
        dir: dir.to_string(),
        form: cx
            .docs
            .get(&f.path)
            .map_or(Form::Around, |(_, d)| form_of(d)),
        sdks: cx
            .docs
            .get(&f.path)
            .map(|(_, d)| sdk_packages::Sdks::of(d))
            .unwrap_or_default(),
        inner,
        one_framework,
        ..Eval::default()
    };
    // MSBuild takes the nearest one for each command line.
    let options = ups(dir).find_map(|d| cx.options.get(d));
    if options.is_some_and(|sets| *sets) {
        ev.lose_sight();
        let code = DiagCode::UnevaluatedExpression;
        out.info(f.at(None), code, not_in_full::OPTIONS);
    }
    ev.set_builtin("msbuildprojectname", stem.to_string());
    ev.set_builtin("msbuildprojectdirectory", format!("/{dir}"));
    ev.set_builtin("msbuildprojectfile", basename(&f.path).to_string());
    ev.set_builtin("msbuildprojectfullpath", format!("/{}", f.path));
    // The SDK's documented order: `Microsoft.Common.props` names and finds
    // `Directory.Build.props` (`_DirectoryBuildPropsFile`,
    // `_DirectoryBuildPropsBasePath`, `DirectoryBuildPropsPath`) and imports
    // it before the project body; `Microsoft.Common.targets` does the same
    // for `Directory.Build.targets` after it. Nested files chain to their
    // parent through these names (`Path.Combine('..',
    // '$(_DirectoryBuildPropsFile)')`), so they must be set.
    let mut groups = Vec::new();
    let of_sdk = cx.docs.get(&f.path).is_some_and(|(_, doc)| {
        let named = |e: &xml_lite::Elem| e.attr("sdk").is_some() || e.name == "sdk";
        doc.root()
            .is_some_and(|root| named(root) || doc.children(root).any(named))
    });
    if ev.form == Form::Around {
        if !of_sdk {
            // It has no toolset: the names get their default at the end.
            ev.form = Form::Old;
        }
        ev.start(cx, false, &mut groups, out);
    }
    ev.eval_file(cx, &f.path, 0, false, &mut groups, out);
    ev.finish(cx, false, &mut groups, out);
    if ev.inner.is_none()
        && ev
            .props
            .get("targetframework")
            .is_some_and(|p| p.file.is_some())
        && let Some(all) = ev.props.get("targetframeworks")
        && std::iter::once(&all.value)
            .chain(&all.alts)
            .any(|v| !v.trim().is_empty())
    {
        ev.inner = Some(all.clone());
        return ev;
    }
    // Once more, now that it is known to have one.
    let given = |n: &str| ev.props.get(n).filter(|p| p.file.is_some());
    ev.again = ev.early.get()
        && !one_framework
        && given("targetframework").is_some()
        && given("targetframeworks").is_none();
    if ev.again {
        return ev;
    }
    ev.note_hooks(out);
    ev.items(cx, &groups);
    ev.settle(false);
    ev.take_implicit(cx, out);
    ev.note_twice();
    ev.settle_versions();
    ev
}

fn eval_project<'f>(cx: &NetCx<'f>, f: &'f SourceFile, out: &mut Out<'_>) -> ProjDraft<'f> {
    let stem = stem_of(&f.path);
    let notes = out.o.diagnostics.len();
    let mut ev = evaluate(cx, f, None, false, out);
    if let Some(all) = ev.inner.take() {
        out.undo_notes(notes);
        ev = evaluate(cx, f, Some(all), false, out);
    } else if ev.again {
        out.undo_notes(notes);
        ev = evaluate(cx, f, None, true, out);
    }
    let cut = !cx.spend(0);
    if cut {
        // What was not evaluated can change all of it.
        ev.lose_sight();
        ev.open_all();
        out.info(
            f.at(None),
            DiagCode::UnevaluatedExpression,
            not_in_full::WORK,
        );
    }

    let file_prov = f.at(None);
    let at = |p: &Prop<'f>| {
        p.file
            .map_or_else(|| file_prov.clone(), |pf| pf.at(Some(p.line)))
    };
    let (id, id_prov, confidence, explicit_id) = match ev.prop("packageid") {
        Some(p) if !p.unresolved => {
            let literal = p.file.is_some_and(|_| !p.value.is_empty());
            let raw_literal = literal && !raw_has_expr(cx, p);
            let conf = if raw_literal {
                Confidence::Exact
            } else {
                Confidence::Inferred
            };
            (p.value.trim().to_string(), at(p), conf, true)
        }
        _ => match ev.prop("assemblyname").filter(|p| !p.unresolved) {
            Some(p) => (
                p.value.trim().to_string(),
                at(p),
                Confidence::Inferred,
                false,
            ),
            None => (
                stem.to_string(),
                file_prov.clone(),
                Confidence::Inferred,
                false,
            ),
        },
    };
    let version = match ev.prop("version") {
        // It has one of several: none of them is the version for certain.
        Some(p) if p.alts.iter().any(|v| !v.trim().is_empty()) => None,
        Some(p) => Some(p.value.trim().to_string()),
        None => ev.prop("versionprefix").map(|p| {
            let mut v = p.value.trim().to_string();
            if let Some(sfx) = ev.prop("versionsuffix") {
                v.push('-');
                v.push_str(sfx.value.trim());
            }
            v
        }),
    };
    if let Some(v) = &version {
        if v.contains("$(") {
            out.info(
                f.at(None),
                DiagCode::UnevaluatedExpression,
                format!("package version {v:?} needs evaluation"),
            );
        }
    }
    let flag = |n: &str| ev.prop(n).map(|p| p.value.trim().to_ascii_lowercase());
    let is_test = flag("istestproject").as_deref() == Some("true") || is_test_stem(stem);
    let off = |ev: &Eval<'_>, name: &str| {
        let is = |v: &str| v.trim().eq_ignore_ascii_case("false");
        ev.props.get(name).map_or(Some(false), |p| {
            let first = is(&p.value);
            (p.alts.iter().all(|v| is(v) == first)).then_some(first)
        })
    };
    // `None` when only a condition that is not decided makes it so.
    let not_packable = off(&ev, "ispackable").or_else(|| {
        let first = ev.props.get("ispackable").map(|p| p.value.trim());
        first
            .is_some_and(|v| !v.eq_ignore_ascii_case("false"))
            .then_some(false)
    });
    // An application is not a library package unless it is a dotnet tool.
    let app = matches!(flag("outputtype").as_deref(), Some("exe" | "winexe"))
        && flag("packastool").as_deref() != Some("true")
        && flag("ispackable").as_deref() != Some("true");
    let may_pack =
        not_packable != Some(true) && !app && flag("istestproject").as_deref() != Some("true");
    let odd_stem = is_test_stem(stem) || is_bench_stem(stem);
    let given = ev.prop("packageid").is_some();
    let mut names = ev.package_names(stem);
    if cut {
        names = BTreeSet::from([computed_name::ANY.to_string()]);
    }
    let settled = names.len() == 1 && names.contains(&id);
    // `$(AssemblyName)` that is settled is an id like another. For a test it
    // is only noted: such a line is most often for all projects of a folder.
    let explicit_id = explicit_id || (given && settled && !odd_stem);
    let packable = may_pack && not_packable.is_some() && (!odd_stem || explicit_id);
    let named = !odd_stem || given;
    if may_pack && named && !(settled && packable) && classify_role(&f.path) == ModuleRole::Primary
    {
        // The graph has the first value where a condition that holds gives
        // another one: that row is of a name that it does not have.
        if !names.iter().any(|n| n.contains(computed_name::ANY)) {
            names.insert(id.clone());
        }
        for name in &names {
            let msg = computed_name::note(name);
            out.info(f.at(None), DiagCode::UnevaluatedExpression, msg);
        }
    }
    let scope = if is_test {
        Scope::Test
    } else if is_bench_stem(stem) {
        Scope::Dev
    } else {
        Scope::Compile
    };
    let own = |p: &Prop<'_>| p.file.is_some_and(|pf| pf.path == f.path);
    let own_id =
        explicit_id && confidence == Confidence::Exact && ev.prop("packageid").is_some_and(own);
    let meta_props = || PACKAGE_META.iter().filter_map(|n| ev.prop(n));
    let own_meta = meta_props().any(own);
    let meta = meta_props().next().is_some();
    let opt_in = ["ispackable", "generatepackageonbuild", "packastool"]
        .iter()
        .any(|n| flag(n).as_deref() == Some("true"));
    // Published form (agent-tools §5.2): literal properties only; every
    // file read is in this snapshot.
    use crate::nuget_published::{Lit, ProjectPack, pruning_may_apply};
    let lit = |n: &str| match ev.prop(n) {
        None => Lit::Absent,
        Some(p) if p.unresolved || p.uncertain || p.value.contains("$(") => Lit::Computed,
        Some(p) => Lit::Value(p.value.trim().to_ascii_lowercase()),
    };
    let tfms: Option<Vec<String>> = match (lit("targetframeworks"), lit("targetframework")) {
        (Lit::Value(v), _) | (Lit::Absent, Lit::Value(v)) => Some(
            v.split(';')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
        ),
        _ => None,
    };
    let item_defs = ev.visited.keys().any(|path| {
        cx.docs.get(path).is_some_and(|(_, doc)| {
            doc.elems.iter().any(|e| {
                e.name == "itemdefinitiongroup"
                    && doc
                        .children(e)
                        .any(|c| matches!(c.name.as_str(), "packagereference" | "projectreference"))
            })
        })
    });
    let pack = ProjectPack {
        is_packable: lit("ispackable"),
        suppress: lit("suppressdependencieswhenpacking"),
        pruning: pruning_may_apply(tfms.as_deref(), &lit("restoreenablepackagepruning")),
        prune_items: ev.prune_items.clone(),
        item_defs,
        nuspec: lit("nuspecfile"),
    };
    // A package packed from a .nuspec takes `developmentDependency` from
    // it, which is not read: unknown, never "not a development dependency".
    let dev = if pack.nuspec == Lit::Absent {
        lit("developmentdependency").flag(false)
    } else {
        None
    };
    let package_refs = std::mem::take(&mut ev.package_refs);
    let with_versions = |r| {
        let versions = ev.versions(&r);
        (r, versions)
    };
    let (globals, packages): (Vec<_>, Vec<_>) = package_refs
        .into_iter()
        .map(with_versions)
        .partition(|(r, _)| r.global);
    ev.tools.append(&mut ev.cli_tools);
    let refs = Refs {
        packages,
        projects: ev.project_refs,
        globals,
        tools: ev.tools,
    };
    ProjDraft {
        file: f,
        old: ev.form == Form::Old,
        refs,
        id,
        id_prov,
        confidence,
        version,
        packable,
        scope,
        own_id,
        explicit_id,
        own_meta,
        meta,
        opt_in,
        pack,
        dev,
    }
}

/// Whether the property's declaring element text had a `$(` (inferred id).
fn raw_has_expr(cx: &NetCx<'_>, p: &Prop<'_>) -> bool {
    let Some(f) = p.file else { return true };
    let Some((_, doc)) = cx.docs.get(&f.path) else {
        return true;
    };
    doc.elems
        .iter()
        .any(|e| e.line == p.line && e.name == "packageid" && e.text.contains("$("))
}

/// `away`: the symbolic links and submodules of the snapshot. `over`: the
/// files that are too large.
fn run_dotnet(files: &[&SourceFile], away: HashSet<String>, over: Vec<String>, out: &mut Out<'_>) {
    let links = away.iter().cloned().collect();
    let mut cx = NetCx {
        docs: HashMap::new(),
        lower: HashMap::new(),
        defined: HashSet::new(),
        dirs: HashMap::new(),
        lower_dirs: HashMap::new(),
        away,
        unread: HashSet::new(),
        options: HashMap::new(),
        razor: BTreeSet::new(),
        links,
        left: Budget::new(out.limits.max_steps),
    };
    for path in over {
        if is_options(&path) {
            cx.options.insert(dirname(&path).to_string(), true);
            continue;
        }
        if !may_be_read(&path) {
            cx.razor.extend(is_razor(&path).then_some(path));
            continue;
        }
        // A pattern can name it, also when it is a link.
        let dir = cx.dirs.entry(dirname(&path).to_string()).or_default();
        dir.push(path.clone());
        if !cx.away.contains(&path) {
            cx.lower.insert(path.to_ascii_lowercase(), path.clone());
            cx.unread.insert(path);
        }
    }
    let mut configs = Vec::new();
    let mut locks = Vec::new();
    for f in files {
        if is_nuget_lock(&f.path) {
            locks.push(*f);
            continue;
        }
        if is_options(&f.path) {
            let sets = text_of(f, out).is_none_or(sets_property);
            cx.options.insert(dirname(&f.path).to_string(), sets);
            continue;
        }
        if is_packages_config(&f.path) {
            configs.push(*f);
        }
        cx.lower.insert(f.path.to_ascii_lowercase(), f.path.clone());
        let dir = cx.dirs.entry(dirname(&f.path).to_string()).or_default();
        dir.push(f.path.clone());
        let Some(text) = text_of(f, out) else {
            cx.unread.insert(f.path.clone());
            continue;
        };
        match xml_lite::parse(
            text,
            out.limits.max_nesting,
            out.limits.max_facts_per_file.saturating_mul(4),
        ) {
            Ok(doc) => {
                for g in doc.elems.iter().filter(|e| e.name == "propertygroup") {
                    cx.defined.extend(doc.children(g).map(|p| p.name.clone()));
                }
                cx.docs.insert(f.path.clone(), (*f, doc));
            }
            Err(e) => {
                let code = match e.kind {
                    xml_lite::ErrKind::Depth => DiagCode::DepthCap,
                    xml_lite::ErrKind::Syntax => DiagCode::ParseError,
                };
                out.warn(f.at(Some(e.line)), code, format!("XML: {}", e.msg));
                cx.unread.insert(f.path.clone());
            }
        }
    }

    for (name, dir) in &mut cx.dirs {
        dir.sort_by_cached_key(|p| p.to_ascii_lowercase());
        let lower = cx.lower_dirs.entry(name.to_ascii_lowercase()).or_default();
        lower.push(name.clone());
    }
    for dirs in cx.lower_dirs.values_mut() {
        dirs.sort();
    }

    // Phase 1: evaluate projects, create modules and publications.
    let mut drafts = Vec::new();
    for f in files.iter().filter(|f| is_msbuild_project(&f.path)) {
        if cx.docs.contains_key(&f.path) {
            out.project = Some(f.at(None));
            drafts.push(eval_project(&cx, f, out));
            out.project = None;
        }
    }
    // A repo that names its packages explicitly (a literal `PackageId` with
    // package metadata in the project file) does not ship the projects that
    // have neither: those are applications and internal libraries, not
    // packages under their file stem.
    let id_convention = drafts.iter().any(|d| {
        d.packable && d.own_id && d.own_meta && classify_role(&d.file.path) == ModuleRole::Primary
    });
    let mut proj_modules: HashMap<String, (ModuleIdx, String)> = HashMap::new();
    let mut dir_project: HashMap<String, (ModuleIdx, Scope)> = HashMap::new();
    // Those without an SDK: each of them uses the packages.config beside it.
    let mut old_projects: HashMap<&str, Vec<(ModuleIdx, Scope, Provenance)>> = HashMap::new();
    let mut idxs = Vec::new();
    let mut publishes = Vec::new();
    for d in &drafts {
        let role = classify_role(&d.file.path);
        let idx = out.module(Module {
            ecosystem: Ecosystem::Nuget,
            build_system: BuildSystem::Msbuild,
            path: dirname(&d.file.path).to_string(),
            manifest_path: d.file.path.clone(),
            name: Some(d.id.clone()),
            role,
            parent: None,
            // The PackageId / AssemblyName line, when the project file
            // itself sets it; an id that is the file stem has no line.
            provenance: if d.id_prov.path == d.file.path {
                d.id_prov.clone()
            } else {
                d.file.at(None)
            },
        });
        let unnamed = id_convention && !d.explicit_id && !d.meta && !d.opt_in;
        if role == ModuleRole::Primary && d.packable && unnamed {
            out.info(
                d.file.at(None),
                DiagCode::UnevaluatedExpression,
                format!(
                    "{} has no PackageId or package metadata, unlike this repo's packages; no publication",
                    d.id
                ),
            );
        } else if role == ModuleRole::Primary && d.packable && !d.id.is_empty() {
            out.publish(Publication {
                module: idx,
                coordinate: Coordinate::new(Ecosystem::Nuget, &d.id),
                version: d.version.clone(),
                confidence: d.confidence,
                provenance: d.id_prov.clone(),
            });
        }
        proj_modules.insert(d.file.path.to_ascii_lowercase(), (idx, d.id.clone()));
        dir_project
            .entry(dirname(&d.file.path).to_string())
            .or_insert((idx, d.scope));
        if d.old {
            let all = old_projects.entry(dirname(&d.file.path)).or_default();
            all.push((idx, d.scope, d.file.at(None)));
        }
        idxs.push(idx);
        publishes.push(role == ModuleRole::Primary && d.packable && !unnamed && !d.id.is_empty());
    }

    // Phase 2: references.
    let dev_of: HashMap<ModuleIdx, Option<bool>> =
        drafts.iter().zip(&idxs).map(|(d, &i)| (i, d.dev)).collect();
    for ((d, &idx), &publishes) in drafts.iter().zip(&idxs).zip(&publishes) {
        out.dev_dependency(idx, d.dev);
        out.project = Some(d.file.at(None));
        emit_project_deps(out, d, idx, &proj_modules, &dev_of, publishes);
        out.project = None;
    }

    for f in configs {
        let Some((_, doc)) = cx.docs.get(&f.path) else {
            continue;
        };
        let Some(root) = doc.root() else { continue };
        let users = match old_projects.get(dirname(&f.path)) {
            Some(all) => all.clone(),
            None => {
                let (idx, scope) = owner_module(out, f, &mut dir_project);
                vec![(idx, scope, f.at(None))]
            }
        };
        for (idx, scope, project) in users {
            out.project = Some(project);
            for p in doc.children(root).filter(|e| e.name == "package") {
                let Some(id) = p.attr("id") else { continue };
                if out.is_full(&f.path) {
                    // Rows are missing: the file has a note, or the project.
                    let _ = out.charge(&f.at(None));
                    break;
                }
                let ver = p.attr("version");
                let dev = p
                    .attr("developmentdependency")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                out.dep(Dependency {
                    use_unknown: false,
                    published: None,
                    module: idx,
                    coordinate: Coordinate::new(Ecosystem::Nuget, id),
                    raw_name: id.to_string(),
                    constraint: ver.map(|v| constraint(v, nuget_range_ok(v))),
                    locked_version: None,
                    scope: if dev { Scope::Dev.max(scope) } else { scope },
                    source: DepSource::Declared,
                    target: Resolution::Pending,
                    provenance: f.at(Some(p.line)),
                });
            }
        }
        out.project = None;
    }

    let projects = NugetProjects::new(&proj_modules, &out.o.dependencies);
    for f in locks {
        let (idx, scope) = owner_module(out, f, &mut dir_project);
        emit_nuget_lock(out, f, idx, scope, &projects);
    }
}

/// The project module in the file's directory, or a new module for it.
fn owner_module(
    out: &mut Out<'_>,
    f: &SourceFile,
    dir_project: &mut HashMap<String, (ModuleIdx, Scope)>,
) -> (ModuleIdx, Scope) {
    let dir = dirname(&f.path).to_string();
    if let Some(m) = dir_project.get(&dir) {
        return *m;
    }
    let idx = out.module(Module {
        ecosystem: Ecosystem::Nuget,
        build_system: BuildSystem::Msbuild,
        path: dir.clone(),
        manifest_path: f.path.clone(),
        name: None,
        role: classify_role(&f.path),
        parent: None,
        provenance: f.at(None),
    });
    dir_project.insert(dir, (idx, Scope::Compile));
    (idx, Scope::Compile)
}

/// The versions `all` of the item `r` as one requirement. Where they, or
/// whether `r` is there at all, are not `sure`, a note says so and the
/// requirement does not count as one that was understood.
fn package_version(
    out: &mut Out<'_>,
    r: &Item<'_>,
    all: &[String],
    sure: bool,
) -> Option<Constraint> {
    let v = any_of(all);
    let shown = v.as_deref().unwrap_or("");
    let why = if is_computed(shown) {
        format!("version {shown:?} of {} needs evaluation", r.include)
    } else if all.len() > 1 {
        format!(
            "version {shown:?} of {} needs evaluation: a condition decides it",
            r.include
        )
    } else if !sure {
        format!("whether {} is used so needs evaluation", r.include)
    } else {
        return v.map(|v| constraint(&v, nuget_range_ok(&v)));
    };
    out.info(r.prov(), DiagCode::UnevaluatedExpression, why);
    v.map(|v| constraint(&v, false))
}

fn emit_project_deps(
    out: &mut Out<'_>,
    d: &ProjDraft<'_>,
    idx: ModuleIdx,
    proj_modules: &HashMap<String, (ModuleIdx, String)>,
    dev_of: &HashMap<ModuleIdx, Option<bool>>,
    publishes: bool,
) {
    let refs = &d.refs;
    // A project the graph gives no publication (an application, test or
    // sample, by heuristics) keeps only literal outcomes; the rest have no
    // rule (`not_computed`), never `confirmed` for an artifact that may not
    // exist.
    let gate = |v: crate::model::Published| -> crate::model::Published {
        use crate::model::{PublishedForm, published_why as why};
        let literal = v.why.as_deref() == Some(why::NOT_PUBLISHED)
            || (v.form == PublishedForm::Differs
                && v.how == Some(crate::model::PublishedHow::Dropped));
        if publishes || literal {
            v
        } else {
            crate::model::Published::unchecked(why::NOT_COMPUTED, Vec::new())
        }
    };
    // A property that is not known, the names of other items, or a pattern.
    let computed = |out: &mut Out<'_>, r: &Item<'_>| {
        if r.include.contains("@(") || r.include.contains("%(") {
            out.info(
                r.prov(),
                DiagCode::UnevaluatedExpression,
                "package id \"@(...)\" needs evaluation",
            );
            return true;
        }
        if r.include.contains("$(") || r.include.contains(['*', '?']) {
            out.info(
                r.prov(),
                DiagCode::UnevaluatedExpression,
                format!("package id {:?} needs evaluation", r.include),
            );
            return true;
        }
        false
    };
    for (r, Versions { all, central, sure }) in &refs.packages {
        if computed(out, r) {
            continue;
        }
        let source = r.source(match *central && any_of(all).is_some() {
            true => DepSource::CentralPackage,
            false => DepSource::Declared,
        });
        if any_of(all).is_none() {
            let msg = match r.of_sdk {
                true => format!("the version of {} is that of the SDK in use", r.include),
                false => format!(
                    "PackageReference {} has no version and no central PackageVersion",
                    r.include
                ),
            };
            out.info(r.prov(), DiagCode::UnevaluatedExpression, msg);
        }
        let c = package_version(out, r, all, *sure);
        let scope = if r.private_all() {
            Scope::Build.max(d.scope)
        } else {
            d.scope
        };
        out.dep(Dependency {
            use_unknown: r.on == 0,
            published: Some(gate(crate::nuget_published::package_verdict(
                &d.pack,
                &r.assets,
                &r.include,
                r.conditional,
            ))),
            module: idx,
            coordinate: Coordinate::new(Ecosystem::Nuget, &r.include),
            raw_name: r.include.clone(),
            constraint: c,
            locked_version: None,
            scope,
            source,
            target: Resolution::Pending,
            provenance: r.prov(),
        });
    }
    let globals = refs.globals.iter();
    let globals = globals.map(|(r, v)| (r, &v.all, v.sure, DepSource::CentralPackage));
    let tools = refs.tools.iter();
    let tools = tools.map(|r| (r, &r.version, !r.open, r.source(DepSource::Declared)));
    for (r, versions, sure, source) in globals.chain(tools) {
        if computed(out, r) {
            continue;
        }
        let constraint = package_version(out, r, versions, sure);
        out.dep(Dependency {
            use_unknown: r.on == 0,
            published: None,
            module: idx,
            coordinate: Coordinate::new(Ecosystem::Nuget, &r.include),
            raw_name: r.include.clone(),
            constraint,
            locked_version: None,
            scope: Scope::Build,
            source,
            target: Resolution::Pending,
            provenance: r.prov(),
        });
    }
    let proj_dir = dirname(&d.file.path);
    for r in &refs.projects {
        let prov = r.prov();
        // The name of the project file is known also where its folder is not.
        let path = r.include.replace('\\', "/");
        let file = path.rsplit('/').next().unwrap_or(&path);
        let named = is_msbuild_project(file) && !file.contains(['$', '(', ')']);
        let whole = is_computed(&r.include.replace("$(", "")) || path.contains(['*', '?']);
        if (whole || !named) && computed(out, r) && whole {
            continue;
        }
        if r.open {
            package_version(out, r, &[], false);
        }
        let scope = if r.analyzer {
            Scope::Build.max(d.scope)
        } else {
            d.scope
        };
        let target_path = if r.include.contains("$(") {
            None
        } else {
            join_norm(proj_dir, &r.include)
        };
        let resolved = target_path
            .as_deref()
            .and_then(|p| proj_modules.get(&p.to_ascii_lowercase()));
        if resolved.is_some_and(|(m, _)| *m == idx) {
            // A shared `Directory.Build.*` reference reaching the project it
            // names, normally excluded by an item `Condition` that is not
            // evaluated. MSBuild does not build a project against itself.
            out.info(
                prov,
                DiagCode::UnevaluatedExpression,
                format!(
                    "ProjectReference {:?} names the project itself; skipped",
                    r.include
                ),
            );
            continue;
        }
        let (coord, target) = match resolved {
            Some((m, id)) => (
                Coordinate::new(Ecosystem::Nuget, id),
                Resolution::InternalResolved { module: *m },
            ),
            None => {
                out.info(
                    prov.clone(),
                    DiagCode::UnevaluatedExpression,
                    format!(
                        "ProjectReference {:?} is not a project of this snapshot",
                        r.include
                    ),
                );
                let stem = stem_of(&r.include.replace('\\', "/")).to_string();
                (
                    Coordinate::new(Ecosystem::Nuget, &stem),
                    Resolution::Unresolved {
                        reason: "project reference outside the snapshot or computed".into(),
                    },
                )
            }
        };
        if coord.name.is_empty() {
            continue;
        }
        let target_dev = match &target {
            Resolution::InternalResolved { module } => dev_of.get(module).copied().flatten(),
            _ => None,
        };
        out.dep(Dependency {
            use_unknown: r.on == 0,
            published: Some(gate(crate::nuget_published::project_verdict(
                &d.pack,
                &r.assets,
                target_dev,
                r.conditional,
            ))),
            module: idx,
            coordinate: coord,
            raw_name: r.include.clone(),
            constraint: None,
            locked_version: None,
            scope,
            source: DepSource::Declared,
            target,
            provenance: prov,
        });
    }
}

/// The projects of a snapshot by the names that a `packages.lock.json` can
/// give them: that of the package, and that of the file.
struct NugetProjects {
    of: HashMap<String, Vec<(ModuleIdx, String)>>,
    /// Those that a project file names, by its module.
    declared: HashSet<(ModuleIdx, String)>,
}

impl NugetProjects {
    fn new(projects: &HashMap<String, (ModuleIdx, String)>, rows: &[Dependency]) -> Self {
        let name = |s: &str| Coordinate::new(Ecosystem::Nuget, s).name;
        let mut of: HashMap<String, Vec<(ModuleIdx, String)>> = HashMap::new();
        for (path, project) in projects {
            for n in BTreeSet::from([name(&project.1), name(stem_of(path))]) {
                of.entry(n).or_default().push(project.clone());
            }
        }
        let mut declared = HashSet::new();
        for d in rows.iter().filter(|d| is_msbuild_project(&d.raw_name)) {
            declared.insert((d.module, d.coordinate.name.clone()));
            let file = d.raw_name.replace('\\', "/");
            declared.insert((d.module, name(stem_of(&file))));
        }
        NugetProjects { of, declared }
    }
}

/// `packages.lock.json`: `{"dependencies": {"<tfm>": {"Id": {"type",
/// "resolved", ...}}}}`. A `Project` entry is a project that is built with this
/// one: it has a row when the project file does not name it, because only
/// another project does.
fn emit_nuget_lock(
    out: &mut Out<'_>,
    f: &SourceFile,
    idx: ModuleIdx,
    scope: Scope,
    projects: &NugetProjects,
) {
    let bytes = f.bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&f.bytes);
    let v: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            out.warn(
                f.at(Some(u32::try_from(e.line()).unwrap_or(0))),
                DiagCode::ParseError,
                format!("JSON: {e}"),
            );
            return;
        }
    };
    // 3 has its frameworks in another place. NuGet reads no file without a
    // version.
    let version = v.get("version");
    if !version.is_some_and(|v| matches!(v.as_i64(), Some(1 | 2))) {
        let version = version.map(ToString::to_string).unwrap_or_default();
        out.unknown_lock(f, None, &version);
        return;
    }
    let Some(tfms) = v.get("dependencies").and_then(|d| d.as_object()) else {
        return;
    };
    // serde_json keeps no positions: the line of each `"<Id>": {` key under
    // `dependencies.<tfm>` comes from a string-aware scan of the text.
    let mut lines: HashMap<(String, String), u32> = HashMap::new();
    let text = String::from_utf8_lossy(bytes);
    crate::js::json_lines::walk(&text, |path, line| {
        if let [top, tfm, id] = path {
            if top == "dependencies" {
                lines.entry((tfm.clone(), id.clone())).or_insert(line);
            }
        }
    });
    // One row per (id, resolved version), citing its entry under the first
    // framework in key order: the same pin under several frameworks is one
    // fact (as it was when every row was file-only and so merged).
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    for (tfm, deps) in tfms {
        let Some(deps) = deps.as_object() else {
            continue;
        };
        for (id, d) in deps {
            let mut coordinate = Coordinate::new(Ecosystem::Nuget, id);
            let mut target = Resolution::Pending;
            if d.get("type").and_then(|t| t.as_str()) == Some("Project") {
                if projects.declared.contains(&(idx, coordinate.name.clone())) {
                    continue;
                }
                target = match projects.of.get(&coordinate.name).map(Vec::as_slice) {
                    Some([(m, _)]) if *m == idx => continue,
                    Some([(m, id)]) => {
                        coordinate = Coordinate::new(Ecosystem::Nuget, id);
                        Resolution::InternalResolved { module: *m }
                    }
                    _ => Resolution::Unresolved {
                        reason: "project of the lockfile that is not known here".into(),
                    },
                };
            }
            let resolved = d
                .get("resolved")
                .and_then(|r| r.as_str())
                .map(str::to_string);
            if !seen.insert((id.clone(), resolved)) {
                continue;
            }
            out.dep(Dependency {
                use_unknown: false,
                published: None,
                module: idx,
                coordinate,
                raw_name: id.clone(),
                constraint: None,
                locked_version: d
                    .get("resolved")
                    .and_then(|r| r.as_str())
                    .map(str::to_string),
                scope,
                source: DepSource::Locked,
                target,
                provenance: f.at(lines.get(&(tfm.clone(), id.clone())).copied()),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// A bounded TOML subset.
// ---------------------------------------------------------------------------

/// A static subset of MSBuild conditions, three-valued: `Some(b)` only
/// when every part is decided. Quoted or bare operands with `$(Name)`
/// substitution, `==` / `!=` (case-insensitive, numeric when both sides are
/// numbers), `and`, `or`, `!` and parentheses. Anything else (functions such
/// as `HasTrailingSlash(...)`, most property functions, item or metadata references, `<`)
/// is undecided, and so is a property the caller cannot value.
mod msbuild_cond {
    #[derive(Debug, Clone, PartialEq)]
    enum Tok {
        /// An operand: its value, `None` when undecided.
        Val(Option<String>),
        /// The result of a function.
        Truth(Option<bool>),
        Eq,
        Ne,
        Not,
        And,
        Or,
        Open,
        Close,
        /// Something outside the subset.
        Other,
    }

    /// Bound on tokens, so a hostile condition costs little.
    const MAX_TOKENS: usize = 256;

    /// `prop` gives the value of a property, `exists` whether a path exists.
    pub fn eval(
        cond: &str,
        prop: &dyn Fn(&str) -> Option<String>,
        exists: &dyn Fn(&str) -> Option<bool>,
    ) -> Option<bool> {
        let toks = lex(cond, prop, exists)?;
        let mut p = Parser { toks: &toks, i: 0 };
        let v = p.or()?;
        (p.i == toks.len()).then_some(v)?
    }

    /// Whether MSBuild takes `v` for `true`.
    pub fn is_true(v: &str) -> bool {
        boolean(v) == Some(true)
    }

    fn is_name(name: &str) -> bool {
        let first = name.chars().next();
        first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    /// `Name.Contains('x')`, `Name.StartsWith('x')` and `Name.EndsWith('x')`
    /// for text whose order is the same in every culture.
    fn member(expr: &str, prop: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        let (name, call) = expr.split_once('.')?;
        let (method, arg) = call.strip_suffix(')')?.split_once('(')?;
        let arg = arg.trim();
        let quoted = |q: char| arg.strip_prefix(q)?.strip_suffix(q);
        let arg = ['\'', '"', '`'].into_iter().find_map(quoted)?;
        let plain = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
        };
        if !is_name(name) || arg.is_empty() || !plain(arg) {
            return None;
        }
        let value = prop(name)?;
        let holds = match method.trim().to_ascii_lowercase().as_str() {
            "contains" => value.contains(arg),
            "startswith" => value.starts_with(arg),
            "endswith" => value.ends_with(arg),
            _ => return None,
        };
        let known = value.is_ascii() && !value.contains('%');
        known.then(|| if holds { "True" } else { "False" }.to_string())
    }

    /// `[MSBuild]::IsTargetFrameworkCompatible('$(TargetFramework)', 'net6.0')`.
    fn compatible(expr: &str, prop: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        let (class, call) = expr.split_once("::")?;
        let (method, args) = call.trim().strip_suffix(')')?.split_once('(')?;
        let is = |s: &str, name: &str| s.trim().eq_ignore_ascii_case(name);
        if !is(class, "[MSBuild]") || !is(method, "IsTargetFrameworkCompatible") {
            return None;
        }
        let value = |a: &&str| {
            let a = a.trim();
            let quoted = |q: char| a.strip_prefix(q)?.strip_suffix(q);
            let text = ['\'', '"', '`'].into_iter().find_map(quoted);
            // A bare one is a property.
            let text = text.or_else(|| Some(a).filter(|a| a.starts_with("$(")))?;
            subst(text, prop)
        };
        let args: Option<Vec<String>> = super::split_args(args)?.iter().map(value).collect();
        let [target, other] = <[String; 2]>::try_from(args?).ok()?;
        let holds = super::sdk_packages::is_compatible(&target, &other)?;
        Some(if holds { "True" } else { "False" }.to_string())
    }

    /// Substitute `$(Name)` in `s`; `None` if anything is not understood or
    /// the property is undecided.
    fn subst(s: &str, prop: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        if s.contains("@(") || s.contains("%(") {
            return None;
        }
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("$(") {
            out.push_str(&rest[..i]);
            let after = &rest[i + 2..];
            let end = super::closing(after)?;
            let name = after[..end].trim();
            if out.len() > super::MAX_VALUE {
                return None;
            }
            out.push_str(&match is_name(name) {
                true => prop(name)?,
                false => member(name, prop).or_else(|| compatible(name, prop))?,
            });
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Some(super::unescape(&out))
    }

    fn lex(
        s: &str,
        prop: &dyn Fn(&str) -> Option<String>,
        exists: &dyn Fn(&str) -> Option<bool>,
    ) -> Option<Vec<Tok>> {
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if out.len() > MAX_TOKENS {
                return None;
            }
            let c = b[i];
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'\'' => {
                    let end = s[i + 1..].find('\'')? + i + 1;
                    out.push(Tok::Val(subst(&s[i + 1..end], prop)));
                    i = end + 1;
                }
                b'=' if b.get(i + 1) == Some(&b'=') => {
                    out.push(Tok::Eq);
                    i += 2;
                }
                b'!' if b.get(i + 1) == Some(&b'=') => {
                    out.push(Tok::Ne);
                    i += 2;
                }
                b'!' => {
                    out.push(Tok::Not);
                    i += 1;
                }
                b'(' => {
                    out.push(Tok::Open);
                    i += 1;
                }
                b')' => {
                    out.push(Tok::Close);
                    i += 1;
                }
                b'$' if b.get(i + 1) == Some(&b'(') => {
                    let end = super::closing(&s[i + 2..])? + i + 2;
                    out.push(Tok::Val(subst(&s[i..=end], prop)));
                    i = end + 1;
                }
                _ if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-' => {
                    let start = i;
                    while i < b.len()
                        && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'.' | b'-'))
                    {
                        i += 1;
                    }
                    let w = &s[start..i];
                    if w.eq_ignore_ascii_case("exists")
                        && let Some(rest) = s[i..].trim_start().strip_prefix('(')
                        && let Some(rest) = rest.trim_start().strip_prefix('\'')
                        && let Some((path, rest)) = rest.split_once('\'')
                        && let Some(rest) = rest.trim_start().strip_prefix(')')
                    {
                        out.push(Tok::Truth(exists(path)));
                        i = s.len() - rest.len();
                        continue;
                    }
                    out.push(if w.eq_ignore_ascii_case("and") {
                        Tok::And
                    } else if w.eq_ignore_ascii_case("or") {
                        Tok::Or
                    } else if b.get(i) == Some(&b'(') {
                        Tok::Other // a function call such as `Exists(`
                    } else {
                        Tok::Val(Some(w.to_string()))
                    });
                }
                _ => {
                    out.push(Tok::Other);
                    i += 1;
                }
            }
        }
        if out.contains(&Tok::Other) {
            return None;
        }
        Some(out)
    }

    struct Parser<'t> {
        toks: &'t [Tok],
        i: usize,
    }

    /// `Some(v)`: parsed, with value `v` (itself `None` when undecided).
    /// `None`: not in the subset.
    type Parsed = Option<Option<bool>>;

    impl Parser<'_> {
        fn peek(&self) -> Option<&Tok> {
            self.toks.get(self.i)
        }

        fn or(&mut self) -> Parsed {
            let mut v = self.and()?;
            while self.peek() == Some(&Tok::Or) {
                self.i += 1;
                let r = self.and()?;
                v = match (v, r) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
            Some(v)
        }

        fn and(&mut self) -> Parsed {
            let mut v = self.not()?;
            while self.peek() == Some(&Tok::And) {
                self.i += 1;
                let r = self.not()?;
                v = match (v, r) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
            }
            Some(v)
        }

        fn not(&mut self) -> Parsed {
            let l = self.operand()?;
            let op = match self.peek() {
                Some(Tok::Eq) => true,
                Some(Tok::Ne) => false,
                // A lone operand is a boolean.
                _ => return Some(l.truth()),
            };
            self.i += 1;
            Some(match (l, self.operand()?) {
                (Operand::Text(l), Operand::Text(r)) => l.zip(r).map(|(l, r)| same(&l, &r) == op),
                // `!` belongs to the operand: `!$(A) == 'false'`.
                (l, r) => l.truth().zip(r.truth()).map(|(l, r)| (l == r) == op),
            })
        }

        fn operand(&mut self) -> Option<Operand> {
            let t = self.peek()?.clone();
            self.i += 1;
            Some(match t {
                Tok::Not => Operand::Truth(self.operand()?.truth().map(|b| !b)),
                Tok::Open => {
                    let v = self.or()?;
                    (self.peek() == Some(&Tok::Close)).then_some(())?;
                    self.i += 1;
                    Operand::Truth(v)
                }
                Tok::Val(v) => Operand::Text(v),
                Tok::Truth(v) => Operand::Truth(v),
                _ => return None,
            })
        }
    }

    /// One side of a comparison; `None` in it when undecided.
    enum Operand {
        Text(Option<String>),
        Truth(Option<bool>),
    }

    impl Operand {
        fn truth(self) -> Option<bool> {
            match self {
                Operand::Text(v) => boolean(&v?),
                Operand::Truth(v) => v,
            }
        }
    }

    /// A boolean in any of the spellings of MSBuild.
    fn boolean(s: &str) -> Option<bool> {
        let is = |all: &[&str]| all.iter().any(|x| x.eq_ignore_ascii_case(s));
        if is(&["true", "on", "yes", "!false", "!off", "!no"]) {
            return Some(true);
        }
        is(&["false", "off", "no", "!true", "!on", "!yes"]).then_some(false)
    }

    /// A number as MSBuild reads one: decimal without an exponent, or
    /// hexadecimal.
    fn number(s: &str) -> Option<f64> {
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            let digits = hex.bytes().all(|b| b.is_ascii_hexdigit());
            let n = u32::from_str_radix(hex, 16).ok().filter(|_| digits)?;
            return Some(f64::from(n.cast_signed()));
        }
        let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
        let plain = digits.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        s.parse().ok().filter(|_| plain)
    }

    /// Whether two operands are equal: as numbers or as booleans when both
    /// are, else as text. An empty one equals only an empty one.
    fn same(l: &str, r: &str) -> bool {
        if l.is_empty() || r.is_empty() {
            return l == r;
        }
        if let (Some(a), Some(b)) = (number(l), number(r)) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (boolean(l), boolean(r)) {
            return a == b;
        }
        let upper = |s: &str| -> Vec<char> {
            let one = |c: char| {
                let mut up = c.to_uppercase();
                up.next().filter(|_| up.next().is_none()).unwrap_or(c)
            };
            s.chars().map(one).collect()
        };
        upper(l) == upper(r)
    }

    #[cfg(test)]
    mod tests {
        use super::eval;

        fn props(name: &str) -> Option<String> {
            match name.to_ascii_lowercase().as_str() {
                "on" => Some("True".into()),
                "off" => Some(String::new()),
                "ver" => Some("1.0".into()),
                _ => None,
            }
        }

        #[test]
        fn decides_the_subset_and_nothing_else() {
            let e = |c: &str| eval(c, &props, &|_| None);
            assert_eq!(e("'$(On)' == 'true'"), Some(true));
            assert_eq!(e(" '$(Off)' == 'true' "), Some(false));
            assert_eq!(e("'$(Off)' != ''"), Some(false));
            assert_eq!(e("'$(On)' == 'true' and '$(Off)' == 'true'"), Some(false));
            assert_eq!(
                e("'$(On)' == 'true' AND ('$(Off)' == '' or '$(X)' == 'y')"),
                Some(true)
            );
            assert_eq!(e("!('$(Off)' == 'true')"), Some(true));
            assert_eq!(e("$(On)"), Some(true));
            assert_eq!(e("'$(Ver)' == '1'"), Some(true));
            // As MSBuild compares: what it gives for each was tried.
            for (c, want) in [
                ("'true' == 'on'", true),
                ("'yes' == 'True'", true),
                ("'$(On)' == '!off'", true),
                ("'!no' == 'on'", true),
                ("'!true' == 'no'", true),
                ("'!yes' == 'FALSE'", true),
                ("'!on' == '!true'", true),
                ("'off' == '!false'", false),
                ("'true' == '1'", false),
                ("'! off' == 'true'", false),
                ("' true ' == 'true'", false),
                ("'$(Off)' == 'false'", false),
                ("'$(Off)' == ' '", false),
                ("true == yes", true),
                ("yes", true),
                ("'on'", true),
                ("!off", true),
                ("'!on'", false),
                ("'1.0' == '1'", true),
                ("'1.' == '+1'", true),
                ("'-1' == '-1.0'", true),
                ("'0x10' == '16'", true),
                ("'0xffffffff' == '-1'", true),
                ("'1e2' == '100'", false),
                ("' 1' == '1'", false),
                ("'1.0.0' == '1'", false),
                ("'inf' == 'infinity'", false),
                ("'a' == 'A'", true),
                ("'\u{c9}' == '\u{e9}'", true),
                ("'\u{df}' == 'SS'", false),
                // `!` is of the operand, not of the comparison.
                ("!'$(On)' == 'false'", true),
                ("!'$(On)' != 'true'", true),
                ("!!'$(On)'", true),
                ("('a' == 'b') == 'false'", true),
                // An escape is the character.
                ("'%41' == 'a'", true),
                // Methods of a value that is known.
                ("$(Ver.StartsWith('1.'))", true),
                ("!$(Ver.EndsWith(`1`))", true),
                ("$(Ver.Contains(\"x\"))", false),
                ("'$(Ver.Contains(`.`))' == 'true'", true),
                ("$(Off.Contains('a'))", false),
            ] {
                assert_eq!(e(c), Some(want), "{c}");
            }
            assert_eq!(e("'maybe'"), None);
            // Undecided: an unknown property, unless the rest decides.
            assert_eq!(e("'$(X)' == 'true'"), None);
            assert_eq!(e("'$(X)' == 'true' and '$(Off)' == 'true'"), Some(false));
            assert_eq!(e("'$(X)' == 'true' or '$(On)' == 'true'"), Some(true));
            // Whether a file exists is not known here, and need not be.
            assert_eq!(e("'$(Off)' == 'true' and Exists('a')"), Some(false));
            let there = |c: &str| eval(c, &props, &|p| (p == "a").then_some(true));
            assert_eq!(there("Exists('a') And '$(On)' == 'true'"), Some(true));
            assert_eq!(there("!exists( 'a' )"), Some(false));
            assert_eq!(there("Exists('b')"), None);
            // Outside the subset: never decided.
            for c in [
                "Exists('$(Off)')",
                "'$([System.IO.Path]::Combine($(Off)))' == ''",
                "'@(Compile)' == ''",
                "'%(Identity)' == ''",
                "'$(Ver)' < '2'",
                "'$(Off)' ==",
                "('$(Off)' == ''",
                "'unterminated",
                "$(Off.Length) == 0",
                "$(X.Contains('a'))",
                "$(Ver.Contains('$(X)'))",
                "$(Ver.Contains(''))",
                "$(Ver.StartsWith('1', StringComparison.Ordinal))",
                "$(Ver.Contains('1').ToString())",
                "!'$(Ver)' == 'false'",
            ] {
                assert_eq!(e(c), None, "{c}");
            }
        }
    }
}

mod toml_lite {
    use std::collections::HashMap;

    /// A TOML value. Strings, arrays and tables are structured; numbers,
    /// booleans and dates are kept as raw text in `Other`. Each carries the
    /// 1-based line it starts on.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Value {
        Str(String, u32),
        Arr(Vec<Value>, u32),
        Table(Table, u32),
        Other(String, u32),
    }

    /// The keys of a table in the order of the file.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Table {
        entries: Vec<(String, Value)>,
        /// Where each key is, once there are more than [`FEW`]: repository
        /// content is untrusted, and a table can have as many as it likes.
        index: HashMap<String, usize>,
    }

    /// So many keys are compared one by one.
    const FEW: usize = 8;

    impl Table {
        fn find(&self, key: &str) -> Option<usize> {
            if self.index.is_empty() {
                crate::work::step(self.entries.len() + key.len());
                return self.entries.iter().position(|(k, _)| k == key);
            }
            crate::work::step(1 + key.len());
            self.index.get(key).copied()
        }

        /// Add `key`, which is not there yet, and say where it is.
        fn push(&mut self, key: &str, v: Value) -> usize {
            let at = self.entries.len();
            self.entries.push((key.to_string(), v));
            if at == FEW {
                let all = self.entries.iter().enumerate();
                self.index = all.map(|(i, (k, _))| (k.clone(), i)).collect();
            } else if at > FEW {
                self.index.insert(key.to_string(), at);
            }
            at
        }
    }

    impl Value {
        pub fn line(&self) -> u32 {
            match self {
                Value::Str(_, l) | Value::Arr(_, l) | Value::Table(_, l) | Value::Other(_, l) => *l,
            }
        }

        pub fn as_str(&self) -> Option<&str> {
            match self {
                Value::Str(s, _) => Some(s),
                _ => None,
            }
        }

        pub fn as_arr(&self) -> Option<&[Value]> {
            match self {
                Value::Arr(v, _) => Some(v),
                _ => None,
            }
        }

        pub fn as_table(&self) -> Option<&[(String, Value)]> {
            match self {
                Value::Table(t, _) => Some(&t.entries),
                _ => None,
            }
        }

        pub fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Table(t, _) => t.entries.get(t.find(key)?).map(|(_, v)| v),
                _ => None,
            }
        }

        pub fn path(&self, keys: &[&str]) -> Option<&Value> {
            keys.iter().try_fold(self, |v, k| v.get(k))
        }

        pub fn is_true(&self) -> bool {
            matches!(self, Value::Other(s, _) if s == "true")
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ErrKind {
        Syntax,
        Depth,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Error {
        pub line: u32,
        pub kind: ErrKind,
        pub msg: String,
    }

    const MAX_ERRORS: usize = 20;

    struct P<'a> {
        b: &'a [u8],
        s: &'a str,
        pos: usize,
        line: u32,
        max_depth: usize,
    }

    /// Parse `src`. Errors are collected and the parser resynchronizes at the
    /// next table header; whatever parsed is returned.
    pub fn parse(src: &str, max_depth: usize) -> (Value, Vec<Error>) {
        let mut p = P {
            b: src.as_bytes(),
            s: src,
            pos: 0,
            line: 1,
            max_depth,
        };
        let mut root = Table::default();
        let mut current: Vec<String> = Vec::new();
        let mut errors = Vec::new();
        loop {
            // The name of a table can be long and many keys can stand below
            // it, so it is looked up once for all of them.
            let res = match navigate(&mut root, &current, p.line) {
                Ok(table) => p.keys_of(table),
                Err(m) => Err(p.err(m)),
            };
            let res = match res {
                Ok(()) if p.peek().is_none() => break,
                Ok(()) => p.header(&mut root).map(|path| current = path),
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                errors.push(e);
                if errors.len() >= MAX_ERRORS {
                    break;
                }
                p.recover();
            }
        }
        (Value::Table(root, 1), errors)
    }

    fn bare(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
    }

    impl P<'_> {
        fn err(&self, msg: impl Into<String>) -> Error {
            Error {
                line: self.line,
                kind: ErrKind::Syntax,
                msg: msg.into(),
            }
        }

        fn peek(&self) -> Option<u8> {
            self.b.get(self.pos).copied()
        }

        fn peek_at(&self, k: usize) -> Option<u8> {
            self.b.get(self.pos + k).copied()
        }

        fn bump(&mut self) -> Option<u8> {
            let c = self.peek()?;
            self.pos += 1;
            if c == b'\n' {
                self.line += 1;
            }
            Some(c)
        }

        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t')) {
                self.pos += 1;
            }
        }

        fn skip_comment(&mut self) {
            if self.peek() == Some(b'#') {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.pos += 1;
                }
            }
        }

        fn skip_ws_nl_comments(&mut self) {
            loop {
                match self.peek() {
                    Some(b' ' | b'\t' | b'\r' | b'\n') => {
                        self.bump();
                    }
                    Some(b'#') => self.skip_comment(),
                    _ => break,
                }
            }
        }

        fn expect_eol(&mut self) -> Result<(), Error> {
            self.skip_ws();
            self.skip_comment();
            match self.peek() {
                None => Ok(()),
                Some(b'\n') => {
                    self.bump();
                    Ok(())
                }
                Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                    self.pos += 1;
                    self.bump();
                    Ok(())
                }
                _ => Err(self.err("expected end of line")),
            }
        }

        /// Skip to the next line that starts with `[`.
        fn recover(&mut self) {
            loop {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.pos += 1;
                }
                if self.bump().is_none() {
                    return;
                }
                self.skip_ws();
                if matches!(self.peek(), None | Some(b'[')) {
                    return;
                }
            }
        }

        fn expect(&mut self, c: u8) -> Result<(), Error> {
            if self.peek() == Some(c) {
                self.bump();
                Ok(())
            } else {
                Err(self.err(format!("expected '{}'", c as char)))
            }
        }

        fn key(&mut self) -> Result<Vec<String>, Error> {
            let mut parts = Vec::new();
            loop {
                self.skip_ws();
                let part = match self.peek() {
                    Some(b'"') => {
                        self.bump();
                        self.basic(false)?
                    }
                    Some(b'\'') => {
                        self.bump();
                        self.literal(false)?
                    }
                    Some(c) if bare(c) => {
                        let start = self.pos;
                        while self.peek().is_some_and(bare) {
                            self.pos += 1;
                        }
                        self.s.get(start..self.pos).unwrap_or("").to_string()
                    }
                    _ => return Err(self.err("expected a key")),
                };
                parts.push(part);
                if parts.len() > self.max_depth {
                    return Err(Error {
                        kind: ErrKind::Depth,
                        ..self.err("dotted key too deep")
                    });
                }
                self.skip_ws();
                if self.peek() == Some(b'.') {
                    self.bump();
                    continue;
                }
                return Ok(parts);
            }
        }

        fn header(&mut self, root: &mut Table) -> Result<Vec<String>, Error> {
            let line = self.line;
            self.expect(b'[')?;
            let array = self.peek() == Some(b'[');
            if array {
                self.bump();
            }
            let keys = self.key()?;
            self.skip_ws();
            self.expect(b']')?;
            if array {
                self.expect(b']')?;
            }
            self.expect_eol()?;
            if array {
                let Some((last, parent)) = keys.split_last() else {
                    return Err(self.err("empty table header"));
                };
                let t = navigate(root, parent, line).map_err(|m| self.err(m))?;
                let fresh = Value::Table(Table::default(), line);
                match t.find(last).map(|i| &mut t.entries[i].1) {
                    Some(Value::Arr(items, _)) => items.push(fresh),
                    Some(_) => return Err(self.err(format!("{last} is not an array of tables"))),
                    None => {
                        t.push(last, Value::Arr(vec![fresh], line));
                    }
                }
            } else {
                navigate(root, &keys, line).map_err(|m| self.err(m))?;
            }
            Ok(keys)
        }

        /// The keys up to the next header or the end.
        fn keys_of(&mut self, table: &mut Table) -> Result<(), Error> {
            loop {
                self.skip_ws_nl_comments();
                if matches!(self.peek(), None | Some(b'[')) {
                    return Ok(());
                }
                self.key_value(table)?;
            }
        }

        fn key_value(&mut self, table: &mut Table) -> Result<(), Error> {
            let line = self.line;
            let keys = self.key()?;
            self.skip_ws();
            self.expect(b'=')?;
            self.skip_ws();
            let v = self.value(1)?;
            self.expect_eol()?;
            insert(table, &keys, v, line).map_err(|m| self.err(m))
        }

        fn value(&mut self, depth: usize) -> Result<Value, Error> {
            if depth > self.max_depth {
                return Err(Error {
                    kind: ErrKind::Depth,
                    ..self.err(format!("nesting deeper than {}", self.max_depth))
                });
            }
            let line = self.line;
            match self.peek() {
                Some(b'"') => {
                    if self.peek_at(1) == Some(b'"') && self.peek_at(2) == Some(b'"') {
                        self.pos += 3;
                        self.trim_leading_newline();
                        Ok(Value::Str(self.basic(true)?, line))
                    } else {
                        self.bump();
                        Ok(Value::Str(self.basic(false)?, line))
                    }
                }
                Some(b'\'') => {
                    if self.peek_at(1) == Some(b'\'') && self.peek_at(2) == Some(b'\'') {
                        self.pos += 3;
                        self.trim_leading_newline();
                        Ok(Value::Str(self.literal(true)?, line))
                    } else {
                        self.bump();
                        Ok(Value::Str(self.literal(false)?, line))
                    }
                }
                Some(b'[') => {
                    self.bump();
                    let mut items = Vec::new();
                    loop {
                        self.skip_ws_nl_comments();
                        if self.peek() == Some(b']') {
                            self.bump();
                            break;
                        }
                        items.push(self.value(depth + 1)?);
                        self.skip_ws_nl_comments();
                        match self.peek() {
                            Some(b',') => {
                                self.bump();
                            }
                            Some(b']') => {
                                self.bump();
                                break;
                            }
                            _ => return Err(self.err("expected ',' or ']' in array")),
                        }
                    }
                    Ok(Value::Arr(items, line))
                }
                Some(b'{') => {
                    self.bump();
                    let mut entries = Table::default();
                    loop {
                        self.skip_ws_nl_comments();
                        if self.peek() == Some(b'}') {
                            self.bump();
                            break;
                        }
                        let kline = self.line;
                        let keys = self.key()?;
                        self.skip_ws();
                        self.expect(b'=')?;
                        self.skip_ws();
                        let v = self.value(depth + 1)?;
                        insert(&mut entries, &keys, v, kline).map_err(|m| self.err(m))?;
                        self.skip_ws_nl_comments();
                        match self.peek() {
                            Some(b',') => {
                                self.bump();
                            }
                            Some(b'}') => {
                                self.bump();
                                break;
                            }
                            _ => return Err(self.err("expected ',' or '}' in inline table")),
                        }
                    }
                    Ok(Value::Table(entries, line))
                }
                None => Err(self.err("expected a value")),
                Some(_) => {
                    let start = self.pos;
                    while let Some(c) = self.peek() {
                        if matches!(c, b',' | b']' | b'}' | b'#' | b'\n' | b'\r') {
                            break;
                        }
                        self.pos += 1;
                    }
                    let raw = self.s.get(start..self.pos).unwrap_or("").trim();
                    if raw.is_empty() {
                        return Err(self.err("expected a value"));
                    }
                    Ok(Value::Other(raw.to_string(), line))
                }
            }
        }

        fn trim_leading_newline(&mut self) {
            if self.peek() == Some(b'\n') {
                self.bump();
            } else if self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
                self.pos += 1;
                self.bump();
            }
        }

        fn hex(&mut self, n: usize) -> Result<char, Error> {
            let digits = self
                .s
                .get(self.pos..self.pos + n)
                .ok_or_else(|| self.err("short unicode escape"))?;
            let code =
                u32::from_str_radix(digits, 16).map_err(|_| self.err("bad unicode escape"))?;
            self.pos += n;
            char::from_u32(code).ok_or_else(|| self.err("invalid unicode scalar"))
        }

        fn basic(&mut self, multi: bool) -> Result<String, Error> {
            let mut out: Vec<u8> = Vec::new();
            loop {
                let c = self.bump().ok_or_else(|| self.err("unterminated string"))?;
                match c {
                    b'"' => {
                        if !multi {
                            break;
                        }
                        if self.peek() == Some(b'"') && self.peek_at(1) == Some(b'"') {
                            self.pos += 2;
                            // Up to two quotes may precede the closing delimiter.
                            let mut extra = 0;
                            while self.peek() == Some(b'"') && extra < 2 {
                                out.push(b'"');
                                self.pos += 1;
                                extra += 1;
                            }
                            break;
                        }
                        out.push(b'"');
                    }
                    b'\\' => {
                        let e = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                        match e {
                            b'n' => out.push(b'\n'),
                            b't' => out.push(b'\t'),
                            b'r' => out.push(b'\r'),
                            b'b' => out.push(0x08),
                            b'f' => out.push(0x0c),
                            b'e' => out.push(0x1b),
                            b'"' | b'\\' => out.push(e),
                            b'u' | b'U' => {
                                let ch = self.hex(if e == b'u' { 4 } else { 8 })?;
                                let mut buf = [0u8; 4];
                                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            b' ' | b'\t' | b'\r' | b'\n' if multi => {
                                // Line-ending backslash: trim whitespace and newlines.
                                while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                                    self.bump();
                                }
                            }
                            _ => return Err(self.err("invalid escape")),
                        }
                    }
                    b'\n' if !multi => return Err(self.err("newline in string")),
                    _ => out.push(c),
                }
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        }

        fn literal(&mut self, multi: bool) -> Result<String, Error> {
            let mut out: Vec<u8> = Vec::new();
            loop {
                let c = self.bump().ok_or_else(|| self.err("unterminated string"))?;
                match c {
                    b'\'' => {
                        if !multi {
                            break;
                        }
                        if self.peek() == Some(b'\'') && self.peek_at(1) == Some(b'\'') {
                            self.pos += 2;
                            let mut extra = 0;
                            while self.peek() == Some(b'\'') && extra < 2 {
                                out.push(b'\'');
                                self.pos += 1;
                                extra += 1;
                            }
                            break;
                        }
                        out.push(b'\'');
                    }
                    b'\n' if !multi => return Err(self.err("newline in string")),
                    _ => out.push(c),
                }
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        }
    }

    /// The table at `keys` (creating tables; the last element of an array
    /// of tables stands for the array).
    fn navigate<'t>(
        table: &'t mut Table,
        keys: &[String],
        line: u32,
    ) -> Result<&'t mut Table, String> {
        let Some((first, rest)) = keys.split_first() else {
            return Ok(table);
        };
        let idx = match table.find(first) {
            Some(i) => i,
            None => table.push(first, Value::Table(Table::default(), line)),
        };
        match &mut table.entries[idx].1 {
            Value::Table(t, _) => navigate(t, rest, line),
            Value::Arr(items, _) => match items.last_mut() {
                Some(Value::Table(t, _)) => navigate(t, rest, line),
                _ => Err(format!("{first} is not a table")),
            },
            _ => Err(format!("{first} is not a table")),
        }
    }

    fn insert(table: &mut Table, keys: &[String], v: Value, line: u32) -> Result<(), String> {
        let Some((first, rest)) = keys.split_first() else {
            return Err("empty key".into());
        };
        if rest.is_empty() {
            if table.find(first).is_some() {
                return Err(format!("duplicate key {first}"));
            }
            table.push(first, v);
            return Ok(());
        }
        let t = navigate(table, std::slice::from_ref(first), line)?;
        insert(t, rest, v, line)
    }
}

// ---------------------------------------------------------------------------
// A bounded XML subset (elements, attributes, text, comments, CDATA).
// ---------------------------------------------------------------------------

mod xml_lite {
    /// An element. Names are lowercased local names (MSBuild is
    /// case-insensitive); attribute names likewise.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Elem {
        pub name: String,
        pub attrs: Vec<(String, String)>,
        /// 1-based line of each attribute in `attrs` (a start tag may span
        /// lines: `<ProjectReference\n    Include="...">`).
        pub attr_lines: Vec<u32>,
        pub children: Vec<usize>,
        pub text: String,
        pub line: u32,
    }

    impl Elem {
        pub fn attr(&self, name: &str) -> Option<&str> {
            self.attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }

        /// The line of attribute `name`.
        pub fn attr_line(&self, name: &str) -> Option<u32> {
            let i = self.attrs.iter().position(|(k, _)| k == name)?;
            self.attr_lines.get(i).copied()
        }
    }

    /// Element arena; index 0 is the document node.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Doc {
        pub elems: Vec<Elem>,
    }

    impl Doc {
        pub fn root(&self) -> Option<&Elem> {
            let i = *self.elems.first()?.children.first()?;
            self.elems.get(i)
        }

        pub fn children<'d>(&'d self, e: &'d Elem) -> impl Iterator<Item = &'d Elem> + 'd {
            e.children.iter().filter_map(|&i| self.elems.get(i))
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ErrKind {
        Syntax,
        Depth,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Error {
        pub line: u32,
        pub kind: ErrKind,
        pub msg: String,
    }

    fn find(b: &[u8], from: usize, pat: &[u8]) -> Option<usize> {
        b.get(from..)?
            .windows(pat.len())
            .position(|w| w == pat)
            .map(|i| i + from)
    }

    fn local_lower(name: &str) -> String {
        name.rsplit(':').next().unwrap_or(name).to_ascii_lowercase()
    }

    pub fn decode(s: &str) -> String {
        if !s.contains('&') {
            return s.to_string();
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find('&') {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            let semi = tail.find(';').filter(|&j| j <= 12);
            let decoded = semi.and_then(|j| {
                let ent = &tail[1..j];
                let ch = match ent {
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => ent
                        .strip_prefix("#x")
                        .or_else(|| ent.strip_prefix("#X"))
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                        .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                        .and_then(char::from_u32),
                }?;
                Some((ch, j + 1))
            });
            match decoded {
                Some((ch, len)) => {
                    out.push(ch);
                    rest = &tail[len..];
                }
                None => {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    struct Cursor<'a> {
        b: &'a [u8],
        s: &'a str,
        pos: usize,
        line: u32,
    }

    impl Cursor<'_> {
        fn advance_to(&mut self, to: usize) {
            let to = to.min(self.b.len());
            if to > self.pos {
                let n = self.b[self.pos..to].iter().filter(|&&c| c == b'\n').count();
                self.line = self
                    .line
                    .saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
                self.pos = to;
            }
        }

        fn err(&self, msg: impl Into<String>) -> Error {
            Error {
                line: self.line,
                kind: ErrKind::Syntax,
                msg: msg.into(),
            }
        }

        fn slice(&self, a: usize, b: usize) -> Result<&str, Error> {
            self.s.get(a..b).ok_or_else(|| self.err("bad slice"))
        }
    }

    /// Parse `src` into an element tree. Nesting beyond `max_depth` or more
    /// than `max_elems` elements is an error.
    pub fn parse(src: &str, max_depth: usize, max_elems: usize) -> Result<Doc, Error> {
        let mut c = Cursor {
            b: src.as_bytes(),
            s: src,
            pos: 0,
            line: 1,
        };
        let mut elems = vec![Elem::default()];
        let mut stack: Vec<usize> = vec![0];
        while c.pos < c.b.len() {
            let b = c.b;
            if b[c.pos] != b'<' {
                let end = find(b, c.pos, b"<").unwrap_or(b.len());
                let text = c.slice(c.pos, end)?;
                if let Some(&top) = stack.last() {
                    if top != 0 {
                        elems[top].text.push_str(&decode(text));
                    }
                }
                c.advance_to(end);
                continue;
            }
            let rest = &b[c.pos..];
            if rest.starts_with(b"<!--") {
                let end =
                    find(b, c.pos + 4, b"-->").ok_or_else(|| c.err("unterminated comment"))?;
                c.advance_to(end + 3);
            } else if rest.starts_with(b"<![CDATA[") {
                let end = find(b, c.pos + 9, b"]]>").ok_or_else(|| c.err("unterminated CDATA"))?;
                let text = c.slice(c.pos + 9, end)?.to_string();
                if let Some(&top) = stack.last() {
                    if top != 0 {
                        elems[top].text.push_str(&text);
                    }
                }
                c.advance_to(end + 3);
            } else if rest.starts_with(b"<?") {
                let end = find(b, c.pos + 2, b"?>")
                    .ok_or_else(|| c.err("unterminated processing instruction"))?;
                c.advance_to(end + 2);
            } else if rest.starts_with(b"<!") {
                let end =
                    find(b, c.pos + 2, b">").ok_or_else(|| c.err("unterminated declaration"))?;
                if c.slice(c.pos, end)?.contains('[') {
                    return Err(c.err("DTD internal subsets are not supported"));
                }
                c.advance_to(end + 1);
            } else if rest.starts_with(b"</") {
                let end =
                    find(b, c.pos + 2, b">").ok_or_else(|| c.err("unterminated closing tag"))?;
                let name = local_lower(c.slice(c.pos + 2, end)?.trim());
                if stack.len() <= 1 {
                    return Err(c.err(format!("unexpected closing tag </{name}>")));
                }
                let top = stack.pop().unwrap_or(0);
                if elems[top].name != name {
                    return Err(c.err(format!("</{name}> closes <{}>", elems[top].name)));
                }
                c.advance_to(end + 1);
            } else {
                let line = c.line;
                let mut i = c.pos + 1;
                let ns = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'/' && b[i] != b'>' {
                    i += 1;
                }
                let name = local_lower(c.slice(ns, i)?);
                if name.is_empty() {
                    return Err(c.err("empty tag name"));
                }
                let mut attrs = Vec::new();
                let mut attr_lines = Vec::new();
                let (mut aline, mut scanned) = (line, c.pos);
                let self_close;
                loop {
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    match b.get(i) {
                        None => return Err(c.err("unterminated tag")),
                        Some(b'>') => {
                            self_close = false;
                            i += 1;
                            break;
                        }
                        Some(b'/') if b.get(i + 1) == Some(&b'>') => {
                            self_close = true;
                            i += 2;
                            break;
                        }
                        Some(_) => {}
                    }
                    let an = i;
                    while i < b.len()
                        && !b[i].is_ascii_whitespace()
                        && !matches!(b[i], b'=' | b'>' | b'/')
                    {
                        i += 1;
                    }
                    let aname = local_lower(c.slice(an, i)?);
                    let skipped = b.get(scanned..an).unwrap_or_default();
                    let nl = skipped.iter().filter(|&&x| x == b'\n').count();
                    aline = aline.saturating_add(u32::try_from(nl).unwrap_or(u32::MAX));
                    scanned = an;
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if b.get(i) != Some(&b'=') || aname.is_empty() {
                        return Err(c.err(format!("malformed attribute in <{name}>")));
                    }
                    i += 1;
                    while i < b.len() && b[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let q = match b.get(i) {
                        Some(&q @ (b'"' | b'\'')) => q,
                        _ => return Err(c.err(format!("unquoted attribute in <{name}>"))),
                    };
                    let vend = find(b, i + 1, &[q])
                        .ok_or_else(|| c.err("unterminated attribute value"))?;
                    let val = decode(c.slice(i + 1, vend)?);
                    attrs.push((aname, val));
                    attr_lines.push(aline);
                    i = vend + 1;
                }
                if elems.len() >= max_elems {
                    return Err(c.err(format!("more than {max_elems} elements")));
                }
                let idx = elems.len();
                elems.push(Elem {
                    name,
                    attrs,
                    attr_lines,
                    children: Vec::new(),
                    text: String::new(),
                    line,
                });
                let parent = stack.last().copied().unwrap_or(0);
                elems[parent].children.push(idx);
                if !self_close {
                    if stack.len() > max_depth {
                        return Err(Error {
                            kind: ErrKind::Depth,
                            ..c.err(format!("nesting deeper than {max_depth}"))
                        });
                    }
                    stack.push(idx);
                }
                c.advance_to(i);
            }
        }
        if stack.len() > 1 {
            return Err(c.err("unclosed element at end of file"));
        }
        Ok(Doc { elems })
    }
}

/// The `published_form` of a `pyproject.toml`'s publishable rows
/// ([`crate::published`]): a static PEP 621 `[project]` table is
/// `confirmed`; `dynamic` dependencies are `dynamic_metadata`; a file that
/// does not parse, or whose rows may come from a Poetry table, is not
/// settled.
pub(crate) fn pyproject_published(text: &str, max_depth: usize) -> crate::model::Published {
    use crate::model::{Published, published_why as why};
    let (root, errs) = toml_lite::parse(text, max_depth);
    if !errs.is_empty() {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    }
    let Some(project) = root.get("project") else {
        return Published::unchecked(why::NOT_COMPUTED, Vec::new());
    };
    let dynamic = project
        .get("dynamic")
        .and_then(|v| v.as_arr())
        .unwrap_or(&[])
        .iter()
        .any(|v| matches!(v.as_str(), Some("dependencies" | "optional-dependencies")));
    if dynamic {
        Published::unchecked(why::DYNAMIC_METADATA, Vec::new())
    } else if root.path(&["tool", "poetry", "dependencies"]).is_some() {
        Published::unchecked(why::NOT_COMPUTED, Vec::new())
    } else {
        Published::confirmed(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotId;

    fn snap() -> SnapshotId {
        SnapshotId {
            repo_id: "example.com/r".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".repeat(40),
        }
    }

    fn file(path: &str, text: &str) -> SourceFile {
        SourceFile {
            path: path.into(),
            blob_oid: format!("{:040}", path.len()),
            kind: if path.ends_with(".lock") || path.ends_with("lock.json") {
                FileKind::Lockfile
            } else {
                FileKind::Manifest
            },
            bytes: text.as_bytes().to_vec(),
        }
    }

    fn run_with(files: &[SourceFile], limits: &Limits) -> ParseOutput {
        let s = snap();
        PythonDotnetParser.parse(&ParseInput {
            snapshot: &s,
            files,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits,
        })
    }

    fn run(files: &[SourceFile]) -> ParseOutput {
        run_with(files, &Limits::DEFAULT)
    }

    fn dep<'o>(o: &'o ParseOutput, eco: Ecosystem, name: &str) -> Vec<&'o Dependency> {
        let c = Coordinate::new(eco, name);
        o.dependencies
            .iter()
            .filter(|d| d.coordinate == c)
            .collect()
    }

    fn one<'o>(o: &'o ParseOutput, eco: Ecosystem, name: &str, src: DepSource) -> &'o Dependency {
        let v: Vec<_> = dep(o, eco, name)
            .into_iter()
            .filter(|d| d.source == src)
            .collect();
        assert_eq!(v.len(), 1, "{name} {src:?}: {v:#?}");
        v[0]
    }

    fn pubs(o: &ParseOutput) -> Vec<String> {
        o.publications
            .iter()
            .map(|p| p.coordinate.to_string())
            .collect()
    }

    #[test]
    fn pep508_direct_references_are_not_registry_packages() {
        let o = run(&[file(
            "pyproject.toml",
            "[project]\nname = \"x\"\ndependencies = [\n  \"evil @ file:///etc/passwd\",\n  \"pylib @ git+https://github.com/o/pylib.git@v1.2#egg=pylib\",\n  \"tar @ https://example.com/tar-1.0.tar.gz\",\n]\n",
        )]);
        let reason = |n: &str| match &one(&o, Ecosystem::Pypi, n, DepSource::Declared).target {
            Resolution::Unresolved { reason } => reason.clone(),
            t => panic!("{n}: {t:?}"),
        };
        assert!(reason("evil").starts_with("local file URL dependency"));
        assert_eq!(
            reason("pylib"),
            "git dependency: https://github.com/o/pylib.git"
        );
        assert!(reason("tar").starts_with("direct URL dependency"));
    }

    #[test]
    fn compiled_requirements_pins_are_locked_not_declared() {
        // pip-compile output: direct inputs carry `# via ... (pyproject.toml)`
        // or `# via -r`, everything else is a transitive pin.
        let compiled = "#\n# This file is autogenerated by pip-compile with Python 3.11\n# by the following command:\n#\n#    pip-compile --resolver=backtracking pyproject.toml\n#\namqp==5.1.1\n    # via kombu\ncelery[redis]==5.2.7\n    # via flask-example-celery (pyproject.toml)\nclick==8.1.3\n    # via\n    #   celery\n    #   click-didyoumean\nflask==2.3.2\n    # via flask-example-celery (pyproject.toml)\nkombu==5.2.4  # via celery\nrich==13.0.0  # via -r requirements.in\n";
        let o = run(&[
            file(
                "examples/celery/pyproject.toml",
                "[project]\nname = \"flask-example-celery\"\ndependencies = [\"flask\", \"celery[redis]\"]\n",
            ),
            file("examples/celery/requirements.txt", compiled),
        ]);
        let req = |name: &str| -> &Dependency {
            dep(&o, Ecosystem::Pypi, name)
                .into_iter()
                .find(|d| d.provenance.path == "examples/celery/requirements.txt")
                .unwrap_or_else(|| panic!("{name}"))
        };
        for pin in ["amqp", "click", "kombu"] {
            let d = req(pin);
            assert_eq!(d.source, DepSource::Locked, "{pin}");
            assert!(
                d.locked_version.is_some() && d.constraint.is_none(),
                "{pin}"
            );
        }
        assert_eq!(req("kombu").locked_version.as_deref(), Some("5.2.4"));
        for direct in ["celery", "flask", "rich"] {
            assert_eq!(req(direct).source, DepSource::Declared, "{direct}");
        }

        // libuv docs/requirements.txt: no header, `# primary` then
        // `# dependencies` sections.
        let o = run(&[file(
            "docs/requirements.txt",
            "# primary\nfuro==2024.8.6\nSphinx==7.0.1\n\n# dependencies\ncertifi==2025.1.31\nrequests==2.32.3\n",
        )]);
        assert_eq!(
            one(&o, Ecosystem::Pypi, "furo", DepSource::Declared)
                .provenance
                .line,
            Some(2)
        );
        one(&o, Ecosystem::Pypi, "sphinx", DepSource::Declared);
        let r = one(&o, Ecosystem::Pypi, "requests", DepSource::Locked);
        assert_eq!(r.locked_version.as_deref(), Some("2.32.3"));

        // Neither a header nor a `# via` on every requirement: noted, once.
        let notes = |text: &str| -> Vec<Option<u32>> {
            run(&[file("requirements.txt", text)])
                .diagnostics
                .iter()
                .filter(|d| d.message.contains("may not list every package"))
                .map(|d| d.provenance.line)
                .collect()
        };
        assert_eq!(notes(compiled), []);
        assert_eq!(
            notes("a==1  # via b\nb==1\n    # via\n    #   -r x.in\n"),
            []
        );
        assert_eq!(notes("a==1\n    # via b\nb==1\nc==1\n"), [Some(3)]);
        assert_eq!(notes("a==1\nb==1\n    # via a\n"), [Some(1)]);
        assert_eq!(notes("# via our mirror\na==1\n"), [Some(2)]);
        assert_eq!(notes("# direct\na>=1\n# dependencies\nb==1\n"), [Some(4)]);
        assert_eq!(notes("a==1\nb==1\n"), []);

        // A small hand-pinned file stays declared.
        let o = run(&[file(
            "requirements.txt",
            "flask==2.0\n# dependencies\nclick==8.0\n",
        )]);
        one(&o, Ecosystem::Pypi, "flask", DepSource::Declared);
        one(&o, Ecosystem::Pypi, "click", DepSource::Declared);
    }

    #[test]
    fn rows_from_different_files_and_lines_never_merge() {
        // flask examples/celery: a bare pyproject dependency and a pin in a
        // hand-written requirements file of the same module.
        let o = run(&[
            file(
                "examples/celery/pyproject.toml",
                "[project]\nname = \"flask-example-celery\"\ndependencies = [\"flask\", \"celery[redis]\"]\n",
            ),
            file(
                "examples/celery/requirements.txt",
                "flask==2.3.2\ncelery[redis]==5.2.7\n",
            ),
        ]);
        for (name, pin, line) in [("flask", "==2.3.2", 1), ("celery", "==5.2.7", 2)] {
            let mut rows: Vec<_> = dep(&o, Ecosystem::Pypi, name)
                .iter()
                .map(|d| {
                    (
                        d.provenance.path.clone(),
                        d.provenance.line,
                        d.constraint.as_ref().map(|c| c.raw.clone()),
                    )
                })
                .collect();
            rows.sort();
            assert_eq!(
                rows,
                [
                    ("examples/celery/pyproject.toml".to_string(), Some(3), None),
                    (
                        "examples/celery/requirements.txt".to_string(),
                        Some(line),
                        Some(pin.to_string())
                    ),
                ],
                "{name}"
            );
        }

        // psf/requests: an optional extra and a dependency group both name
        // chardet; requirements-dev.txt repeats the test group's names.
        let o = run(&[
            file(
                "pyproject.toml",
                "[project]\nname = \"requests\"\ndependencies = [\"idna\"]\n[project.optional-dependencies]\nuse_chardet_on_py3 = [\"chardet>=3.0.2,<8\"]\n[dependency-groups]\ntest = [\"pytest\", \"trustme\"]\ntypecheck = [\"chardet\"]\n",
            ),
            file(
                "requirements-dev.txt",
                "-e .[socks]\npytest>=2.8.0,<10\npytest-cov\ntrustme\nwheel\n",
            ),
        ]);
        let chardet: Vec<_> = dep(&o, Ecosystem::Pypi, "chardet")
            .iter()
            .map(|d| (d.provenance.line, d.scope))
            .collect();
        assert_eq!(chardet, [(Some(5), Scope::Optional), (Some(8), Scope::Dev)]);
        let pytest: Vec<_> = dep(&o, Ecosystem::Pypi, "pytest")
            .iter()
            .map(|d| {
                (
                    d.provenance.path.as_str(),
                    d.constraint.as_ref().map(|c| c.raw.as_str()),
                )
            })
            .collect();
        assert_eq!(
            pytest,
            [
                ("pyproject.toml", None),
                ("requirements-dev.txt", Some(">=2.8.0,<10"))
            ]
        );
        for n in ["pytest-cov", "trustme", "wheel"] {
            assert!(
                dep(&o, Ecosystem::Pypi, n)
                    .iter()
                    .any(|d| d.provenance.path == "requirements-dev.txt"),
                "{n}"
            );
        }
    }

    #[test]
    fn modules_and_packages_cite_their_name_line() {
        let spec = [
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"hatchling\"]\n\n[project]\nversion = \"1.0\"\nname = \"Demo_Pkg\"\ndependencies = [\"requests>=2\"]\n",
            ),
            (
                "src/Lib/Lib.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <PackageId>Acme.Lib</PackageId>\n    <Version>1.0.0</Version>\n  </PropertyGroup>\n</Project>\n",
            ),
            (
                "src/Plain/Plain.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.3\" />\n  </ItemGroup>\n</Project>\n",
            ),
        ];
        let files: Vec<SourceFile> = spec.iter().map(|(p, t)| file(p, t)).collect();
        let out = run(&files);
        let line = |p: &str| {
            out.modules
                .iter()
                .find(|m| m.manifest_path == p)
                .unwrap_or_else(|| panic!("no module {p}: {:#?}", out.modules))
                .provenance
                .line
        };
        assert_eq!(line("pyproject.toml"), Some(6));
        assert_eq!(line("src/Lib/Lib.csproj"), Some(3));
        // An id that is the file stem has no declaring line.
        assert_eq!(line("src/Plain/Plain.csproj"), None);
        // Plain's package id is its file stem: its publication is file-only.
        let exempt = |name: &str, line: &str| name == "plain" && line.is_empty();
        assert!(crate::audit::assert_cites_name(&spec, &out, exempt) >= 5);
    }

    #[test]
    fn msbuild_references_cite_the_include_line() {
        let spec = [
            (
                "src/Core/Core.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
            ),
            (
                "src/App/App.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference\n      Include=\"../Core/Core.csproj\" />\n    <PackageReference Condition=\"'$(X)' == 'true'\"\n                      Version=\"1.0\"\n                      Include=\"Acme.Tool\" />\n  </ItemGroup>\n</Project>\n",
            ),
        ];
        let files: Vec<SourceFile> = spec.iter().map(|(p, t)| file(p, t)).collect();
        let out = run(&files);
        let line = |name: &str| {
            out.dependencies
                .iter()
                .find(|d| d.coordinate.name == name)
                .unwrap_or_else(|| panic!("no {name}: {:#?}", out.dependencies))
                .provenance
                .line
        };
        assert_eq!(line("core"), Some(4));
        assert_eq!(line("acme.tool"), Some(7));
        let stems = |name: &str, line: &str| line.is_empty() && matches!(name, "core" | "app");
        assert!(crate::audit::assert_cites_name(&spec, &out, stems) >= 2);
    }

    #[test]
    fn detects_python_and_nuget_files() {
        let paths = [
            "pyproject.toml",
            "requirements.txt",
            "docs/requirements-dev.txt",
            "tests/requirements/postgres.txt",
            "uv.lock",
            "src/Polly/Polly.csproj",
            "samples/Intro.VisualBasic/Intro.VisualBasic.vbproj",
            "Directory.Packages.props",
            "eng/Library.targets",
            "notes.txt",
            "setup.py",
            "tests/test_setup.py",
        ];
        let got: Vec<_> = PythonDotnetParser
            .detect(&paths)
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(got.len(), 10);
        assert!(
            !got.iter()
                .any(|p| p == "notes.txt" || p.ends_with("test_setup.py"))
        );
    }

    #[test]
    fn pep508_splits_name_spec_url_marker() {
        let p = parse_pep508("aiosmtpd >= 1.4.5").unwrap();
        assert_eq!(
            (p.name.as_str(), p.spec.as_deref()),
            ("aiosmtpd", Some(">= 1.4.5"))
        );
        let p = parse_pep508("psycopg[binary]>=3.1.12").unwrap();
        assert_eq!(
            (p.name.as_str(), p.spec.as_deref()),
            ("psycopg", Some(">=3.1.12"))
        );
        let p = parse_pep508("gha-update ; python_full_version >= '3.12'").unwrap();
        assert_eq!(p.spec, None);
        assert_eq!(p.marker.as_deref(), Some("python_full_version >= '3.12'"));
        let p = parse_pep508("pylibmc >= 1.7.0; sys_platform != 'win32'").unwrap();
        assert_eq!(p.spec.as_deref(), Some(">= 1.7.0"));
        let p = parse_pep508("foo @ git+https://x/y.git ; python_version<'3'").unwrap();
        assert_eq!(p.url.as_deref(), Some("git+https://x/y.git"));
        assert!(p.marker.is_some());
        let p = parse_pep508("requests (>=2.0,<3)").unwrap();
        assert_eq!(p.spec.as_deref(), Some(">=2.0,<3"));
        assert!(parse_pep508("-e .").is_none());
        assert!(parse_pep508("foo bar").is_none());
        assert!(parse_pep508("foo[unclosed").is_none());
        assert!(parse_pep508("").is_none());
    }

    #[test]
    fn version_grammars() {
        for ok in [">=1.0,<2", "~=0.10.0", "==2.*", "!=1.5", "===1.0", "(>=1)"] {
            assert!(pep440_ok(ok, false), "{ok}");
        }
        for bad in ["1.0", "^1.2", "latest", ">= "] {
            assert!(!pep440_ok(bad, false), "{bad}");
        }
        for ok in ["^1.2", "~1.2", "*", "1.2.3", ">=1,<2", "^1 || ^2"] {
            assert!(pep440_ok(ok, true), "{ok}");
        }
        for ok in [
            "13.0.3",
            "1.0.0-beta.2",
            "1.*",
            "[1.0,2.0)",
            "(,1.0]",
            "[1.0]",
            "[1.0, )",
        ] {
            assert!(nuget_range_ok(ok), "{ok}");
        }
        for bad in ["", "[,]", "(1.0)", "v1", "$(Ver)"] {
            assert!(!nuget_range_ok(bad), "{bad}");
        }
    }

    #[test]
    fn pyproject_pep621_groups_and_build_system() {
        let py = r#"
[project]
name = "Flask_Thing"
version = "3.2.0.dev"
dependencies = [
    "blinker>=1.9.0",
    # a comment inside the array
    "click>=8.1.3",  # trailing
    'markupsafe>=2.1.1',
]

[project.optional-dependencies]
async = ["asgiref>=3.2"]
all = ["flask-thing[async]"]

[dependency-groups]
dev = ["ruff", {include-group = "tests"}]
tests = ["pytest", "python-dotenv"]
cyc-a = [{include-group = "cyc-b"}]
cyc-b = [{include-group = "cyc-a"}, "tox"]

[build-system]
requires = ["flit_core>=3.11,<4"]
build-backend = "flit_core.buildapi"
"#;
        let o = run(&[file("pyproject.toml", py)]);
        assert_eq!(o.modules.len(), 1);
        assert_eq!(o.modules[0].name.as_deref(), Some("Flask_Thing"));
        assert_eq!(pubs(&o), ["pypi:flask-thing"]);
        assert_eq!(o.publications[0].version.as_deref(), Some("3.2.0.dev"));
        assert_eq!(o.publications[0].confidence, Confidence::Exact);
        assert_eq!(o.publications[0].provenance.line, Some(3));
        let b = one(&o, Ecosystem::Pypi, "blinker", DepSource::Declared);
        assert_eq!(b.scope, Scope::Compile);
        assert_eq!(b.provenance.line, Some(6));
        assert_eq!(b.constraint, Some(constraint(">=1.9.0", true)));
        assert_eq!(
            one(&o, Ecosystem::Pypi, "markupsafe", DepSource::Declared).scope,
            Scope::Compile
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "asgiref", DepSource::Declared).scope,
            Scope::Optional
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "ruff", DepSource::Declared).scope,
            Scope::Dev
        );
        // `tests` is included by `dev` but keeps its own (stronger) test scope.
        assert_eq!(
            one(&o, Ecosystem::Pypi, "pytest", DepSource::Declared).scope,
            Scope::Test
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "tox", DepSource::Declared).scope,
            Scope::Dev
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "flit-core", DepSource::Declared).scope,
            Scope::Build
        );
        // Self-reference through extras is not a dependency.
        assert!(dep(&o, Ecosystem::Pypi, "flask-thing").is_empty());
        assert!(o.diagnostics.is_empty(), "{:#?}", o.diagnostics);
    }

    #[test]
    fn pyproject_poetry_tables() {
        let py = r#"
[tool.poetry]
name = "poetry-app"
version = "0.1.0"

[tool.poetry.dependencies]
python = "^3.10"
requests = "^2.31"
"pydantic" = { version = ">=2,<3", extras = ["email"] }
lxml = { version = "*", optional = true }
sibling = { path = "../sibling", develop = true }
gitdep = { git = "https://github.com/x/gitdep.git", branch = "main" }
multi = [
  { version = "<2", python = "<3.8" },
  { version = ">=2", python = ">=3.8" },
]

[tool.poetry.dev-dependencies]
black = "^24"

[tool.poetry.group.test.dependencies]
pytest = "^8"
"#;
        let sib = "[project]\nname = \"sibling\"\n";
        let o = run(&[
            file("app/pyproject.toml", py),
            file("sibling/pyproject.toml", sib),
        ]);
        assert_eq!(pubs(&o), ["pypi:poetry-app", "pypi:sibling"]);
        assert!(dep(&o, Ecosystem::Pypi, "python").is_empty());
        let r = one(&o, Ecosystem::Pypi, "requests", DepSource::Declared);
        assert_eq!(r.constraint, Some(constraint("^2.31", true)));
        assert_eq!(r.scope, Scope::Compile);
        assert_eq!(
            one(&o, Ecosystem::Pypi, "pydantic", DepSource::Declared).constraint,
            Some(constraint(">=2,<3", true))
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "lxml", DepSource::Declared).scope,
            Scope::Optional
        );
        let s = one(&o, Ecosystem::Pypi, "sibling", DepSource::Declared);
        assert_eq!(
            s.target,
            Resolution::InternalResolved {
                module: ModuleIdx(1)
            }
        );
        let g = one(&o, Ecosystem::Pypi, "gitdep", DepSource::Declared);
        assert!(!g.constraint.as_ref().unwrap().parsed);
        // Each entry of a list, all at the line that has the name.
        let multi = dep(&o, Ecosystem::Pypi, "multi");
        let bounds: Vec<_> = multi.iter().map(|d| d.constraint.clone()).collect();
        assert_eq!(
            bounds,
            [
                Some(constraint("<2; python <3.8", false)),
                Some(constraint(">=2", true))
            ]
        );
        assert!(multi.iter().all(|d| d.provenance.line == Some(13)));
        assert_eq!(
            one(&o, Ecosystem::Pypi, "black", DepSource::Declared).scope,
            Scope::Dev
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "pytest", DepSource::Declared).scope,
            Scope::Test
        );
    }

    #[test]
    fn setup_cfg_metadata_and_options() {
        let cfg = "\
[metadata]
name = legacy-pkg
version = attr: legacy.__version__

[options]
install_requires =
    six>=1.0
    attrs ; python_version < '3.8'
tests_require = pytest, mock
setup_requires = setuptools_scm

[options.extras_require]
fast =
    ujson
";
        let o = run(&[file("setup.cfg", cfg)]);
        assert_eq!(pubs(&o), ["pypi:legacy-pkg"]);
        assert_eq!(o.publications[0].version, None);
        let six = one(&o, Ecosystem::Pypi, "six", DepSource::Declared);
        assert_eq!((six.scope, six.provenance.line), (Scope::Compile, Some(7)));
        assert_eq!(
            one(&o, Ecosystem::Pypi, "attrs", DepSource::Declared)
                .provenance
                .line,
            Some(8)
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "mock", DepSource::Declared).scope,
            Scope::Test
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "setuptools-scm", DepSource::Declared).scope,
            Scope::Build
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "ujson", DepSource::Declared).scope,
            Scope::Optional
        );
        assert!(
            o.diagnostics
                .iter()
                .any(|d| d.code == DiagCode::UnevaluatedExpression)
        );

        // Comment and blank lines inside a list keep later items' lines.
        let cfg =
            "[options]\ninstall_requires =\n    # ours\n    six\n\n    # third-party\n    attrs\n";
        let o = run(&[file("setup.cfg", cfg)]);
        let line = |n: &str| {
            one(&o, Ecosystem::Pypi, n, DepSource::Declared)
                .provenance
                .line
        };
        assert_eq!((line("six"), line("attrs")), (Some(4), Some(7)));
    }

    #[test]
    fn setup_py_keyword_mapping_is_noted() {
        for (args, want) in [
            ("name='a', **kw", true),
            ("**kw", true),
            ("name='a',\n    **{'install_requires': ['x']}", true),
            ("name='a', **dict(tests_require=1),", true),
            ("name='a', size=2**3", false),
            (
                "name='a', **{'zip_safe': False, 'x': {'install_requires': 1}}",
                false,
            ),
            ("name='a', **dict(zip_safe=False)", false),
            ("name='a', **{'zip_safe': False, **kw}", true),
            ("name='a', **dict(more, zip_safe=False)", true),
            ("name='a', **({'zip_safe': False} | kw)", true),
            ("name='a', **{'zip_safe': False}.fromkeys(K)", true),
            ("name='a', options=dict(**kw)", false),
            ("name='a', packages=find_packages()", false),
        ] {
            let text = format!("from setuptools import setup\nsetup({args})\nother(**kw)\n");
            let out = run(&[file("setup.py", &text)]);
            let noted = out.diagnostics.iter().any(|d| {
                d.code == DiagCode::UnevaluatedExpression && d.message.starts_with("setup(**")
            });
            assert_eq!(noted, want, "{args}: {:?}", out.diagnostics);
        }
    }

    /// Twice the file is about twice the work, for the shapes that a loop in a
    /// loop would make four times.
    #[test]
    fn the_work_grows_with_the_file() {
        type Make = fn(usize) -> (&'static str, String);
        let shapes: [Make; 5] = [
            |n| {
                let refs: String = (0..n)
                    .map(|i| format!("<PackageReference Include=\"P{i}\" Version=\"1\"/>"))
                    .collect();
                let gone: String = (0..n)
                    .map(|i| {
                        format!("<PackageReference Remove=\"Q{i}\" Condition=\"'a' == 'a'\"/>")
                    })
                    .collect();
                (
                    "a.csproj",
                    format!("<Project><ItemGroup>{refs}{gone}</ItemGroup></Project>"),
                )
            },
            |n| {
                let refs: String = (0..n)
                    .map(|i| format!("<PackageReference Include=\"P{i}\" Version=\"1\"/>"))
                    .collect();
                let gone = (0..n).map(|i| format!("Q{i};")).collect::<String>();
                (
                    "a.csproj",
                    format!(
                        "<Project><ItemGroup>{refs}<PackageReference Remove=\"{gone}\"/></ItemGroup></Project>"
                    ),
                )
            },
            |n| ("setup.py", format!("setup({})\n", "**kw, ".repeat(n))),
            |n| {
                (
                    "setup.py",
                    format!("setup(**kw)\n{}", "kw = {} if ".repeat(n) + ":"),
                )
            },
            |n| {
                let uses: String = (0..n).map(|i| format!("\"m{i}\", ")).collect();
                (
                    "pyproject.toml",
                    format!("[tool.uv.workspace]\nmembers = [{uses}]\n"),
                )
            },
        ];
        for (k, make) in shapes.iter().enumerate() {
            let steps = |n: usize| {
                let (path, text) = make(n);
                crate::work::steps_of(|| {
                    run(&[file(path, &text)]);
                })
            };
            let (one, two) = (steps(1000), steps(2000));
            println!("{k}: {one} {two}");
            assert!(one > 0 && two < one * 5 / 2, "{k}: {one} {two}");
        }
    }

    /// A member that is not here has declarations that no row shows.
    #[test]
    fn a_missing_member_of_a_python_workspace_is_noted() {
        for tool in ["uv", "rye"] {
            let noted = |members: &str| {
                let text = format!("[tool.{tool}.workspace]\nmembers = [{members}]\n");
                let member = "[project]\nname = \"b\"\n";
                let out = run(&[
                    file("pyproject.toml", &text),
                    file("b/pyproject.toml", member),
                ]);
                let mut notes = out.diagnostics.into_iter();
                notes.any(|d| d.message == not_in_full::MEMBER && d.provenance.line == Some(2))
            };
            assert!(noted("\"b\", \"gone\""), "{tool}");
            assert!(!noted("\"b\""), "{tool}");
            assert!(!noted("\"*\""), "{tool}");
        }
    }

    /// The tree has nothing of what is in a submodule, and uv finds the
    /// projects that are checked out there: at, above and below the folder.
    #[test]
    fn a_python_member_in_a_submodule_is_noted() {
        for tool in ["uv", "rye"] {
            let note = |members: &str, submodule: &str, link: &str| {
                let text = format!("[tool.{tool}.workspace]\n{members}\n");
                let of = |path: &str| (!path.is_empty()).then(|| path.to_string());
                let gitlinks: Vec<_> = of(submodule)
                    .into_iter()
                    .map(|path| crate::parser::Gitlink {
                        path,
                        is_text: true,
                        commit: "c".repeat(40),
                    })
                    .collect();
                let symlinks: Vec<String> = of(link).into_iter().collect();
                let out = PythonDotnetParser.parse(&ParseInput {
                    snapshot: &snap(),
                    files: &[
                        file("pyproject.toml", &text),
                        file("p/a/pyproject.toml", "[project]\nname = \"a\"\n"),
                    ],
                    unread: &[],
                    gitlinks: &gitlinks,
                    symlinks: &symlinks,
                    superproject_url: "",
                    limits: &Limits::DEFAULT,
                });
                let mut notes = out.diagnostics.iter().filter(|d| {
                    assert_eq!(d.provenance.line, Some(2));
                    d.message.starts_with(not_in_full::PREFIX)
                });
                notes.next().map(|d| d.message.clone())
            };
            let gone = Some(not_in_full::MEMBER.to_string());
            for (members, submodule, noted) in [
                ("members = [\"p/*\"]", "", false),
                // The folder of the member.
                ("members = [\"p/*\"]", "p/sub", true),
                // One above it.
                ("members = [\"p/*\"]", "p", true),
                ("members = [\"p/*\", \"q/r/*\"]", "q", true),
                // One below it: a member only where the pattern says so.
                ("members = [\"p/*\"]", "p/a/sub", false),
                ("members = [\"p/**\"]", "p/a/sub", true),
                ("members = [\"p/*\"]", "other", false),
                ("members = [\"p/*\"]\nexclude = [\"p/sub\"]", "p/sub", false),
                // The path is not text, so a wildcard can mean it.
                ("members = [\"p/*\"]", "p/\u{FFFD}", true),
            ] {
                let got = note(members, submodule, "");
                assert_eq!(got.is_some(), noted, "{tool} {members} {submodule}");
                assert!(got.is_none() || got == gone);
            }
            // A link says that it is one, also beside a submodule.
            let link = Some(not_in_full::LINK.to_string());
            assert_eq!(note("members = [\"p/*\"]", "", "p/x"), link);
            assert_eq!(note("members = [\"p/*\"]", "p/sub", "p/x"), link);
        }
    }

    #[test]
    fn the_requirements_of_a_setup_cfg_for_pbr_are_read() {
        let text = "[metadata]\nname = n\nrequires-dist =\n    a>=1.0\n    b (>=2.0)\nsetup_requires_dist = c\n";
        let want = ["a compile 4", "b compile 5", "c build 6"].map(String::from);
        assert_eq!(told("setup.cfg", text), (want.to_vec(), vec![]));
    }

    /// The names in the notes on a project, and the package it publishes.
    fn net_names(files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
        let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        let out = run(&files);
        let mut notes: Vec<String> = out
            .diagnostics
            .iter()
            .filter_map(|d| d.message.strip_prefix(computed_name::PREFIX))
            .map(Into::into)
            .collect();
        notes.sort();
        (notes, pubs(&out))
    }

    /// `PackageId=$(AssemblyName)` is what the file and its imports say.
    #[test]
    fn a_package_named_after_its_assembly_is_known() {
        let project = |p: &str| format!("<Project><PropertyGroup>{p}</PropertyGroup></Project>");
        const SAME: &str = "<PackageId>$(AssemblyName)</PackageId>";
        const DEFAULT: &str =
            "<PackageId Condition=\"'$(PackageId)' == ''\">$(AssemblyName)</PackageId>";
        for (before, body, notes, id) in [
            // The name of the project, before and after it is set.
            ("", SAME.to_string(), vec![], "app"),
            ("", DEFAULT.into(), vec![], "app"),
            (
                "",
                format!("<AssemblyName>Left</AssemblyName>{SAME}"),
                vec![],
                "left",
            ),
            (
                "",
                format!("{SAME}<AssemblyName>Left</AssemblyName>"),
                vec![],
                "left",
            ),
            (
                "",
                format!("<AssemblyName>Left</AssemblyName>{DEFAULT}"),
                vec![],
                "left",
            ),
            ("", "<PackageId></PackageId>".into(), vec![], "app"),
            (
                "",
                "<PackageId>$(assemblyname)</PackageId>".into(),
                vec![],
                "app",
            ),
            // From an import.
            (SAME, String::new(), vec![], "app"),
            (
                SAME,
                "<AssemblyName>Left</AssemblyName>".into(),
                vec![],
                "left",
            ),
            (
                "<AssemblyName>Left</AssemblyName>",
                SAME.into(),
                vec![],
                "left",
            ),
            (SAME, "<PackageId>Right</PackageId>".into(), vec![], "right"),
            // Only a part is known, or one of two.
            (
                "",
                format!("<AssemblyName>Org.$(X).Lib</AssemblyName>{SAME}"),
                vec!["Org.*.Lib"],
                "app",
            ),
            (
                "",
                format!("<AssemblyName>$(X)</AssemblyName>{SAME}"),
                vec!["*"],
                "app",
            ),
            (
                "",
                format!("<AssemblyName Condition=\"'$(Y)' == '1'\">Left</AssemblyName>{SAME}"),
                vec!["App", "Left"],
                "left",
            ),
            (
                "",
                format!("<PackageId>Right</PackageId>{DEFAULT}"),
                vec![],
                "right",
            ),
            (
                "",
                "<PackageId>A</PackageId><PackageId Condition=\"'$(Y)' == '1'\">B</PackageId>"
                    .into(),
                vec!["A", "B"],
                "a",
            ),
            (
                "",
                "<PackageId>Org.$(AssemblyName)</PackageId>".into(),
                vec!["Org.*"],
                "app",
            ),
        ] {
            let (props, app) = (project(before), project(&body));
            let mut files = vec![("App.csproj", app.as_str())];
            if !before.is_empty() {
                files.push(("Directory.Build.props", props.as_str()));
            }
            let (got, published) = net_names(&files);
            assert_eq!(got, notes, "{before} {body}");
            assert_eq!(published, [format!("nuget:{id}")], "{before} {body}");
        }
        // A condition that holds replaces the value before.
        let two =
            "<X>1</X><PackageId>A</PackageId><PackageId Condition=\"'$(X)' == '1'\">B</PackageId>";
        let (notes, published) = net_names(&[("App.csproj", &project(two))]);
        assert_eq!((notes, published), (vec![], vec!["nuget:b".to_string()]));
        // Too many to tell.
        let many: String = (0..20)
            .map(|i| format!("<PackageId Condition=\"'$(Y)' == '{i}'\">P{i}</PackageId>"))
            .collect();
        assert_eq!(net_names(&[("App.csproj", &project(&many))]).0, ["*"]);
    }

    /// Beside packages with a literal id, a project is one by its id too, and
    /// a test that may be one is noted by its name.
    #[test]
    fn a_package_named_after_its_assembly_is_published_like_another() {
        let props = "<Project><PropertyGroup><PackageId>$(AssemblyName)</PackageId></PropertyGroup></Project>";
        let lib = "<Project><PropertyGroup><PackageId>My.Lib</PackageId><Description>d</Description></PropertyGroup></Project>";
        let (notes, published) = net_names(&[
            ("Directory.Build.props", props),
            ("lib/Lib.csproj", lib),
            ("other/Other.csproj", "<Project/>"),
            ("t/Lib.Tests.csproj", "<Project/>"),
        ]);
        assert_eq!(notes, ["Lib.Tests"]);
        assert_eq!(published, ["nuget:my.lib", "nuget:other"]);
    }

    #[test]
    fn a_uv_workspace_leaves_out_what_it_excludes() {
        let noted = |exclude: &str, link: &str| {
            let text = format!(
                "[project]\nname = \"a\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\nexclude = [{exclude}]\n"
            );
            let limits = Limits::DEFAULT;
            let mut out = Out::new(&limits);
            let f = file("pyproject.toml", &text);
            run_python(&[&f], &[link.to_string()], &[], &mut out);
            let prefix = not_in_full::PREFIX;
            out.o
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with(prefix))
        };
        assert!(noted("", "libs/x"));
        assert!(noted("\"libs/y\"", "libs/x"));
        assert!(!noted("\"libs/x\"", "libs/x"));
        assert!(!noted("", "docs/x"));
    }

    /// `setup(**a, **b, ...)`: the variables over the cap may name a package.
    #[test]
    fn mappings_over_the_cap_are_noted() {
        let noted = |n: usize| {
            let set: String = (0..n)
                .map(|i| format!("k{i} = {{'zip_safe': 1}}\n"))
                .collect();
            let args: String = (0..n).map(|i| format!("**k{i}, ")).collect();
            let text = format!("{set}setup(name='a', {args})\n");
            run(&[file("setup.py", &text)])
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with("setup(**"))
        };
        assert_eq!(
            (noted(MAX_MAPPINGS), noted(MAX_MAPPINGS + 1)),
            (false, true)
        );
    }

    /// The SDKs of the toolset are no packages, unless one has a version.
    /// `global.json` has the version of any other.
    #[test]
    fn a_project_sdk_is_a_package_unless_the_toolset_has_it() {
        for (sdk, want) in [
            ("Left", vec!["left"]),
            ("Left/1.0.0", vec!["left"]),
            ("Microsoft.NET.Sdk", vec![]),
            ("Microsoft.NET.Sdk.Web", vec![]),
            ("Microsoft.NET.Sdk/9.0.0", vec!["microsoft.net.sdk"]),
            ("Microsoft.NET.Sdk;Left/1.0.0", vec!["left"]),
            ("", vec![]),
        ] {
            let text = format!("<Project Sdk=\"{sdk}\"></Project>");
            let out = run(&[file("a.csproj", &text)]);
            let names = out.dependencies.iter().map(|d| d.coordinate.name.as_str());
            assert_eq!(names.collect::<Vec<_>>(), want, "{sdk}");
        }
    }

    /// A `Remove` takes away what is before it, and by its kind only.
    #[test]
    fn a_remove_takes_away_the_items_before_it() {
        let left = |items: &str| {
            let text = format!("<Project><ItemGroup>{items}</ItemGroup></Project>");
            let out = run(&[file("a.csproj", &text)]);
            let names = out.dependencies.iter().map(|d| d.coordinate.name.clone());
            names.collect::<Vec<_>>().join(" ")
        };
        const A: &str = "<PackageReference Include=\"A\" Version=\"1\"/>";
        const NO: &str = "<PackageReference Remove=\"a;B\"/>";
        const NO_OTHER: &str = "<PackageDownload Remove=\"A\"/>";
        const NO_FALSE: &str = "<PackageReference Remove=\"A\" Condition=\"'a' == 'b'\"/>";
        const NO_TRUE: &str = "<PackageReference Remove=\"A\" Condition=\"'a' == 'a'\"/>";
        const NO_VERSION: &str = "<PackageVersion Remove=\"A\"/>";
        for (items, want) in [
            (format!("{A}{NO}"), ""),
            (format!("{NO}{A}"), "a"),
            (format!("{A}{NO}{A}"), "a"),
            (format!("{A}{NO_OTHER}"), "a"),
            (format!("{A}{NO_FALSE}"), "a"),
            (format!("{A}{NO_TRUE}"), ""),
            (format!("{A}{NO_TRUE}{NO_FALSE}"), ""),
            (format!("{A}{NO_VERSION}"), "a"),
        ] {
            assert_eq!(left(&items), want, "{items}");
        }
        // Which branch applies is not decided, so the package may be used.
        let chosen = format!(
            "{A}</ItemGroup><Choose><When Condition=\"'$(X)' == ''\"><ItemGroup>{NO}</ItemGroup></When></Choose><ItemGroup>"
        );
        assert_eq!(left(&chosen), "a");
    }

    #[test]
    fn a_setup_cfg_requirement_on_one_line_keeps_its_range() {
        for (line, want) in [
            (
                "crt = left[x]>=1.21.0,<2.0a0",
                vec![("left", ">=1.21.0,<2.0a0")],
            ),
            (
                "crt = left>=1,<2; right==3",
                vec![("left", ">=1,<2"), ("right", "==3")],
            ),
            (
                "crt = left>=1; python_version < '3.9'",
                vec![("left", ">=1")],
            ),
        ] {
            let text = format!("[metadata]\nname = a\n\n[options.extras_require]\n{line}\n");
            let o = run(&[file("setup.cfg", &text)]);
            assert!(o.diagnostics.is_empty(), "{line}: {:?}", o.diagnostics);
            let got: Vec<(&str, &str)> = o
                .dependencies
                .iter()
                .map(|d| {
                    (
                        d.coordinate.name.as_str(),
                        d.constraint.as_ref().unwrap().raw.as_str(),
                    )
                })
                .collect();
            assert_eq!(got, want, "{line}");
        }
    }

    #[test]
    fn a_mapping_that_names_no_package_is_told_from_one_that_may() {
        let noted = |files: &[SourceFile]| {
            run(files).diagnostics.iter().any(|d| {
                d.message.starts_with("setup(**") || d.message.starts_with("install_requires")
            })
        };
        let setup = |before: &str| {
            file(
                "setup.py",
                &format!("from x import setup, load\n{before}\nsetup(name='a', **kw)\n"),
            )
        };
        for (before, want) in [
            ("kw = {}\nkw['long_description'] = open('r').read()", false),
            (
                "kw = {'cmdclass': {}}\nif X:\n    kw = dict(ext_modules=[Y(a=1)])",
                false,
            ),
            ("", true),
            ("kw = load()", true),
            ("kw = {}\nkw['install_requires'] = ['x']", true),
            ("kw = {}\nkw[KEY] = ['x']", true),
            ("kw = {}\nkw.update(load())", true),
            // Another object's.
            ("self.kw = {}", true),
            ("kw = {}\nload(kw)", true),
            ("kw = {}\nkw |= load()", true),
            ("kw = {'install_requires': ['x']}", true),
            ("kw = {} if X else load()", true),
            ("kw = {} \\\n    or load()", true),
            ("kw = {}\n@deco\ndef f():\n    pass", false),
            ("def f(kw):\n    pass\nkw = {}", true),
        ] {
            assert_eq!(noted(&[setup(before)]), want, "{before}");
        }
        // A [project] table settles what setup.py cannot override.
        let project = |more: &str| {
            file(
                "pyproject.toml",
                &format!("[project]\nname = 'a'\n{more}\n"),
            )
        };
        let read = || file("setup.py", "setup(install_requires=read('r'))\n");
        for (more, want) in [
            ("dependencies = ['x']", false),
            ("dynamic = ['version']", false),
            ("dynamic = ['dependencies']", true),
        ] {
            assert_eq!(noted(&[project(more), read()]), want, "{more}");
            assert_eq!(
                noted(&[project(more), setup("kw = load()")]),
                want,
                "{more}"
            );
        }
        assert!(noted(&[
            project("dynamic = ['optional-dependencies']"),
            setup("")
        ]));
        assert!(noted(&[
            file("pyproject.toml", "[build-system]\nrequires = []\n"),
            read()
        ]));
    }

    #[test]
    fn setup_py_literals_only() {
        let py = r#"
import os
NAME = "computed"
setup(
    name='literal-' "pkg",
    version=os.environ["V"],
    install_requires=[
        "requests>=2",  # comment
        'idna',
        DYNAMIC,
        "never",
    ],
    extras_require={"x": ["y"]},
    ext_modules=[Extension(name="ext")],
)
"#;
        let o = run(&[file("setup.py", py)]);
        assert_eq!(pubs(&o), ["pypi:literal-pkg"]);
        assert_eq!(o.publications[0].confidence, Confidence::Inferred);
        assert_eq!(o.publications[0].provenance.line, Some(5));
        assert_eq!(
            one(&o, Ecosystem::Pypi, "requests", DepSource::Declared)
                .provenance
                .line,
            Some(8)
        );
        assert_eq!(dep(&o, Ecosystem::Pypi, "idna").len(), 1);
        assert!(dep(&o, Ecosystem::Pypi, "never").is_empty());
        assert!(
            o.diagnostics
                .iter()
                .any(|d| d.message.contains("non-literal"))
        );
        assert!(
            o.diagnostics
                .iter()
                .any(|d| d.message.contains("extras_require"))
        );

        let o = run(&[file(
            "setup.py",
            "from setuptools import setup\nsetup(name=NAME)\n",
        )]);
        assert!(o.publications.is_empty());
        assert_eq!(o.modules.len(), 1);
        assert!(
            o.diagnostics
                .iter()
                .any(|d| d.code == DiagCode::UnevaluatedExpression)
        );

        // pyproject names the project; a bare setup() is fine and silent.
        let o = run(&[
            file("pyproject.toml", "[project]\nname = \"requests\"\n"),
            file("setup.py", "from setuptools import setup\n\nsetup()\n"),
        ]);
        assert_eq!(o.modules.len(), 1);
        assert_eq!(o.modules[0].manifest_path, "pyproject.toml");
        assert!(o.diagnostics.is_empty(), "{:#?}", o.diagnostics);
    }

    #[test]
    fn requirements_files() {
        let base = "\
# pinned
Django>=4.2 \\
    --hash=sha256:abc
pylibmc >= 1.7.0; sys_platform != 'win32'
--index-url https://example.com/simple
-c constraints.txt
foo @ https://example.com/foo.tar.gz
git+https://github.com/x/bar.git#egg=bar-pkg
git+https://github.com/x/anon.git
-r missing.txt
not a requirement !!
";
        let dev =
            "-r requirements.txt\n-e .[socks]\n-e ../lib\n./vendored/thing\npytest>=7  # inline\n";
        let o = run(&[
            file("app/pyproject.toml", "[project]\nname = \"app\"\n"),
            file("app/requirements.txt", base),
            file("app/requirements-dev.txt", dev),
            file("app/constraints.txt", "Django<5\n"),
            file("lib/setup.cfg", "[metadata]\nname = the-lib\n"),
            file(
                "tests/requirements/py3.txt",
                "-r ../../app/requirements.txt\nasgiref >= 3.13\n",
            ),
        ]);
        let dj: Vec<_> = dep(&o, Ecosystem::Pypi, "django");
        assert_eq!(dj.len(), 2, "app (compile) and tests (via include)");
        let app_dj = dj.iter().find(|d| d.module == ModuleIdx(0)).unwrap();
        assert_eq!(app_dj.scope, Scope::Compile);
        assert_eq!(app_dj.provenance.line, Some(2));
        assert_eq!(app_dj.constraint, Some(constraint(">=4.2", true)));
        let tests_dj = dj.iter().find(|d| d.module != ModuleIdx(0)).unwrap();
        assert_eq!(tests_dj.scope, Scope::Test);
        assert_eq!(tests_dj.provenance.path, "app/requirements.txt");
        let app = |n: &str| -> &Dependency {
            let v: Vec<_> = dep(&o, Ecosystem::Pypi, n)
                .into_iter()
                .filter(|d| d.module == ModuleIdx(0))
                .collect();
            assert_eq!(v.len(), 1, "{n}: {v:#?}");
            v[0]
        };
        assert_eq!(
            app("pylibmc").constraint,
            Some(constraint(">= 1.7.0", true))
        );
        // A direct URL names no registry package.
        assert_eq!(
            app("foo").target,
            Resolution::Unresolved {
                reason: "direct URL dependency: https://example.com/foo.tar.gz".into()
            }
        );
        assert_eq!(app("bar-pkg").scope, Scope::Compile);
        // `-c` files never add requirements; constraints.txt is its own file
        // but is not a requirements*.txt, so it is not read at all.
        assert!(
            dep(&o, Ecosystem::Pypi, "django")
                .iter()
                .all(|d| d.provenance.path != "app/constraints.txt")
        );
        let lib = app("the-lib");
        assert!(matches!(lib.target, Resolution::InternalResolved { .. }));
        assert_eq!(lib.scope, Scope::Dev);
        let thing = app("thing");
        assert!(matches!(thing.target, Resolution::Unresolved { .. }));
        assert_eq!(app("pytest").constraint, Some(constraint(">=7", true)));
        // `-e .[socks]` is the module itself.
        assert!(dep(&o, Ecosystem::Pypi, "app").is_empty());
        let msgs: Vec<&str> = o.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(msgs.iter().any(|m| m.contains("missing.txt")), "{msgs:#?}");
        assert!(msgs.iter().any(|m| m.contains("#egg=")), "{msgs:#?}");
        assert!(
            msgs.iter().any(|m| m.contains("not a PEP 508")),
            "{msgs:#?}"
        );
        // requirements/ directories belong to their parent's module.
        let t = o.modules.iter().find(|m| m.path == "tests").unwrap();
        assert_eq!(t.manifest_path, "tests/requirements/py3.txt");
        assert_eq!(
            one(&o, Ecosystem::Pypi, "asgiref", DepSource::Declared).scope,
            Scope::Test
        );
    }

    #[test]
    fn requirements_that_install_the_module_itself_are_dev() {
        // httpx's shape: the top-level requirements.txt pins tooling around
        // an editable install of the package.
        let tooling = "-e .[brotli,cli]\n\n# Tests & Linting\nruff==0.12.11\npytest==8.4.1\n";
        let o = run(&[
            file(
                "pyproject.toml",
                "[project]\nname = \"httpx\"\ndependencies = [\"idna\"]\n",
            ),
            file("requirements.txt", tooling),
            // The same file without a self-install stays compile.
            file("svc/pyproject.toml", "[project]\nname = \"svc\"\n"),
            file("svc/requirements.txt", "ruff==0.12.11\n"),
            // A self-install with no packaging manifest is not a signal.
            file("bare/requirements.txt", "-e .\nruff==0.12.11\n"),
            // `-e ..` from a requirements/ directory names the parent module.
            file(
                "lib/setup.py",
                "from setuptools import setup\nsetup(name=\"lib\")\n",
            ),
            file("lib/requirements/base.txt", "-e ..\nblack==24.1\n"),
        ]);
        let ruff = |dir: &str| -> Scope {
            let m = o.modules.iter().position(|m| m.path == dir).unwrap();
            dep(&o, Ecosystem::Pypi, "ruff")
                .into_iter()
                .find(|d| d.module == ModuleIdx(u32::try_from(m).unwrap()))
                .unwrap()
                .scope
        };
        assert_eq!(ruff(""), Scope::Dev);
        assert_eq!(ruff("svc"), Scope::Compile);
        assert_eq!(ruff("bare"), Scope::Compile);
        assert_eq!(
            one(&o, Ecosystem::Pypi, "black", DepSource::Declared).scope,
            Scope::Dev
        );
        assert_eq!(
            one(&o, Ecosystem::Pypi, "pytest", DepSource::Declared).scope,
            Scope::Dev
        );
        // The manifest's own dependencies keep their scope.
        assert_eq!(
            one(&o, Ecosystem::Pypi, "idna", DepSource::Declared).scope,
            Scope::Compile
        );
        assert!(dep(&o, Ecosystem::Pypi, "httpx").is_empty());
    }

    /// Requirements files that all include each other: the work does not grow
    /// with the number of ways through them, and each has its rows.
    #[test]
    fn requirements_that_include_each_other_take_few_steps() {
        let files = |n: usize| -> Vec<SourceFile> {
            let text = |i: usize| {
                let others = (0..n).filter(|j| *j != i);
                let all: String = others
                    .map(|j| format!("-r requirements{j}.txt\n"))
                    .collect();
                format!("{all}p{i}==1.{i}\n")
            };
            (0..n)
                .map(|i| file(&format!("requirements{i}.txt"), &text(i)))
                .collect()
        };
        let steps = |n: usize| {
            let files = files(n);
            crate::work::steps_of(|| drop(run(&files)))
        };
        // The text is four times as long, and the files are in one another at
        // twice as many depths.
        let (few, many) = (steps(4), steps(8));
        assert!(many < 10 * few, "{few} {many}");
        let out = run(&files(40));
        for i in 0..40 {
            let rows = dep(&out, Ecosystem::Pypi, &format!("p{i}"));
            assert_eq!(rows.len(), 1, "{i}");
        }
        // A way through more of them than are followed is told.
        let caps = out.diagnostics.iter();
        assert!(caps.filter(|d| d.code == DiagCode::DepthCap).count() > 0);
    }

    /// The same with each file in a folder of its own, so that each is a
    /// module: there is an end to the work of all of them together, and one
    /// whose files were not all followed says so.
    #[test]
    fn requirements_of_many_modules_have_an_end() {
        let files = |n: usize| -> Vec<SourceFile> {
            let text = |i: usize| {
                let others = (0..n).filter(|j| *j != i);
                let all: String = others
                    .map(|j| format!("-r ../d{j}/requirements.txt\n"))
                    .collect();
                format!("{all}p{i}==1.{i}\n")
            };
            (0..n)
                .map(|i| file(&format!("d{i}/requirements.txt"), &text(i)))
                .collect()
        };
        // The modules that say so. Each other one has all rows, and these
        // have those of their own file at least.
        let cut = |n: usize, max_steps: usize| {
            let files = files(n);
            let limits = Limits {
                max_steps,
                ..Limits::DEFAULT
            };
            let mut out = None;
            let steps = crate::work::steps_of(|| out = Some(run_with(&files, &limits)));
            let out = out.unwrap();
            assert_eq!(out.modules.len(), n);
            let mut noted = 0;
            for (i, m) in out.modules.iter().enumerate() {
                let is = |d: &&Diagnostic| {
                    d.message == not_in_full::WORK && d.provenance.path == m.manifest_path
                };
                let notes = out.diagnostics.iter().filter(is).count();
                assert!(notes < 2, "{} {notes}", m.path);
                noted += notes;
                let rows = out.dependencies.iter();
                let rows = rows.filter(|d| d.module.0 as usize == i);
                let names: HashSet<&str> = rows.map(|d| d.coordinate.name.as_str()).collect();
                let own = m.path.replace('d', "p");
                assert!(names.contains(own.as_str()), "{}", m.path);
                assert!(notes == 1 || names.len() == n, "{} {}", m.path, names.len());
            }
            (noted, steps)
        };
        assert_eq!(cut(20, Limits::DEFAULT.max_steps).0, 0);
        let most = 1_000_000;
        let (few, few_steps) = cut(20, most);
        let (many, many_steps) = cut(40, most);
        assert!(few < 20 && many > few, "{few} {many}");
        // What is over it are the lines of the files, which are read once.
        assert!(few_steps < 2 * most as u64, "{few_steps}");
        assert!(many_steps < 2 * most as u64, "{many_steps}");
    }

    /// Two files that include a third: it has one row for each requirement,
    /// with the strongest of the scopes that it is asked for with.
    #[test]
    fn a_requirements_file_that_two_include_has_its_rows_once() {
        let files = [
            file("app/requirements.txt", "-r a.txt\n-r b.txt\ntop==1\n"),
            file("app/requirements/x.txt", "-r ../../lib/requirements.txt\n"),
            file("app/requirements-dev.txt", "-r requirements.txt\ndev==1\n"),
            file(
                "lib/requirements.txt",
                "-r requirements/one.txt\n-r requirements/two.txt\n",
            ),
            file("lib/requirements/one.txt", "-r base.txt\none==1\n"),
            file("lib/requirements/two.txt", "-r base.txt\ntwo==1\n"),
            file("lib/requirements/base.txt", "-r end.txt\nbase==1\n"),
            file("lib/requirements/end.txt", "end==1\n"),
        ];
        let out = run(&files);
        let mut rows: Vec<String> = out
            .dependencies
            .iter()
            .map(|d| format!("{} {} {:?}", d.module.0, d.coordinate.name, d.scope))
            .collect();
        rows.sort();
        let want = [
            "0 base Compile",
            "0 dev Dev",
            "0 end Compile",
            "0 one Compile",
            "0 top Compile",
            "0 two Compile",
            "1 base Compile",
            "1 end Compile",
            "1 one Compile",
            "1 two Compile",
        ];
        assert_eq!(rows, want);
    }

    /// A file that is first reached at the end of a way that is too long is
    /// followed on a short one, also in a circle.
    #[test]
    fn a_requirements_file_at_the_depth_cap_is_read_again_on_a_short_way() {
        for last in ["", "-r ../a/requirements.txt\n"] {
            let files = [
                ("a", "-r ../b/requirements.txt\n-r ../c/requirements.txt\n"),
                ("b", "-r ../c/requirements.txt\n"),
                ("c", "-r ../d/requirements.txt\n"),
                ("d", &format!("left==1\n{last}")),
            ]
            .map(|(dir, text)| file(&format!("{dir}/requirements.txt"), text));
            let tight = Limits {
                max_indirection: 2,
                ..Limits::DEFAULT
            };
            let out = run_with(&files, &tight);
            let module = |d: &&Dependency| out.modules[d.module.0 as usize].path == "a";
            let left = dep(&out, Ecosystem::Pypi, "left");
            assert_eq!(left.iter().filter(|d| module(d)).count(), 1, "{last}");
        }
    }

    #[test]
    fn requirements_include_cycles_and_depth_cap() {
        let o = run(&[
            file("a/requirements.txt", "-r ../b/requirements.txt\nx\n"),
            file("b/requirements.txt", "-r ../a/requirements.txt\ny\n"),
        ]);
        assert_eq!(dep(&o, Ecosystem::Pypi, "x").len(), 2);
        assert_eq!(dep(&o, Ecosystem::Pypi, "y").len(), 2);

        let files: Vec<SourceFile> = (0..6)
            .map(|i| {
                file(
                    &format!("d{i}/requirements.txt"),
                    &format!("-r ../d{}/requirements.txt\np{i}\n", i + 1),
                )
            })
            .collect();
        let tight = Limits {
            max_indirection: 2,
            ..Limits::DEFAULT
        };
        let o = run_with(&files, &tight);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    }

    /// Where the search for scopes ends when it takes too long does not go by
    /// the order of a hash map.
    #[test]
    fn a_large_lock_has_the_same_scopes_each_time() {
        // Each of the packages may need every version of `left`.
        let n = 700;
        let mut lock = String::from("version = 1\n");
        for i in 0..n {
            lock += &format!(
                "[[package]]\nname = \"left\"\nversion = \"{i}\"\n[[package]]\nname = \"p{i}\"\nversion = \"1\"\ndependencies = [{{ name = \"left\" }}]\n"
            );
        }
        let declared: Vec<String> = (0..n).map(|i| format!("\"p{i}\"")).collect();
        let py = format!(
            "[project]\nname = \"app\"\ndependencies = [{}]\n[dependency-groups]\ndev = [\"p1\"]\n",
            declared.join(",")
        );
        let all = || run(&[file("pyproject.toml", &py), file("uv.lock", &lock)]);
        let first = all();
        let capped = |d: &Diagnostic| d.code == DiagCode::CountCap;
        assert!(first.diagnostics.iter().any(capped));
        // What was not looked at may be there in every scope.
        let locked = locked_rows(&first);
        for row in [
            "left 0 runtime",
            "left 0 dev",
            "left 699 runtime",
            "left 699 dev",
        ] {
            let open = row.replace(' ', "; or none ").replacen("; or none", "", 1);
            let found = locked.iter().any(|r| r == row || *r == open);
            assert!(found, "{row} {open}");
        }
        let open = locked.iter().filter(|r| r.contains("; or none")).count();
        assert!(open > 0 && open < locked.len(), "{open} {:?}", &locked[..8]);
        for _ in 0..4 {
            assert!(all() == first);
        }
    }

    /// The rows of a lockfile, each as its name, version and scope.
    fn locked_rows(o: &ParseOutput) -> Vec<String> {
        let rows = o.dependencies.iter();
        let mut all: Vec<String> = rows
            .filter(|d| d.source == DepSource::Locked)
            .map(|d| {
                let version = d.locked_version.as_deref().unwrap_or_default();
                let scope = format!("{:?}", d.scope).to_lowercase();
                format!("{} {version} {scope}", d.coordinate.name)
            })
            .collect();
        all.sort_unstable();
        all
    }

    /// Two sets of groups in conflict: what one of each set brings, and what no
    /// choice does.
    #[test]
    fn groups_in_conflict_are_looked_at_in_pairs() {
        let group = |g: &str| format!("extra == 'group-3-app-{g}'");
        let need = |name: &str, all: &[&str]| {
            let marker: Vec<String> = all.iter().map(|g| group(g)).collect();
            format!(
                "{{ name = \"{name}\", marker = \"{}\" }}",
                marker.join(" and ")
            )
        };
        let lock = |more: usize| {
            let mut groups: Vec<String> = ["a", "b", "c", "d"].map(str::to_string).into();
            groups.extend((0..more).map(|i| format!("g{i}")));
            let sets = |a: &str, b: &str| {
                format!(
                    "[{{ package = \"app\", group = \"{a}\" }}, {{ package = \"app\", group = \"{b}\" }}]"
                )
            };
            let mut text = format!(
                "version = 1\nrequires-python = \">=3.11\"\nconflicts = [{}, {}]\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{{ name = \"tool\" }}]\n[package.dev-dependencies]\n",
                sets("a", "b"),
                sets("c", "d")
            );
            for g in &groups {
                text += &format!("{g} = [{{ name = \"of-{g}\" }}]\n");
            }
            let mut needs = vec![
                need("never", &["a", "b"]),
                need("pair", &["a", "d"]),
                need("one", &["b"]),
                "{ name = \"none\", marker = \"extra != 'group-3-app-a'\" }".to_string(),
            ];
            needs.extend(groups.iter().skip(4).map(|g| need("one", &[g])));
            text += &format!(
                "[[package]]\nname = \"tool\"\nversion = \"1\"\ndependencies = [{}]\n",
                needs.join(", ")
            );
            for name in ["never", "pair", "one", "none"] {
                text += &format!("[[package]]\nname = \"{name}\"\nversion = \"1\"\n");
            }
            text
        };
        let py = "[project]\nname = \"app\"\ndependencies = [\"tool\"]\n";
        let of = |more: usize| {
            locked_rows(&run(&[
                file("pyproject.toml", py),
                file("uv.lock", &lock(more)),
            ]))
        };
        let want = [
            "never 1; not installed dev",
            "none 1 runtime",
            "one 1 dev",
            "pair 1 dev",
            "tool 1 compile",
        ];
        assert_eq!(of(0), want);
        assert_eq!(of(13), want);
        // Too many to look at each: any of them may be there.
        let any = [
            "never 1 runtime",
            "none 1 runtime",
            "one 1 runtime",
            "pair 1 runtime",
            "tool 1 compile",
        ];
        assert_eq!(of(14), any);
    }

    /// What is followed from an entry of a `uv.lock`, and what is not.
    #[test]
    fn only_the_extras_that_are_asked_for_are_followed() {
        let py = "[project]\nname = \"app\"\ndependencies = [\"tool[a]\"]\n[dependency-groups]\ndev = [\"plugin\"]\n[tool.uv.workspace]\nmembers = [\"m\"]\n";
        let member = "[project]\nname = \"m\"\ndependencies = [\"left\"]\n";
        let lock = r#"
version = 1
requires-python = ">=3.11"
[manifest]
members = ["app", "m"]
[[package]]
name = "app"
version = "0"
source = { virtual = "." }
dependencies = [{ name = "tool", extra = ["a"] }]
[package.dev-dependencies]
dev = [{ name = "plugin" }]
[[package]]
name = "m"
version = "0"
source = { virtual = "m" }
dependencies = [{ name = "left" }]
[[package]]
name = "tool"
version = "1"
[package.optional-dependencies]
a = [{ name = "of-a" }]
b = [{ name = "of-b" }]
[[package]]
name = "plugin"
version = "1"
dependencies = [{ name = "app" }]
[[package]]
name = "of-a"
version = "1"
[[package]]
name = "of-b"
version = "1"
[[package]]
name = "left"
version = "1"
"#;
        let files = [
            file("pyproject.toml", py),
            file("m/pyproject.toml", member),
            file("uv.lock", lock),
        ];
        // The plugin needs the project, and so all that this needs.
        let want = [
            "left 1 runtime",
            "of-a 1 dev",
            "of-a 1 runtime",
            "of-b 1; not installed dev",
            "plugin 1 dev",
            "tool 1 compile",
            "tool 1 dev",
        ];
        assert_eq!(locked_rows(&run(&files)), want);
    }

    /// What a `poetry.lock` says of an entry itself, in each of its formats.
    #[test]
    fn a_poetry_lock_says_what_its_entries_are_for() {
        let project = |main: &str, more: &str| {
            format!(
                "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{main}\n{more}\n"
            )
        };
        let of = |py: &str, entries: &[(&str, &str)], format: &str| {
            let entry = |(name, more): &(&str, &str)| {
                format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n{more}\n")
            };
            let entries: String = entries.iter().map(entry).collect();
            let lock = format!(
                "{entries}[metadata]\nlock-version = \"{format}\"\npython-versions = \"^3.11\"\n"
            );
            locked_rows(&run(&[
                file("pyproject.toml", py),
                file("poetry.lock", &lock),
            ]))
        };
        let web = "groups = [\"main\"]\nmarkers = \"extra == \\\"web\\\"\"";
        let some = "groups = [\"main\"]\nmarkers = \"python_version < \\\"3.12\\\" or extra == \\\"web\\\"\"";
        let both = "groups = [\"main\", \"dev\", \"tests\"]\nmarkers = {dev = \"python_version < \\\"3.10\\\"\"}";
        // The manifest is not needed for it.
        let bare = project("", "");
        let entries = [
            ("a", web),
            ("b", some),
            ("c", both),
            ("d", "groups = [\"main\"]\nmarkers = \"<empty>\""),
            ("e", "optional = true\ngroups = [\"main\"]"),
        ];
        let want = [
            "a 1.0 optional",
            "b 1.0 runtime",
            "c 1.0 runtime",
            "c 1.0 test",
            "d 1.0; not installed dev",
            "e 1.0; Poetry version decides runtime",
        ];
        assert_eq!(of(&bare, &entries, "2.1"), want);
        // Before 1.5 there is one word, and it is `main` for a package of both.
        let two = project(
            "a = \"*\"",
            "[tool.poetry.group.test.dependencies]\nb = \"*\"\nc = \"*\"",
        );
        let entries = [
            (
                "a",
                "category = \"main\"\n[package.dependencies]\nc = \"*\"",
            ),
            ("b", "category = \"dev\""),
            ("c", "category = \"main\""),
            ("d", "category = \"main\""),
            ("e", "category = \"main\"\noptional = true"),
            ("f", "category = \"dev\""),
        ];
        let want = [
            "a 1.0 compile",
            "b 1.0 test",
            "c 1.0 runtime",
            "c 1.0 test",
            "d 1.0 runtime",
            "e 1.0 optional",
            "f 1.0 dev",
        ];
        assert_eq!(of(&two, &entries, "1.1"), want);
        // The project asks for it by now: no Poetry goes by the word.
        let moved = project("b = \"*\"", "");
        assert_eq!(of(&moved, &entries[1..2], "1.1"), ["b 1.0 compile"]);
        // Without either the manifest says it.
        let entries = [("a", "optional = true"), ("b", ""), ("z", "")];
        let py = project(
            "a = {version = \"*\", optional = true}",
            "[tool.poetry.group.dev.dependencies]\nb = \"*\"",
        );
        assert_eq!(
            of(&py, &entries, "2.0"),
            // No extra has it.
            ["a 1.0; not installed optional", "b 1.0 dev", "z 1.0 dev"]
        );
        assert_eq!(of(&bare, &entries[..1], "2.0"), ["a 1.0 optional"]);
    }

    /// The first `poetry.lock` format does not list the extras of a package: any
    /// may turn on what is optional.
    #[test]
    fn an_early_poetry_lock_leaves_open_what_an_extra_needs() {
        let of = |tool: &str, format: &str| {
            let py = format!(
                "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\ntool = {tool}\n"
            );
            let lock = format!(
                "[[package]]\nname = \"left\"\nversion = \"1.0\"\n[[package]]\nname = \"tool\"\nversion = \"1.0\"\n[package.dependencies]\nleft = {{version = \"*\", optional = true}}\n[metadata]\n{format}python-versions = \"^3.11\"\n"
            );
            let files = [file("pyproject.toml", &py), file("poetry.lock", &lock)];
            locked_rows(&run(&files)).remove(0)
        };
        let with = "{version = \"*\", extras = [\"x\"]}";
        let new = "lock-version = \"2.0\"\n";
        assert_eq!(of(with, ""), "left 1.0 runtime");
        assert_eq!(of(with, new), "left 1.0; not installed dev");
        assert_eq!(of("\"*\"", ""), "left 1.0; not installed dev");
    }

    /// An older `poetry.lock` does not say which of two versions is for which
    /// version of Python: Poetry takes the highest that all requirements there
    /// admit, and that is for this version of Python.
    #[test]
    fn poetry_takes_the_highest_version_that_is_admitted() {
        let of = |py: &str, tool: &str, new: &str| {
            let lock = format!(
                "[[package]]\nname = \"left\"\nversion = \"1.0\"\n[[package]]\nname = \"left\"\nversion = \"2.0\"\n{new}\n[[package]]\nname = \"tool\"\nversion = \"1.0\"\n[package.dependencies]\n{tool}\n[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n"
            );
            let py = format!(
                "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{py}\n"
            );
            let mut rows = locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]));
            // The rows of `odd` count where the project does not ask for it.
            let odd = !py.contains("odd");
            rows.retain(|r| r.starts_with("left") || odd && r.starts_with("odd"));
            rows
        };
        let all = "left = \"*\"\ntool = \"*\"";
        let old = "1.0; not installed dev";
        assert_eq!(
            of(all, "", ""),
            [format!("left {old}"), "left 2.0 compile".into()]
        );
        assert_eq!(
            of(all, "left = \"<2\"", ""),
            ["left 1.0 compile", "left 2.0; not installed dev"]
        );
        assert_eq!(
            of(all, "left = {version = \"<2\", python = \"<3.12\"}", ""),
            ["left 1.0 compile", "left 2.0 compile"]
        );
        assert_eq!(
            of(all, "", "python-versions = \">=3.13\""),
            ["left 1.0 compile", "left 2.0 compile"]
        );
        // None will do: the lockfile is older than what asks for it.
        let open = ["left 1.0 || 2.0 compile", "left 1.0 || 2.0 compile"];
        assert_eq!(of("left = \">=3\"", "", ""), open);
        // The highest of one refuses the highest of the other, and which of
        // them stays depends on the one that Poetry looks at first.
        let odd = "[package.dependencies]\nodd = \"<2\"\n[[package]]\nname = \"odd\"\nversion = \"1.0\"\n[[package]]\nname = \"odd\"\nversion = \"2.0\"";
        assert_eq!(of("left = \"*\"\nodd = \"*\"", "", odd), open);
        // With one version of what refuses it that is certain.
        assert_eq!(
            of("left = \">=2\"\nodd = \"*\"", "", odd),
            ["left 1.0; not installed dev", "left 2.0 compile"]
        );
        // An extra comes with the project, and a group also without it.
        let web = "left = {version = \"<2\", optional = true}\ntool = \"*\"\n[tool.poetry.extras]\nweb = [\"left\"]";
        assert_eq!(
            of(web, "left = \"*\"", ""),
            // Its bound counts also when nobody asks for the extra.
            [
                "left 1.0 optional",
                "left 1.0 runtime",
                "left 2.0; not installed dev"
            ]
        );
        let web = "left = {version = \"*\", optional = true}\ntool = \"*\"\n[tool.poetry.extras]\nweb = [\"left\"]";
        assert_eq!(
            of(web, "left = \"<2\"", ""),
            [
                "left 1.0 optional",
                "left 1.0 runtime",
                "left 2.0; not installed dev"
            ]
        );
        // What only the highest of another one asks for is taken after it.
        assert_eq!(
            of("left = \"*\"", "", odd),
            [
                "left 1.0; not installed dev",
                "left 2.0 compile",
                "odd 1.0 runtime",
                "odd 2.0; not installed dev"
            ]
        );
        // The project asks for it on one version of Python, and gets another
        // one there than the tool on the others.
        let part = "left = {version = \"<2\", python = \"<3.12\"}\ntool = \"*\"";
        assert_eq!(
            of(part, "left = \"*\"", ""),
            ["left 1.0 compile", "left 2.0 runtime"]
        );
        // Its requirement admits both, and the other one is for another Python.
        let any = part.replace("version = \"<2\"", "version = \"*\"");
        let each = "left = [{version = \"<2\", python = \"<3.12\"}, {version = \">=2\", python = \">=3.12\"}]";
        assert_eq!(of(&any, each, ""), ["left 1.0 compile", "left 2.0 runtime"]);
        let part = part.replace("python = \"<3.12\"", "platform = \"win32\"");
        assert_eq!(
            of(&part, "left = \"*\"", ""),
            ["left 1.0 compile", "left 2.0 runtime"]
        );
        // One that no version of Python of the project has, beside a lockfile
        // that is older than this.
        let gone = "left = {version = \"*\", python = \"<3.11\"}";
        assert_eq!(
            of(gone, "", ""),
            ["left 1.0; not installed dev", "left 2.0; not installed dev"]
        );
        let dev = "tool = \"*\"\n[tool.poetry.group.dev.dependencies]\nleft = \"*\"";
        assert_eq!(
            of(dev, "left = \"<2\"", ""),
            ["left 1.0 dev", "left 1.0 runtime", "left 2.0 dev"]
        );
    }

    #[test]
    fn uv_lock_scopes() {
        let py = "[project]\nname = \"flask\"\ndependencies = [\"click>=8\"]\n\n[dependency-groups]\ndocs = [\"sphinx\"]\n";
        let lock = r#"
version = 1
requires-python = ">=3.11"

[[package]]
name = "click"
version = "8.1.7"
source = { registry = "https://pypi.org/simple" }
dependencies = [
    { name = "colorama", marker = "sys_platform == 'win32'" },
]

[[package]]
name = "colorama"
version = "0.4.6"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "flask"
version = "3.2.0.dev0"
source = { editable = "." }
dependencies = [
    { name = "click" },
]

[package.dev-dependencies]
docs = [
    { name = "sphinx" },
]
tests = [
    { name = "pytest" },
]

[[package]]
name = "sphinx"
version = "8.0.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [{ name = "alabaster" }]

[[package]]
name = "alabaster"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "pytest"
version = "8.3.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "orphan"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
"#;
        let o = run(&[file("pyproject.toml", py), file("uv.lock", lock)]);
        let locked = |n| one(&o, Ecosystem::Pypi, n, DepSource::Locked);
        assert_eq!(locked("click").scope, Scope::Compile);
        assert_eq!(locked("click").locked_version.as_deref(), Some("8.1.7"));
        assert_eq!(locked("click").provenance.line, Some(6));
        assert_eq!(locked("colorama").scope, Scope::Runtime);
        assert_eq!(locked("sphinx").scope, Scope::Dev);
        assert_eq!(locked("alabaster").scope, Scope::Dev);
        assert_eq!(locked("pytest").scope, Scope::Test);
        assert_eq!(locked("orphan").scope, Scope::Dev);
        assert!(dep(&o, Ecosystem::Pypi, "flask").is_empty());
        // Declared and locked are separate rows.
        assert_eq!(dep(&o, Ecosystem::Pypi, "click").len(), 2);
    }

    /// A fifth place is not kept: the ones that are say that there is another,
    /// and the file is not read in full.
    #[test]
    fn a_place_too_many_is_told() {
        let places = |n: usize| -> String {
            let one = |i| format!("{{ git = \"https://h.invalid/p{i}\", python = \"3.{i}\" }}");
            (0..n).map(one).collect::<Vec<_>>().join(", ")
        };
        let uv = |n| {
            let places = places(n).replace("python = \"", "marker = \"python_version == '");
            let places = places.replace("\" }", "'\" }");
            format!(
                "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n[tool.uv.sources]\nleft = [{places}]\n"
            )
        };
        let poetry = |n| format!("[tool.poetry.dependencies]\nleft = [{}]\n", places(n));
        for (n, more) in [(4, false), (5, true), (6, true)] {
            for (text, copies) in [(uv(n), 5), (poetry(n), 4)] {
                let o = run(&[file("pyproject.toml", &text)]);
                let rows = dep(&o, Ecosystem::Pypi, "left");
                assert_eq!(rows.len(), copies, "{text}");
                for d in rows {
                    let raw = &d.constraint.as_ref().unwrap().raw;
                    assert!(raw.contains("@ git+https://h.invalid/p3"), "{raw}");
                    assert!(!raw.contains("/p4"), "{raw}");
                    let said = raw.split(" || ").any(|p| p.ends_with("@ ..."));
                    assert_eq!(said, more, "{raw}");
                }
                let notes = o.diagnostics.iter();
                let noted = notes.filter(|d| d.message == not_in_full::SOURCES).count();
                assert_eq!(noted, usize::from(more), "{:?}", o.diagnostics);
            }
        }
    }

    /// The versions of Python of a workspace: each text once, and none that is
    /// not understood, has alternatives, or has no room.
    #[test]
    fn a_workspace_has_the_pythons_that_are_understood() {
        let long = format!(">=3.8{}", ",!=3.8.1".repeat(80));
        let all = [
            ">=3.11",
            "what",
            "",
            "^2.7 || ^3.9",
            " >=3.9",
            ">=3.11",
            &long,
        ];
        assert_eq!(common_python(all.into_iter()), ">=3.11,>=3.9");
        assert_eq!(common_python([].into_iter()), "");
    }

    /// Many versions of a package, each needed by many, are compared in few
    /// steps.
    #[test]
    fn many_locked_versions_of_a_package_take_few_steps() {
        let steps = |n: usize| {
            let mut lock = String::new();
            for i in 0..n {
                lock += &format!("[[package]]\nname = \"left\"\nversion = \"{i}\"\n");
                lock += &format!(
                    "[[package]]\nname = \"p{i}\"\nversion = \"1\"\n[package.dependencies]\nleft = \">=1\"\n"
                );
            }
            lock += "[metadata]\nlock-version = \"2.0\"\n";
            let deps: String = (0..n).map(|i| format!("p{i} = \"*\"\n")).collect();
            let py = format!("[tool.poetry.dependencies]\n{deps}");
            let files = [file("pyproject.toml", &py), file("poetry.lock", &lock)];
            crate::work::steps_of(|| {
                run(&files);
            })
        };
        let (few, many) = (steps(1500), steps(6000));
        assert!(many < few * 6, "{few} {many}");
    }

    /// The rows of a project of Poetry with a lockfile without groups.
    fn poetry_rows(main: &str, more: &str, lock: &str) -> Vec<String> {
        let py = format!(
            "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{main}\n{more}\n"
        );
        let end = "[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n";
        locked_rows(&run(&[
            file("pyproject.toml", &py),
            file("poetry.lock", &format!("{lock}{end}")),
        ]))
    }

    fn poetry_package(name: &str, version: &str, needs: &str) -> String {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n[package.dependencies]\n{needs}\n"
        )
    }

    /// Poetry 1 looks at the last entry of each name for what comes along with an
    /// extra, and Poetry 2 at the one that is there.
    #[test]
    fn what_one_entry_of_an_extra_needs_is_not_certain() {
        let optional = |name: &str, version: &str, needs: &str| {
            poetry_package(name, version, needs)
                .replace("[package.dep", "optional = true\n[package.dep")
        };
        let main = "a = [{version = \"<2\", python = \"<3.12\", optional = true}, {version = \">=2\", python = \">=3.12\", optional = true}]";
        let extra = "[tool.poetry.extras]\nx = [\"a\"]";
        let lock = |new: &str| {
            optional("a", "1.0", "b = \"*\"\nc = \"*\"")
                + &optional("a", "2.0", new)
                + &optional("b", "1.0", "d = \"*\"")
                + &optional("c", "1.0", "")
                + &optional("d", "1.0", "")
                + "[extras]\nx = [\"a\", \"a\"]\n"
        };
        assert_eq!(
            poetry_rows(main, extra, &lock("c = \"*\"")),
            [
                "a 1.0 optional",
                "a 2.0 optional",
                "b 1.0; Poetry version decides optional",
                "c 1.0 optional",
                "d 1.0; Poetry version decides optional"
            ]
        );
        // Also where a group needs it too, and the entry is not an optional one.
        let more = format!("{extra}\n[tool.poetry.group.dev.dependencies]\nd = \"*\"");
        let said = lock("c = \"*\"").replace(
            "name = \"d\"\nversion = \"1.0\"\noptional = true",
            "name = \"d\"\nversion = \"1.0\"\noptional = false",
        );
        let group = poetry_rows(main, &more, &said);
        let by_version = "d 1.0; Poetry version decides optional";
        assert_eq!(group[4..], ["d 1.0 dev", by_version]);
        let both = poetry_rows(main, extra, &lock("b = \"*\""));
        assert!(both.contains(&"d 1.0 optional".to_string()), "{both:?}");
        let c = "c 1.0; Poetry version decides optional";
        assert!(both.contains(&c.to_string()), "{both:?}");
        // What the project needs too is there.
        let run = format!("{main}\nd = \"*\"");
        let run = poetry_rows(&run, extra, &lock(""));
        assert!(run.contains(&"d 1.0 compile".to_string()), "{run:?}");
    }

    /// Poetry writes the opposite of an order that it does not have as a text
    /// that no platform has.
    #[test]
    fn a_text_with_an_operator_is_that_of_no_platform() {
        let of = |marker: &str| {
            let name = if marker.contains('.') {
                "implementation_version"
            } else {
                "platform_version"
            };
            let need = format!("left = {{version = \"*\", markers = \"{name} {marker}\"}}");
            let lock = poetry_package("tool", "1.0", &need) + &poetry_package("left", "1.0", "");
            poetry_rows("tool = \"*\"", "", &lock).remove(0)
        };
        let not = "left 1.0; not installed dev";
        assert_eq!(of("== '>= 10'"), not);
        assert_eq!(of("== '< 10' or platform_version == '!= 10'"), not);
        assert_eq!(of("!= '< 10'"), "left 1.0 runtime");
        assert_eq!(of("== '10'"), "left 1.0 runtime");
        assert_eq!(of("== '>= 3.12.4'"), not);
        assert_eq!(of("!= '>= 3.12.4'"), "left 1.0 runtime");
        assert_eq!(of("== '3.12.4'"), "left 1.0 runtime");
        // What the marker of a requirement leaves out is not there for any
        // scope, also where only that requirement names it.
        let gone = poetry_rows(
            "left = {version = \"*\", markers = \"python_version < '3.10'\"}",
            "",
            &(poetry_package("left", "1.0", "more = \"*\"") + &poetry_package("more", "1.0", "")),
        );
        assert_eq!(gone, [not, "more 1.0; not installed dev"]);
    }

    /// Where a marker that is not understood decides whether something is there
    /// that has a say in a version, that version is open, and what does not
    /// depend on it is certain.
    #[test]
    fn a_marker_that_is_not_known_leaves_open_what_depends_on_it() {
        let odd = "markers = \"python_version in '3.11 3.12'\"";
        let both = poetry_package("left", "1.0", "") + &poetry_package("left", "2.0", "");
        let old = poetry_package("old", "1.0", "left = \"<2\"");
        let any = poetry_package("any", "1.0", "left = \"*\"");
        let open = ["left 1.0 || 2.0 runtime", "left 1.0 || 2.0 runtime"];
        let of = |needs: &str, more: &str| {
            let lock = both.clone() + &old + &any + more;
            let mut rows = poetry_rows(needs, "", &lock);
            rows.retain(|r| r.starts_with("left") || r.starts_with("any"));
            rows
        };
        // What needs the older one may be there.
        let main = format!("any = \"*\"\nold = {{version = \"*\", {odd}}}");
        assert_eq!(of(&main, ""), [&["any 1.0 compile"], &open[..]].concat());
        // Or what brings that along.
        let main = format!("any = \"*\"\nfar = {{version = \"*\", {odd}}}");
        let far = poetry_package("far", "1.0", "old = \"*\"");
        assert_eq!(of(&main, &far), [&["any 1.0 compile"], &open[..]].concat());
        // Something else may be there: that changes nothing.
        let main = format!("any = \"*\"\nfar = {{version = \"*\", {odd}}}");
        let far = poetry_package("far", "1.0", "");
        assert_eq!(
            of(&main, &far),
            [
                "any 1.0 compile",
                "left 1.0; not installed dev",
                "left 2.0 runtime"
            ]
        );
        // What the chosen version of another one brings may be there.
        let main = "any = \"*\"\nnew = \"*\"";
        let new = poetry_package("new", "1.0", "")
            + &poetry_package("new", "2.0", &format!("old = {{version = \"*\", {odd}}}"));
        assert_eq!(of(main, &new), [&["any 1.0 compile"], &open[..]].concat());
        // The project may ask for one itself, and gets the other one with `any`.
        let main = format!("any = \"*\"\nleft = {{version = \"<2\", {odd}}}");
        assert_eq!(
            of(&main, ""),
            [
                "any 1.0 compile",
                "left 1.0 || 2.0 compile",
                "left 1.0 || 2.0 runtime"
            ]
        );
        // On one platform alone it is not known, and on the others it is.
        let main = "any = \"*\"\nold = {version = \"*\", markers = \"sys_platform == 'plan9'\"}";
        assert_eq!(
            of(main, ""),
            [
                "any 1.0 compile",
                "left 1.0; or none runtime",
                "left 2.0 runtime"
            ]
        );
    }

    /// A group or an extra can change the version of a package that the project
    /// needs itself, alone or together with others. The rows are what Poetry
    /// 1.8, 2.0 and 2.5 install.
    #[test]
    fn what_else_is_installed_can_bring_another_version() {
        let left = poetry_package("left", "1.0", "") + &poetry_package("left", "2.0", "");
        let of = |main: &str, more: &str, lock: &str, names: &[&str]| {
            let mut rows = poetry_rows(main, more, &(left.clone() + lock));
            rows.retain(|r| names.contains(&r.split(' ').next().unwrap()));
            rows
        };
        let group =
            |g: &str, needs: &str| format!("[tool.poetry.group.{g}.dependencies]\n{needs}\n");
        let a = poetry_package("a", "1.0", "") + &poetry_package("a", "2.0", "left = \"<2\"");
        let old_a = a.clone() + &poetry_package("b", "1.0", "a = \"<2\"");
        // The first group alone brings the older one, and both do not.
        let more = group("one", "a = \"*\"") + &group("two", "b = \"*\"");
        assert_eq!(
            of("left = \"*\"", &more, &old_a, &["left", "a"]),
            [
                "a 1.0 dev",
                "a 2.0 dev",
                "left 1.0 dev",
                "left 1.0; or none compile",
                "left 2.0 compile"
            ]
        );
        // Both together bring it: `a` has an extra in its older version alone.
        let fast = "left = {version = \"<2\", optional = true, markers = \"extra == \\\"fast\\\"\"}\n[package.extras]\nfast = [\"left (<2)\"]";
        let fast = poetry_package("a", "1.0", fast) + &poetry_package("a", "2.0", "");
        let one = group("one", "a = {version = \"*\", extras = [\"fast\"]}");
        let more = one.clone() + &group("two", "b = \"*\"");
        let lock = fast.clone() + &poetry_package("b", "1.0", "a = \"<2\"");
        let want = [
            "left 1.0 dev",
            "left 1.0; or none compile",
            "left 2.0 compile",
        ];
        assert_eq!(of("left = \"*\"", &more, &lock, &["left"]), want);
        // The same for an extra.
        let main = "left = {version = \"*\", optional = true}";
        let extra = format!("[tool.poetry.extras]\nx = [\"left\"]\n{more}");
        assert_eq!(
            of(main, &extra, &lock, &["left"]),
            [
                "left 1.0 dev",
                "left 1.0; or none optional",
                "left 2.0 optional"
            ]
        );
        // Two of three bring it, and not all of them.
        let more = more + &group("three", "d = \"*\"");
        let lock = fast
            + &poetry_package("b", "1.0", "")
            + &poetry_package("b", "2.0", "a = \"<2\"")
            + &poetry_package("d", "1.0", "b = \"<2\"");
        let want = [
            "left 1.0; or none compile",
            "left 1.0; or none dev",
            "left 2.0 compile",
        ];
        assert_eq!(of("left = \"*\"", &more, &lock, &["left"]), want);
        let three = lock + "[extras]\nx = [\"a\"]\ny = [\"d\"]\n";
        // An extra of the project with one group of two.
        let more = group("one", "a = \"*\"") + &group("two", "b = \"*\"");
        let main = "left = {version = \"*\", optional = true}";
        let extra = format!("[tool.poetry.extras]\nx = [\"left\"]\n{more}");
        assert_eq!(
            of(main, &extra, &old_a, &["left"]),
            [
                "left 1.0 dev",
                "left 1.0; or none optional",
                "left 2.0 optional"
            ]
        );
        // An extra counts only when it is asked for where a marker names it, and
        // for Poetry 1 always.
        let optional = |name: &str, e: &str| {
            format!("{name} = {{version = \"*\", optional = true, markers = \"extra == '{e}'\"}}")
        };
        let main = format!(
            "left = \"*\"\n{}\n{}",
            optional("a", "x"),
            optional("b", "y")
        );
        let extras = "[tool.poetry.extras]\nx = [\"a\"]\ny = [\"b\"]";
        let lock = old_a.replace("[package.dep", "optional = true\n[package.dep")
            + "[extras]\nx = [\"a\"]\ny = [\"b\"]\n";
        assert_eq!(
            of(&main, extras, &lock, &["left", "a"]),
            [
                "a 1.0 optional",
                "a 2.0; or none optional",
                "left 1.0; or none compile",
                "left 1.0; or none optional",
                "left 2.0 compile"
            ]
        );
        // The same without anything that depends on it.
        let lone = lock.replace("left = \"<2\"", "");
        let without = main.replace("left = \"*\"", "");
        assert_eq!(
            of(&without, extras, &lone, &["a"]),
            ["a 1.0 optional", "a 2.0; or none optional"]
        );
        // One without such a marker counts for both beside one that has it.
        let mixed = format!(
            "left = \"*\"\ntool = {{version = \"*\", optional = true}}\n{}",
            optional("z", "x")
        );
        let tool = poetry_package("tool", "1.0", "left = \"<2\"") + &poetry_package("z", "1.0", "");
        let tables = "[tool.poetry.extras]\nx = [\"z\"]\ny = [\"tool\"]";
        assert_eq!(
            of(&mixed, tables, &tool, &["left"]),
            [
                "left 1.0 compile",
                "left 1.0 optional",
                "left 2.0; not installed dev"
            ]
        );
        // One of two extras together with a group.
        let some = format!(
            "left = \"*\"\n{}\n{}",
            optional("a", "x").replace("optional", "extras = [\"fast\"], optional"),
            optional("d", "y")
        );
        let tables = format!(
            "[tool.poetry.extras]\nx = [\"a\"]\ny = [\"d\"]\n{}",
            group("one", "b = \"*\"")
        );
        assert_eq!(
            of(&some, &tables, &three, &["left"]),
            [
                "left 1.0; or none compile",
                "left 1.0; or none optional",
                "left 2.0 compile"
            ]
        );
        // Without that marker it is as if both were asked for.
        let main = main.replace(", markers = \"extra == 'x'\"", "");
        let main = main.replace(", markers = \"extra == 'y'\"", "");
        assert_eq!(
            of(&main, extras, &lock, &["left", "a"]),
            [
                "a 1.0 optional",
                "a 2.0; not installed dev",
                "left 1.0; not installed dev",
                "left 2.0 compile"
            ]
        );
        // One that no extra has counts too.
        let old = poetry_package("old", "1.0", "left = \"<2\"");
        let main = "left = \"*\"\nold = {version = \"*\", optional = true}";
        assert_eq!(
            of(main, "", &old, &["left"]),
            ["left 1.0 compile", "left 2.0; not installed dev"]
        );
        // A lockfile that says what the development alone has.
        let dev = |g: &str| format!("category = \"{g}\"\n[package.dep");
        let lock = left.replacen("[package.dep", &dev("dev"), 1).replace(
            "version = \"2.0\"\n[package.dep",
            &format!("version = \"2.0\"\n{}", dev("main")),
        ) + &poetry_package("old", "1.0", "left = \"<2\"")
            .replace("[package.dep", &dev("dev"));
        let more = group("dev", "old = {version = \"*\", platform = \"win32\"}");
        let mut rows = poetry_rows("left = \"*\"", &more, &lock);
        rows.retain(|r| r.starts_with("left"));
        // On Windows the project has the older one together with the group.
        let want = [
            "left 1.0 dev",
            "left 1.0; or none compile",
            "left 2.0 compile",
        ];
        assert_eq!(rows, want);
    }

    /// Poetry installs an optional package without its extra where something else
    /// names it under a marker that is not met.
    #[test]
    fn an_optional_package_that_a_group_names_too_may_be_there() {
        let left = poetry_package("left", "1.0", "") + &poetry_package("left", "2.0", "");
        let main = "left = [{version = \"<2\", python = \"<3.12\", optional = true}, {version = \">=2\", python = \">=3.12\", optional = true}]";
        let of = |main: &str, dev: &str, lock: &str| {
            let more = format!(
                "[tool.poetry.extras]\nx = [\"left\"]\n[tool.poetry.group.dev.dependencies]\n{dev}"
            );
            let lock = left.clone() + lock + "[extras]\nx = [\"left\"]\n";
            let mut rows = poetry_rows(main, &more, &lock);
            rows.retain(|r| r.starts_with("left"));
            rows
        };
        let optional = ["left 1.0 optional", "left 2.0 optional"];
        let want = |more: &[&'static str]| {
            let mut all = [&optional[..], more].concat();
            all.sort_unstable();
            all
        };
        let dev = "left = {version = \"*\", python = \">=3.12\"}";
        assert_eq!(
            of(main, dev, ""),
            want(&["left 1.0; or none dev", "left 2.0 dev"])
        );
        // Also where the group needs it for another package, and only a version
        // that this one takes.
        let tool = poetry_package(
            "tool",
            "1.0",
            "left = {version = \">=2\", python = \">=3.12\"}",
        );
        assert_eq!(of(main, "tool = \"*\"", &tool), want(&["left 2.0 dev"]));
        // What another package names is not told by that.
        let tool = poetry_package(
            "tool",
            "1.0",
            "left = {version = \"*\", python = \">=3.12\"}",
        );
        let main = format!("{main}\ntool = \"*\"");
        assert_eq!(of(&main, "", &tool), want(&["left 2.0 runtime"]));
        // What comes along with such a one is there too.
        let deep = left.replacen(
            "[package.dependencies]\n",
            "[package.dependencies]\nmore = \"*\"\n",
            1,
        ) + &poetry_package("more", "1.0", "");
        let more = format!(
            "[tool.poetry.extras]\nx = [\"left\"]\n[tool.poetry.group.dev.dependencies]\n{dev}"
        );
        let first = main.split('\n').next().unwrap();
        let rows = poetry_rows(first, &more, &(deep + "[extras]\nx = [\"left\"]\n"));
        assert_eq!(
            rows[4..],
            [
                "more 1.0; Poetry version decides optional",
                "more 1.0; or none dev"
            ]
        );
        assert_eq!(of(main.split('\n').next().unwrap(), "", ""), optional);
    }

    /// An optional package without an extra, in the older formats, and one that
    /// no platform has.
    #[test]
    fn a_lone_optional_package_is_not_installed() {
        let main = "solo = {version = \"*\", optional = true}";
        let of = |more: &str| {
            let lock = poetry_package("solo", "1.0", "").replace(
                "[package.dep",
                &format!("optional = true\n{more}\n[package.dep"),
            );
            poetry_rows(main, "", &lock)
        };
        let not = ["solo 1.0; not installed optional"];
        assert_eq!(of(""), not);
        assert_eq!(of("category = \"main\""), not);
        assert_eq!(of("groups = [\"main\"]\nmarkers = \"<empty>\""), not);
        assert_eq!(
            of("groups = [\"main\"]"),
            ["solo 1.0; Poetry version decides runtime"]
        );
    }

    /// The version of each of a row of packages depends on that of the one
    /// before. A long row is not followed to its end, and the rest left open.
    #[test]
    fn a_long_row_of_choices_is_left_open() {
        let last = |n: usize| {
            let mut lock = String::new();
            for i in 0..n {
                lock += &format!(
                    "[[package]]\nname = \"p{i}\"\nversion = \"1.0\"\n[package.dependencies]\np{} = \"<2\"\n[[package]]\nname = \"p{i}\"\nversion = \"2.0\"\n",
                    i + 1
                );
            }
            lock += "[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n";
            let py = "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\np0 = \"<2\"\n";
            let files = [file("pyproject.toml", py), file("poetry.lock", &lock)];
            let mut rows = locked_rows(&run(&files));
            rows.retain(|r| r.starts_with(&format!("p{} ", n - 1)));
            rows
        };
        assert_eq!(last(6), ["p5 1.0 runtime", "p5 2.0; not installed dev"]);
        let open = ["p39 1.0; or none runtime", "p39 2.0; not installed dev"];
        assert_eq!(last(40), open);
    }

    /// Each group is installed alone, with the project, and with all others.
    #[test]
    fn a_group_can_have_another_version_beside_others() {
        let entries: String = ["1.0", "2.0", "3.0"]
            .map(|v| format!("[[package]]\nname = \"left\"\nversion = \"{v}\"\n"))
            .concat();
        let lock = entries + "[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n";
        let py = "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = \"<3\"\n[tool.poetry.group.dev.dependencies]\nleft = \"*\"\n[tool.poetry.group.test.dependencies]\nleft = \"<2\"\n";
        let rows = locked_rows(&run(&[
            file("pyproject.toml", py),
            file("poetry.lock", &lock),
        ]));
        let want = [
            "left 1.0 dev",
            "left 1.0 test",
            // With the tests.
            "left 1.0; or none compile",
            "left 2.0 compile",
            "left 2.0 dev",
            "left 3.0 dev",
        ];
        assert_eq!(rows, want);
    }

    /// The rows for a project of Poetry and its lockfile, each entry with what
    /// it says after its version.
    fn rows_of_poetry(py: &str, entries: &[(&str, &str, &str)], end: &str) -> Vec<String> {
        let mut lock = String::new();
        for (name, version, more) in entries {
            lock += &format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{more}\n");
        }
        let v = if lock.contains("groups = ") {
            "2.1"
        } else {
            "2.0"
        };
        lock += &format!("{end}[metadata]\nlock-version = \"{v}\"\npython-versions = \"^3.11\"\n");
        let py = format!(
            "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{py}"
        );
        locked_rows(&run(&[
            file("pyproject.toml", &py),
            file("poetry.lock", &lock),
        ]))
    }

    /// What an extra brings goes by the names of packages: with it Poetry
    /// installs an optional package that another optional one needs, also where
    /// the extra itself does not lead to it.
    #[test]
    fn an_extra_installs_what_another_optional_package_needs() {
        let win = "markers = \"sys_platform == 'win32'\"";
        let py = "web = \"*\"\nb = {version = \"*\", optional = true}\na = {version = \"*\", optional = true, markers = \"sys_platform == 'linux'\"}\n[tool.poetry.extras]\nx = [\"a\"]\n";
        let need = |what: &str, on: &str| {
            format!("optional = true\n[package.dependencies]\n{what} = {{version = \"*\"{on}}}")
        };
        let on_win = format!(", {win}");
        let of = |b: &str, more: &[(&str, &str, &str)]| {
            let a = need("left", &on_win);
            let mut all = vec![("a", "1.0", a.as_str()), ("b", "1.0", b)];
            let left = need("more", "");
            all.extend([
                ("left", "1.0", left.as_str()),
                ("more", "1.0", "optional = true"),
            ]);
            all.push(("web", "1.0", ""));
            all.extend(more);
            rows_of_poetry(py, &all, "[extras]\nx = [\"a\"]\n")
        };
        // `b` has `a` on Windows, and with the extra it is installed there.
        assert_eq!(
            of(&need("a", &on_win), &[]),
            [
                "a 1.0 optional",
                "b 1.0; not installed optional",
                "left 1.0 optional",
                "more 1.0 optional",
                "web 1.0 compile"
            ]
        );
        // Without `a` there, Poetry 1.8 alone goes from it to `left`.
        assert_eq!(
            of(&need("left", &on_win), &[]),
            [
                "a 1.0 optional",
                "b 1.0; not installed optional",
                "left 1.0; Poetry version decides optional",
                "more 1.0; Poetry version decides optional",
                "web 1.0 compile"
            ]
        );
        // Several versions of another package change nothing.
        let two = of(
            &need("left", &on_win),
            &[("odd", "1.0", ""), ("odd", "2.0", "")],
        );
        assert_eq!(two[2], "left 1.0; Poetry version decides optional");
        // What no name leads to stays out.
        let none = rows_of_poetry(
            py,
            &[
                ("a", "1.0", "optional = true"),
                ("b", "1.0", &need("left", "")),
                ("left", "1.0", "optional = true"),
            ],
            "[extras]\nx = [\"a\"]\n",
        );
        assert_eq!(none[2], "left 1.0; not installed optional");
    }

    /// Which versions of Poetry come from an extra to `left` when `b`, which is
    /// optional too, has what is on the way: 1.8 goes from name to name, and 2
    /// where the markers are met. The rows are what 1.8.5, 2.0.1, 2.1.4, 2.2.1,
    /// 2.3.4 and 2.5.3 install.
    #[test]
    fn the_way_of_an_extra_is_told_apart_for_each_poetry() {
        const WIN: &str = "markers = \"sys_platform == 'win32'\"";
        const LINUX: &str = "markers = \"sys_platform == 'linux'\"";
        const OLD: &str = "python = \"<3.12\"";
        const NEW: &str = "python = \">=3.12\"";
        const S: &str = "optional = true, markers = \"extra == 's'\"";
        const YES: &str = "left 1.0 optional";
        const BY: &str = "left 1.0; Poetry version decides optional";
        const NOT: &str = "left 1.0; not installed optional";
        const NEVER: &str = "left 1.0; not installed dev";
        const B: &str = "b = {version = \"*\", optional = true}";
        const X: &str = "x = [\"a\"]";
        let need = |name: &str, on: &str| match on {
            "" => format!("{name} = \"*\"\n"),
            on => format!("{name} = {{version = \"*\", {on}}}\n"),
        };
        let mid = |on: &str| need("mid", on);
        let left = |on: &str| need("left", on);
        // The needs of `a`, `b` and the versions of `mid`, what `b` is for, the
        // extras, the tables after them, and the rows of `left`.
        let check = |a: &str,
                     b: &str,
                     mids: &[&str],
                     (own, x, more): (&str, &str, &str),
                     want: &[&str]| {
            let optional =
                |needs: &str| format!("optional = true\n[package.dependencies]\n{needs}");
            let versions = ["1.0", "2.0"];
            let texts: Vec<String> = [a, b].iter().chain(mids).map(|n| optional(n)).collect();
            let mut all = vec![
                ("a", "1.0", texts[0].as_str()),
                ("b", "1.0", texts[1].as_str()),
            ];
            // Its extra `s` needs `left`.
            let more_mids = texts[2..].iter().map(|t| match t.contains("extra ==") {
                true => format!("{t}[package.extras]\ns = [\"left\"]"),
                false => t.clone(),
            });
            let more_mids: Vec<String> = more_mids.collect();
            all.push(("left", "1.0", "optional = true"));
            all.extend(
                more_mids
                    .iter()
                    .zip(versions)
                    .map(|(t, v)| ("mid", v, t.as_str())),
            );
            let py = format!(
                "a = {{version = \"*\", optional = true}}\n{own}\n[tool.poetry.extras]\n{x}\n{more}\n"
            );
            let mut rows = rows_of_poetry(&py, &all, &format!("[extras]\n{x}\n"));
            rows.retain(|r| r.starts_with("left"));
            assert_eq!(rows, want, "{a} {b} {mids:?} {own} {x} {more}");
        };
        let lone = (B, X, "");
        // The markers on the way exclude each other, of platforms and versions.
        check(&mid(WIN), &mid(""), &[&left(LINUX)], lone, &[BY]);
        check(&mid(OLD), &mid(""), &[&left(NEW)], lone, &[BY]);
        // They do not, or `mid` is there for the extra on all of them.
        check(&mid(WIN), &mid(""), &[&left("")], lone, &[YES]);
        check(&mid(""), &mid(""), &[&left(LINUX)], lone, &[YES]);
        // `b` has `left` itself: from `mid` Poetry 2 comes to it only where that
        // needs it.
        check(
            &mid(WIN),
            &(mid("") + &left("")),
            &[&left(LINUX)],
            lone,
            &[BY],
        );
        check(&mid(WIN), &left(LINUX), &[&left(WIN)], lone, &[YES]);
        check(&left(WIN), &left(LINUX), &[""], lone, &[YES]);
        // Nothing has it where a name leads to it, or no name does.
        check(&mid(WIN), &mid(WIN), &[&left(LINUX)], lone, &[NEVER]);
        check("", &left(""), &[""], lone, &[NOT]);
        // Another extra has the way for all.
        let two = "x = [\"a\"]\ny = [\"b\"]";
        check(&mid(WIN), &mid(""), &[&left(LINUX)], (B, two, ""), &[YES]);
        // A marker that names the extra of `b`: 1.8 has `b` always, and 2 with it.
        let marked = "b = {version = \"*\", optional = true, markers = \"extra == 'y'\"}";
        check(
            &mid(WIN),
            &mid(""),
            &[&left(LINUX)],
            (marked, two, ""),
            &[YES],
        );
        check(&mid(WIN), &mid(""), &[&left(LINUX)], (marked, X, ""), &[BY]);
        // Without it 2 never has `b`: what `a` needs on its way is not there.
        check(&left(WIN), &left(LINUX), &[""], (marked, X, ""), &[YES]);
        // A group has `b` where its marker is met: with it `left` is there.
        let dev = |on: &str| format!("[tool.poetry.group.dev.dependencies]\n{}", need("b", on));
        let row = "left 1.0 dev";
        check(
            &mid(WIN),
            &mid(""),
            &[&left(LINUX)],
            (B, X, &dev(LINUX)),
            &[row, BY],
        );
        check(
            &mid(WIN),
            &mid(""),
            &[&left(LINUX)],
            ("", X, &dev("")),
            &[row],
        );
        // The extra of `mid` that `b` asks for has `left`.
        let with_s = "mid = {version = \"*\", extras = [\"s\"]}\n";
        check(&mid(WIN), with_s, &[&left(S)], lone, &[YES]);
        let on_linux = left(S).replace("extra ==", "sys_platform == 'linux' and extra ==");
        check(&mid(WIN), with_s, &[&on_linux], lone, &[BY]);
        check(&mid(""), &left(""), &[&left(S)], lone, &[BY]);
        // Of two versions of `mid` 1.8 reads the last one, and 2 the one that is
        // there.
        let forks = format!("mid = [{{version = \"<2\", {OLD}}}, {{version = \">=2\", {NEW}}}]\n");
        check(
            &mid(""),
            &forks,
            &[&left(""), ""],
            lone,
            &["left 1.0; Poetry version decides optional"],
        );
        check(&mid(""), &forks, &["", &left("")], lone, &[YES]);
        check(&mid(WIN), &forks, &["", &left(LINUX)], lone, &[BY]);
        check(&mid(WIN), &forks, &[&left(LINUX), ""], lone, &[NOT]);
        // Around in a circle.
        let around = left(LINUX) + &need("b", "");
        check(&mid(WIN), &mid(""), &[&around], lone, &[BY]);
        // What the project has anyway is no matter of the version.
        let main = format!("{B}\nleft = \"*\"");
        check(
            &mid(""),
            &forks,
            &[&left(""), ""],
            (&main, X, ""),
            &["left 1.0 compile", YES],
        );
        check(
            &mid(WIN),
            &mid(""),
            &[&left(LINUX)],
            (&main, X, ""),
            &["left 1.0 compile"],
        );
        // `a` is for Linux, and `b` has it on Windows. Where it is not known
        // whether it needs `left` there, 2 may come to it.
        for (on, want) in [
            ("sys_platform == 'win32'", YES),
            (
                "sys_platform == 'win32' and python_version in '3.11 3.12'",
                "left 1.0; or none optional",
            ),
            ("sys_platform == 'darwin'", BY),
        ] {
            let a = format!(
                "optional = true\n[package.dependencies]\n{}",
                left(&format!("markers = \"{on}\""))
            );
            let b = format!(
                "optional = true\n[package.dependencies]\n{}{}",
                need("a", WIN),
                left("")
            );
            let py = format!(
                "a = {{version = \"*\", optional = true, {LINUX}}}\n{B}\n[tool.poetry.extras]\n{X}\n"
            );
            let all = [
                ("a", "1.0", a.as_str()),
                ("b", "1.0", &b),
                ("left", "1.0", "optional = true"),
            ];
            let rows = rows_of_poetry(&py, &all, &format!("[extras]\n{X}\n"));
            assert_eq!(rows[2], want, "{on}");
        }
    }

    /// The same where what is on the way has an extra, comes from the project, or
    /// is there in one of several versions.
    #[test]
    fn the_way_of_an_extra_goes_by_what_is_there() {
        const WIN: &str = "sys_platform == 'win32'";
        const LINUX: &str = "sys_platform == 'linux'";
        let need = |name: &str, on: &str| match on {
            "" => format!("{name} = \"*\"\n"),
            on => format!("{name} = {{version = \"*\", markers = \"{on}\"}}\n"),
        };
        // The main table without `a` and `b`, the entries as name, version and
        // needs, and what is said of the last one.
        let of = |main: &str, more: &str, entries: &[(&str, &str, String)]| {
            let texts: Vec<String> = entries
                .iter()
                .map(|(_, _, needs)| {
                    let of_s = needs.contains("extra ==");
                    let extras = if of_s {
                        "[package.extras]\ns = [\"left\"]"
                    } else {
                        ""
                    };
                    format!("optional = true\n[package.dependencies]\n{needs}{extras}")
                })
                .collect();
            let all = entries.iter().zip(&texts);
            let all: Vec<_> = all.map(|((n, v, _), t)| (*n, *v, t.as_str())).collect();
            let py = format!("{main}\n[tool.poetry.extras]\nx = [\"a\"]\n{more}\n");
            let mut rows = rows_of_poetry(&py, &all, "[extras]\nx = [\"a\"]\n");
            let last = entries.last().unwrap().0;
            rows.retain(|r| r.starts_with(&format!("{last} ")));
            rows
        };
        let optional = |name: &str| format!("{name} = {{version = \"*\", optional = true}}\n");
        let both = optional("a") + &optional("b");
        let by = "left 1.0; Poetry version decides optional";
        let open = "left 1.0; or none optional";
        let none = String::new;
        // `p` has its extra on Linux alone, and that needs `left` on Windows.
        let on_s = format!(
            "left = {{version = \"*\", optional = true, markers = \"{WIN} and extra == 's'\"}}\n"
        );
        let with_s = format!("p = {{version = \"*\", extras = [\"s\"], markers = \"{LINUX}\"}}\n");
        let entries = [
            ("a", "1.0", need("p", "")),
            ("b", "1.0", with_s + &need("left", WIN)),
            ("p", "1.0", on_s),
            ("left", "1.0", none()),
        ];
        assert_eq!(of(&both, "", &entries), [by]);
        // The project has `a` on Linux, and the extra never has it.
        let never = "a = {version = \"*\", optional = true, markers = \"python_version < '3.9'\"}\nweb = \"*\"\n";
        let entries = [("web", "1.0", need("a", LINUX)), ("a", "1.0", none())];
        assert_eq!(of(never, "", &entries), ["a 1.0 runtime"]);
        // `b` has the marker of an extra that nothing has: 1.8 has it always.
        let marked = format!(
            "a = {{version = \"*\", optional = true, markers = \"{LINUX}\"}}\nb = {{version = \"*\", optional = true, markers = \"extra == 'y'\"}}\n"
        );
        let entries = [
            ("a", "1.0", need("left", WIN)),
            ("b", "1.0", need("a", WIN)),
            ("left", "1.0", none()),
        ];
        assert_eq!(of(&marked, "", &entries), [open]);
        // The older `mid` needs `left` on Windows too. With a group another
        // version can be there than without.
        let dev = "[tool.poetry.group.dev.dependencies]\nweb = \"*\"";
        let entries = [
            ("a", "1.0", need("mid", WIN)),
            ("b", "1.0", need("left", "")),
            ("mid", "1.0", need("left", "")),
            ("mid", "2.0", need("left", LINUX)),
            ("web", "1.0", none()),
            ("left", "1.0", none()),
        ];
        assert_eq!(of(&both, "", &entries), [by]);
        assert_eq!(of(&both, dev, &entries), [open]);
        // Only one of two versions of `z` has it, and which is there is not said.
        let entries = [
            ("a", "1.0", need("mid", WIN)),
            ("b", "1.0", need("mid", "") + "z = \"9\"\n"),
            ("mid", "1.0", none()),
            ("mid", "1.1", need("left", "python_version < '3.9'")),
            ("z", "1.0", need("left", "")),
            ("z", "2.0", none()),
            ("left", "1.0", none()),
        ];
        assert_eq!(of(&both, "", &entries), [open]);
        // The project names `left` on Windows, and on Linux `b` has it: it is
        // there without the extra, which comes to it by name.
        let named = optional("a") + &optional("b") + &need("left", WIN);
        let entries = [
            ("a", "1.0", need("b", WIN)),
            ("b", "1.0", need("left", LINUX)),
            ("left", "1.0", none()),
        ];
        assert_eq!(of(&named, "", &entries), ["left 1.0 compile"]);
        // The extra never has `a` itself, and the older one that `b` has needs one
        // of two versions: not even for Poetry 2 is it said which.
        let never = "a = {version = \"*\", optional = true, markers = \"python_version < '3.9'\"}\n"
            .to_string() + &optional("b");
        let forks = "a = [{version = \"<2\", python = \"<3.12\"}, {version = \">=2\", python = \">=3.12\"}]\n";
        let entries = [
            ("a", "1.0", "z = \"9\"\n".to_string()),
            ("a", "2.0", none()),
            ("b", "1.0", forks.to_string()),
            ("z", "1.0", none()),
            ("z", "2.0", none()),
        ];
        assert_eq!(of(&never, "", &entries), ["z 1.0 || 2.0 optional"; 2]);
        // With the marker of an extra Poetry 1 has another version than Poetry 2.
        let marked =
            "web = \"*\"\na = {version = \"*\", optional = true, markers = \"extra == 'x'\"}\n";
        let entries = [
            ("a", "1.0", "left = \"<2\"\n".to_string()),
            ("web", "1.0", need("left", "")),
            ("left", "1.0", none()),
            ("left", "2.0", none()),
        ];
        let runtime: Vec<String> = of(marked, "", &entries);
        assert!(
            runtime.contains(&"left 1.0 || 2.0 runtime".to_string()),
            "{runtime:?}"
        );
    }

    /// What an extra and a group need has the word of the project in a lockfile
    /// before 1.5, and no Poetry installs it without them.
    #[test]
    fn a_category_does_not_say_that_the_project_needs_it() {
        let of = |category: &str, group: &str| {
            let mid = format!("category = \"{category}\"\noptional = false");
            let py = format!(
                "a = {{version = \"*\", optional = true}}\n[tool.poetry.extras]\nx = [\"a\"]\n[tool.poetry.group.dev.dependencies]\n{group}\n"
            );
            let a = "category = \"main\"\noptional = true\n[package.dependencies]\nmid = \"*\"";
            let mut rows = rows_of_poetry(
                &py,
                &[("a", "1.0", a), ("mid", "1.0", &mid)],
                "[extras]\nx = [\"a\"]\n",
            );
            rows.retain(|r| r.starts_with("mid"));
            rows
        };
        for category in ["main", "dev"] {
            let both = ["mid 1.0 dev", "mid 1.0 optional"];
            assert_eq!(of(category, "mid = \"*\""), both, "{category}");
        }
        // One that nothing known needs is believed.
        let py = "[tool.poetry.group.dev.dependencies]\n";
        for (category, want) in [("main", "mid 1.0 runtime"), ("dev", "mid 1.0 dev")] {
            let mid = format!("category = \"{category}\"\noptional = false");
            assert_eq!(rows_of_poetry(py, &[("mid", "1.0", &mid)], ""), [want]);
        }
    }

    /// What the project or a group names is not optional, also under a marker that
    /// is not met where something else has it. All that it needs there comes along
    /// without an extra, as with Poetry 1.8.5 to 2.5.3.
    #[test]
    fn what_is_named_under_a_marker_is_there_where_something_has_it() {
        const WIN: &str = "markers = \"sys_platform == 'win32'\"";
        const LINUX: &str = "markers = \"sys_platform == 'linux'\"";
        let of = |main: &str, group: &str, a: &str, more: &str| {
            let py = format!(
                "b = {{version = \"*\", optional = true}}\n{main}\n[tool.poetry.extras]\nx = [\"b\"]\n[tool.poetry.group.dev.dependencies]\n{group}\n"
            );
            let b = format!("optional = true\n[package.dependencies]\na = \"*\"\n{more}");
            let a = format!("[package.dependencies]\n{a}\n[package.extras]\ns = [\"left\"]");
            let all = [
                ("a", "1.0", a.as_str()),
                ("b", "1.0", &b),
                ("left", "1.0", ""),
            ];
            let mut rows = rows_of_poetry(&py, &all, "[extras]\nx = [\"b\"]\n");
            rows.retain(|r| r.starts_with("left"));
            rows
        };
        let named = format!("a = {{version = \"*\", {WIN}}}");
        let left = |on: &str| format!("left = {{version = \"*\", {on}}}");
        // `b`, which nobody asked for, has `a` on Linux too.
        let extra = "left 1.0 optional";
        assert_eq!(of("", &named, &left(LINUX), ""), ["left 1.0 dev", extra]);
        assert_eq!(
            of(&named, "", &left(LINUX), ""),
            [extra, "left 1.0 runtime"]
        );
        // The marker is one that is not known.
        let odd = "markers = \"sys_platform == 'linux' and python_version in '3.11 3.12'\"";
        let open = "left 1.0; or none dev";
        assert_eq!(of("", &named, &left(odd), ""), [extra, open]);
        let of_s = left("optional = true, markers = \"extra == 's'\"");
        let with_s = "a = {version = \"*\", extras = [\"s\"]}";
        let bare = "b = {version = \"*\", optional = true}\n";
        let py = format!(
            "{bare}[tool.poetry.extras]\nx = [\"b\"]\n[tool.poetry.group.dev.dependencies]\n{named}\n"
        );
        let a = format!("[package.dependencies]\n{of_s}\n[package.extras]\ns = [\"left\"]");
        let b = format!("optional = true\n[package.dependencies]\n{with_s}");
        let all = [
            ("a", "1.0", a.as_str()),
            ("b", "1.0", &b),
            ("left", "1.0", ""),
        ];
        // Only `a` with an extra has it, and the group does not name that one.
        let rows = rows_of_poetry(&py, &all, "[extras]\nx = [\"b\"]\n");
        assert_eq!(
            rows,
            ["a 1.0 dev", "a 1.0 optional", "b 1.0 optional", extra]
        );
        // Named with an extra it is another package than the one without.
        let other = named.replace("version", "extras = [\"t\"], version");
        assert_eq!(of("", &other, &left(LINUX), ""), [extra]);
        // It is the one that something needs with the same extra. There `left`
        // comes along on Linux, with the extra `t` from Poetry 2.1 on alone.
        let with_t = py.replace(&named, &other);
        let b = b.replace("[\"s\"]", "[\"t\"]");
        let of_s = left("optional = true, markers = \"extra == 's' and sys_platform == 'linux'\"");
        let own = format!(
            "[package.dependencies]\n{of_s}\n[package.extras]\ns = [\"left\"]\nt = [\"a[s]\"]"
        );
        let plain = format!("[package.dependencies]\n{}", left(LINUX));
        let by = "left 1.0; Poetry version decides optional";
        for (a, want) in [(plain, [extra, open]), (own, [by, open])] {
            let all = [
                ("a", "1.0", a.as_str()),
                ("b", "1.0", &b),
                ("left", "1.0", ""),
            ];
            let mut rows = rows_of_poetry(&with_t, &all, "[extras]\nx = [\"b\"]\n");
            rows.retain(|r| r.starts_with("left"));
            rows.sort_unstable_by_key(|r| r.ends_with("dev"));
            assert_eq!(rows, want);
        }
        // An extra of what it needs comes along.
        let a = "[package.dependencies]\np = {version = \"*\", extras = [\"s\"]}";
        let p = format!("[package.dependencies]\n{of_s}\n[package.extras]\ns = [\"left\"]");
        let b = "optional = true\n[package.dependencies]\na = {version = \"*\", markers = \"sys_platform == 'linux'\"}";
        let all = [
            ("a", "1.0", a),
            ("b", "1.0", b),
            ("p", "1.0", p.as_str()),
            ("left", "1.0", ""),
        ];
        let never = named.replace("win32", "win32' and sys_platform != 'win32");
        let py = py.replace(&named, &never);
        let rows = rows_of_poetry(&py, &all, "[extras]\nx = [\"b\"]\n");
        assert_eq!(rows[3..5], ["left 1.0 dev", extra]);
        // A version that the group does not take is not its own.
        let old = named.replace("\"*\"", "\">=2\"");
        assert_eq!(of("", &old, &left(LINUX), ""), [extra]);
    }

    /// What the project or a group names is there without its extra only with the
    /// Poetry that has what else needs it. Poetry 2 leaves out an optional package
    /// with the marker of an extra that is not asked for, and Poetry 1.8 does not.
    /// The rows are what 1.8.5, 2.0.1, 2.1.4, 2.2.1, 2.3.4 and 2.5.3 install.
    #[test]
    fn what_is_named_again_goes_by_the_marker_of_an_extra() {
        let on = |name: &str, marker: &str| match marker {
            "" => format!("{name} = \"*\"\n"),
            _ => format!("{name} = {{version = \"*\", markers = \"{marker}\"}}\n"),
        };
        let of = |b: &str, main: &str, group: &str, lock: &[(&str, &str)]| {
            let groups = if lock[0].1.contains("groups = ") {
                ""
            } else {
                "optional = true\n"
            };
            let py = format!(
                "b = {{version = \"*\", optional = true{b}}}\n{main}\n[tool.poetry.extras]\nx = [\"b\"]\n[tool.poetry.group.dev.dependencies]\n{group}\n"
            );
            let first = format!("{groups}{}", lock[0].1);
            let mut all = vec![(lock[0].0, "1.0", first.as_str())];
            all.extend(lock[1..].iter().map(|(n, more)| (*n, "1.0", *more)));
            rows_of_poetry(&py, &all, "[extras]\nx = [\"b\"]\n")
        };
        let marked = ", markers = \"extra == 'x'\"";
        let win = "platform_system == 'Windows'";
        let c = format!("[package.dependencies]\n{}", on("b", "os_name == 'posix'"));
        let lock = [
            ("b", "[package.dependencies]\nc = \"*\""),
            ("c", c.as_str()),
        ];
        let extra = ["b 1.0 optional", "c 1.0 dev", "c 1.0 optional"];
        let by = "b 1.0; Poetry version decides dev";
        // `c` is for Windows alone, and `b` has it elsewhere with 1.8.
        let rows = of(marked, "", &on("c", win), &lock);
        assert_eq!(rows, [extra[0], by, extra[1], extra[2]]);
        let main = of(marked, &on("c", win), "", &lock);
        let by_run = "b 1.0; Poetry version decides runtime";
        assert_eq!(main, [extra[0], by_run, "c 1.0 compile", extra[2]]);
        // Without the marker both have `b`.
        let rows = of("", "", &on("c", win), &lock);
        assert_eq!(rows, ["b 1.0 dev", extra[0], extra[1], extra[2]]);
        // Another optional package brings it with both of them.
        let a = "a = {version = \"*\", optional = true}";
        let two = [
            lock[0],
            lock[1],
            ("a", "optional = true\n[package.dependencies]\nc = \"*\""),
        ];
        let rows = of(marked, a, &on("c", win), &two);
        assert!(rows.contains(&"b 1.0 dev".to_string()), "{rows:?}");
        // Whether the marker is met is not known.
        let odd = "platform_system == 'Linux' and python_version in '3.11 3.12'";
        let c_odd = format!("[package.dependencies]\n{}", on("b", odd));
        let rows = of(marked, "", &on("c", win), &[lock[0], ("c", &c_odd)]);
        assert_eq!(rows[1], "b 1.0; or none dev");
        // Or it is too deep to be read.
        let deep = format!("{}os_name == 'posix'{}", "(".repeat(300), ")".repeat(300));
        let c_deep = format!("[package.dependencies]\n{}", on("b", &deep));
        let rows = of("", "", &on("c", win), &[lock[0], ("c", &c_deep)]);
        assert_eq!(rows[1], "b 1.0; or none dev");
        // In a lockfile with groups that has it for the extra alone it is told too.
        let of_main = "groups = [\"main\"]\n";
        let in_both = "groups = [\"main\", \"dev\"]\n";
        let b_in = format!("optional = true\n{of_main}{}", lock[0].1);
        let rows = of(
            "",
            "",
            &on("c", win),
            &[("b", &b_in), ("c", &format!("{in_both}{c_odd}"))],
        );
        assert!(rows.contains(&"b 1.0; or none dev".to_string()), "{rows:?}");
        // Poetry 1.8 does not read the extras of `[project]`: no version has `b`.
        let py = "[project]\nname = \"app\"\ndependencies = []\n[project.optional-dependencies]\nx = [\"b ; extra == 'x'\"]\n[tool.poetry.group.dev.dependencies]\n";
        let py = py.to_string() + &on("c", win);
        let text = |name: &str, more: &str| {
            format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n{more}\n")
        };
        let lock = text("b", &format!("optional = true\n{}", lock[0].1))
            + &text("c", &c)
            + "[extras]\nx = [\"b\"]\n[metadata]\nlock-version = \"2.0\"\n";
        let rows = locked_rows(&run(&[
            file("pyproject.toml", &py),
            file("poetry.lock", &lock),
        ]));
        assert_eq!(rows, ["b 1.0 optional", "c 1.0 dev", "c 1.0 optional"]);
        // The same in a lockfile with groups, where the entry has another marker
        // than the way to it.
        let main = "groups = [\"main\"]\n";
        let b = format!("optional = true\n{main}[package.dependencies]\nleft = \"*\"");
        let left = format!("{main}markers = \"sys_platform == 'linux'\"");
        let named = on("left", "python_version < '3.9'");
        for (b_of, want) in [
            ("", "left 1.0 runtime"),
            (marked, "left 1.0; Poetry version decides runtime"),
        ] {
            let rows = of(b_of, &named, "", &[("b", &b), ("left", &left)]);
            assert!(rows.contains(&want.to_string()), "{b_of} {rows:?}");
        }
    }

    /// A lockfile with groups is read in two ways: Poetry 2.3 goes by the groups
    /// and markers of the entries, and 1.8 to 2.2 choose the versions again by what
    /// is needed. What only one of them installs has a row that says so. The
    /// lockfiles are as Poetry 2.5.3 writes them, and the rows what 1.8.5, 2.0.1,
    /// 2.1.4, 2.2.1, 2.3.4 and 2.5.3 install.
    #[test]
    fn what_one_way_to_read_a_lockfile_with_groups_installs_has_a_row() {
        const WIN: &str = "markers = \"sys_platform == 'win32'\"";
        const LINUX: &str = "markers = \"sys_platform == 'linux'\"";
        const X: &str = "markers = \"extra == \\\"x\\\"\"";
        let need = |name: &str, on: &str| match on {
            "" => format!("[package.dependencies]\n{name} = \"*\"\n"),
            on => format!("[package.dependencies]\n{name} = {{version = \"*\", {on}}}\n"),
        };
        let of = |py: &str, all: &[(&str, String)], last: &str| {
            let all: Vec<_> = all.iter().map(|(n, t)| (*n, "1.0", t.as_str())).collect();
            let mut rows = rows_of_poetry(py, &all, "[extras]\nx = [\"a\"]\n");
            rows.retain(|r| r.starts_with(&format!("{last} ")));
            rows
        };
        let main = "groups = [\"main\"]\n";
        let optional = format!("optional = true\n{main}");
        let extras = "[tool.poetry.extras]\nx = [\"a\"]\n";
        // With the extra 1.8 alone comes by names from `a` to what `b` brings.
        let py = format!(
            "m = \"*\"\na = {{version = \"*\", optional = true}}\nb = {{version = \"*\", optional = true}}\n{extras}"
        );
        let all = [
            ("a", format!("{optional}{X}\n{}", need("mid", WIN))),
            ("b", format!("{optional}{}", need("mid", ""))),
            (
                "left",
                format!(
                    "{main}markers = \"sys_platform == \\\"win32\\\" or sys_platform == \\\"linux\\\"\""
                ),
            ),
            ("m", format!("{main}{}", need("left", WIN))),
            ("mid", format!("{optional}{}", need("left", LINUX))),
        ];
        let by = "left 1.0; Poetry version decides optional";
        assert_eq!(of(&py, &all, "left"), ["left 1.0 runtime", by]);
        // A `[project]` table is not read by 1.8.
        let new = "[project]\nname = \"app\"\ndependencies = [\"m\"]\n[project.optional-dependencies]\nx = [\"a\"]\n";
        let mut lock = String::new();
        for (name, more) in &all {
            lock += &format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n{more}\n");
        }
        lock += "[extras]\nx = [\"a\"]\n[metadata]\nlock-version = \"2.1\"\n";
        let rows = locked_rows(&run(&[
            file("pyproject.toml", new),
            file("poetry.lock", &lock),
        ]));
        assert!(!rows.contains(&by.to_string()), "{rows:?}");
        // The lockfile has `a` for the extra alone, and the project needs it too.
        let py = format!("a = [\"*\", {{version = \"*\", optional = true}}]\n{extras}");
        let all = [
            ("a", format!("{main}{X}\n{}", need("c", ""))),
            ("c", format!("{main}{X}\n")),
        ];
        let both = |name: &str, scope: &str| {
            let by = format!("{name} 1.0; Poetry version decides {scope}");
            let mut rows = [format!("{name} 1.0 optional"), by];
            rows.sort_unstable();
            rows
        };
        assert_eq!(of(&py, &all, "a"), both("a", "compile"));
        assert_eq!(of(&py, &all, "c"), both("c", "runtime"));
        // For the group `test` Poetry 2.3 does not install `e`, as `c` needs it on
        // Linux, where `test` has nothing. 1.8 to 2.2 have `c` there for `a`.
        let py = format!(
            "a = {{version = \"*\", optional = true}}\n{extras}[tool.poetry.group.dev.dependencies]\nc = \"*\"\n[tool.poetry.group.test.dependencies]\nb = {{version = \"*\", {WIN}}}\n"
        );
        let groups = "groups = [\"main\", \"dev\", \"test\"]\n";
        let on = |main: &str, dev: &str, test: &str| {
            let of = |g: &str, m: &str| match m {
                "" => String::new(),
                m => format!("{g} = \"{}\",", m.replace('"', "\\\"")),
            };
            let all = of("main", main) + &of("dev", dev) + &of("test", test);
            format!("{groups}markers = {{{}}}\n", all.trim_end_matches(','))
        };
        let (win, linux) = ("sys_platform == 'win32'", "sys_platform == 'linux'");
        let x_linux = "extra == 'x' and sys_platform == 'linux'";
        let c = format!("{}b = {{version = \"*\", {LINUX}}}\n", need("e", LINUX));
        let all = [
            ("a", format!("{optional}{X}\n{}", need("c", ""))),
            ("b", on(x_linux, linux, win) + &need("c", "")),
            ("c", on("extra == 'x'", "", win) + &c),
            ("e", on(x_linux, linux, "<empty>")),
        ];
        let want = [
            "e 1.0 dev",
            "e 1.0 optional",
            "e 1.0; Poetry version decides test",
        ];
        assert_eq!(of(&py, &all, "e"), want);
        // And where the lockfile has it for `test` though nothing leads there, only
        // the one that goes by the groups installs it.
        let py = format!("[tool.poetry.group.test.dependencies]\nb = {{version = \"*\", {WIN}}}\n");
        let all = [
            ("b", format!("groups = [\"test\"]\n{}", need("e", LINUX))),
            ("e", format!("groups = [\"test\"]\n{LINUX}\n")),
        ];
        assert_eq!(of(&py, &all, "e"), ["e 1.0; Poetry version decides test"]);
        // An optional package that no extra has, with the marker of one.
        let marked = "{version = \"*\", optional = true, markers = \"extra == 'x'\"}";
        let py = format!("a = {marked}\ng = {marked}\n{extras}");
        let all = [
            ("a", format!("{optional}{X}\n")),
            ("g", format!("{optional}{X}\n{}", need("h", ""))),
            ("h", format!("{optional}{X}\n")),
        ];
        assert_eq!(of(&py, &all, "a"), ["a 1.0 optional"]);
        for name in ["g", "h"] {
            let by = format!("{name} 1.0; Poetry version decides optional");
            assert_eq!(of(&py, &all, name), [by]);
        }
    }

    /// An extra can name other extras of its own package (`dask[array]`). Poetry
    /// from 2.1 on follows these, whatever their markers, and an older one does not.
    /// The rows are what 1.4.2, 1.8.5, 2.0.1, 2.1.4, 2.2.1, 2.3.4 and 2.5.3 install.
    #[test]
    fn an_extra_can_name_extras_of_its_own_package() {
        let need = |name: &str, extra: &str| {
            format!(
                "{name} = {{version = \"*\", optional = true, markers = \"extra == '{extra}'\"}}\n"
            )
        };
        // `complete` has `frame` and that `array`, or as `extras` says.
        let dask = |extras: &str| {
            format!(
                "[package.dependencies]\n{}{}{}[package.extras]\narray-x = [\"numpy\"]\n{extras}\n",
                need("lz4", "complete"),
                need("numpy", "array-x"),
                need("pandas", "frame"),
            )
        };
        let steps =
            "complete = [\"dask[frame]\", \"lz4\"]\nframe = [\"dask[array-x]\", \"pandas\"]";
        // With `word` for what the entries are for.
        let of = |py: &str, word: &str, extras: &str, lock: &str, more: &str| {
            let text = |name: &str, rest: &str| {
                format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n{word}\n{rest}\n")
            };
            let lock = text("dask", &dask(extras))
                + &["lz4", "numpy", "pandas"].map(|n| text(n, "")).concat()
                + more
                + &format!("[metadata]\nlock-version = \"{lock}\"\n");
            let py = format!(
                "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{py}"
            );
            locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]))
        };
        let by = |scope: &str| {
            ["numpy", "pandas"].map(|n| format!("{n} 1.0; Poetry version decides {scope}"))
        };
        let formats = [
            ("category = \"main\"\noptional = false", "1.1"),
            ("category = \"main\"\noptional = false", "2.0"),
            ("optional = false", "2.0"),
            ("optional = false\ngroups = [\"main\"]", "2.1"),
        ];
        let main = "dask = {version = \"*\", extras = [\"complete\"]}\n";
        for (word, lock) in formats {
            let rows = of(main, word, steps, lock, "");
            let [numpy, pandas] = by("runtime");
            let want = ["dask 1.0 compile", "lz4 1.0 runtime", &numpy, &pandas];
            assert_eq!(rows, want, "{lock}");
            // However the names are written, in a circle, and whatever the marker.
            for extras in [
                "complete = [\"Dask[Frame]\", \"lz4\"]\nframe = [\"dask[array_x]\", \"pandas\"]",
                "complete = [\"dask[ frame , array.x ] (>=1)\", \"lz4\"]\nframe = [\"pandas\"]",
                "complete = [\"dask[frame]\", \"lz4\"]\nframe = [\"dask[ARRAY-X,complete]\", \"pandas\"]",
                "Complete = [\"dask[frame]\", \"lz4\"]\nFrame = [\"dask[array-x]\", \"pandas\"]",
                // Of two that are one name the last one counts.
                "complete = [\"lz4\"]\nComplete = [\"dask[frame]\", \"lz4\"]\nframe = [\"dask[array-x]\", \"pandas\"]",
                "complete = [\"dask[frame] ; python_version < '3.9'\", \"lz4\"]\nframe = [\"dask[array-x] ; sys_platform == 'win32'\", \"pandas\"]",
            ] {
                assert_eq!(of(main, word, extras, lock, ""), want, "{lock} {extras}");
            }
            // Nothing asks for the extra that names the others.
            let lz4 = main.replace("complete", "none");
            let rows = of(&lz4, word, steps, lock, "");
            assert!(
                !rows.iter().any(|r| r.ends_with(" 1.0 runtime")) || lock == "2.1",
                "{rows:?}"
            );
        }
        let last = "Complete = [\"dask[frame]\"]\ncomplete = [\"lz4\"]\nframe = [\"pandas\"]";
        let rows = of(main, "optional = false", last, "2.0", "");
        assert!(!rows.contains(&by("runtime")[1]), "{rows:?}");
        // A dependency can ask for it, and a group or an extra of the project.
        let mid = "[[package]]\nname = \"mid\"\nversion = \"1.0\"\noptional = false\n[package.dependencies]\ndask = {version = \"*\", extras = [\"Complete\"]}\n";
        let rows = of("mid = \"*\"\n", "", steps, "2.0", mid);
        let [numpy, pandas] = by("runtime");
        let want = [
            "dask 1.0 runtime",
            "lz4 1.0 runtime",
            "mid 1.0 compile",
            &numpy,
            &pandas,
        ];
        assert_eq!(rows, want);
        let dev = format!("[tool.poetry.group.dev.dependencies]\n{main}");
        let [numpy, pandas] = by("dev");
        let want = ["dask 1.0 dev", "lz4 1.0 dev", &numpy, &pandas];
        assert_eq!(of(&dev, "", steps, "2.0", ""), want);
        let extra = main.replace("extras", "optional = true, extras")
            + "[tool.poetry.extras]\nx = [\"dask\"]\n";
        let rows = of(
            &extra,
            "optional = true",
            steps,
            "2.0",
            "[extras]\nx = [\"dask\"]\n",
        );
        let [numpy, pandas] = by("optional");
        let want = ["dask 1.0 optional", "lz4 1.0 optional", &numpy, &pandas];
        assert_eq!(rows, want);
        // What each version comes to on another way is certain.
        let both = format!("{main}pandas = \"*\"\n");
        let rows = of(&both, "", steps, "2.0", "");
        assert!(rows.contains(&"pandas 1.0 compile".to_string()), "{rows:?}");
    }

    /// One package with very many extras that name each other: the work grows with
    /// the file, and nothing is cut short.
    #[test]
    fn many_extras_of_one_package_take_few_steps() {
        let lock = |n: usize, own: &dyn Fn(usize) -> Vec<usize>| {
            let mut dask = String::from("[package.dependencies]\n");
            let mut extras = String::from("[package.extras]\n");
            let mut all = String::new();
            for i in 0..n {
                dask += &format!("q{i} = {{version = \"*\", optional = true}}\n");
                let own: Vec<String> = own(i).iter().map(|o| format!("e{o}")).collect();
                extras += &match own.is_empty() {
                    true => format!("e{i} = [\"q{i}\"]\n"),
                    false => format!("e{i} = [\"dask[{}]\", \"q{i}\"]\n", own.join(",")),
                };
                all += &format!("[[package]]\nname = \"q{i}\"\nversion = \"1.0\"\n");
            }
            format!(
                "[[package]]\nname = \"dask\"\nversion = \"1.0\"\n{dask}{extras}{all}[metadata]\nlock-version = \"2.0\"\n"
            )
        };
        let py = "[tool.poetry.dependencies]\ndask = {version = \"*\", extras = [\"e0\"]}\n";
        let steps = |lock: String, n: usize| {
            let files = [file("pyproject.toml", py), file("poetry.lock", &lock)];
            crate::work::steps_of(|| {
                let out = run(&files);
                let rows = locked_rows(&out);
                let by = rows
                    .iter()
                    .filter(|r| r.ends_with("; Poetry version decides runtime"));
                assert_eq!(by.count(), n - 1);
                assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
            })
        };
        // In a row, and in a circle.
        for circle in [false, true] {
            let of = |n: usize| {
                let next = |i: usize| (i + 1 < n || circle).then_some((i + 1) % n);
                steps(lock(n, &|i| next(i).into_iter().collect()), n)
            };
            let (few, many) = (of(300), of(1200));
            assert!(many < few * 5, "{few} {many}");
        }
        // Each names all the others: the file has the square of their number.
        let of = |n: usize| steps(lock(n, &|i| (0..n).filter(|o| *o != i).collect()), n);
        let (few, many) = (of(20), of(80));
        assert!(many < few * 20, "{few} {many}");
    }

    const LEFT: &str = "https://h.invalid/left-2.0-py3-none-any.whl";

    /// The rows for `left`, which the lockfile has from an index as version `index`,
    /// `first` or last, and from [`LEFT`] as 2.0. What the project asks for is `py`,
    /// and what its dependency `a` needs `a`; `URL` stands for the place.
    fn left_of_two(index: &str, first: bool, py: &str, a: &str) -> Vec<String> {
        let url = format!("[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"");
        let a = format!("[package.dependencies]\n{a}").replace("URL", LEFT);
        let mut all = vec![
            ("a", "1.0", a.as_str()),
            ("left", index, ""),
            ("left", "2.0", &url),
        ];
        if !first {
            all.swap(1, 2);
        }
        let end = if py.contains("optional") {
            "[extras]\nx = [\"left\"]\n"
        } else {
            ""
        };
        let mut rows = rows_of_poetry(&py.replace("URL", LEFT), &all, end);
        rows.retain(|r| r.starts_with("left"));
        let rows = rows.iter();
        rows.map(|r| r["left ".len()..].replace(&format!("2.0 @ {LEFT}"), "URL"))
            .collect()
    }

    /// Which entry Poetry takes of a package that the lockfile has from an index and
    /// from a place, for a lockfile without groups. Each line was tried with 1.4.2,
    /// 1.8.5, 2.1.4 and 2.5.3, under Linux, Windows and macOS.
    ///
    /// | who names the place              | who names none | what is taken                |
    /// |----------------------------------|----------------|------------------------------|
    /// | nobody                           | anyone         | the highest version, of two that are equal the first one in the lockfile |
    /// | the project, a group or an extra | nobody, or a package | the place              |
    /// | a group                          | the project, without a marker | the place     |
    /// | the project, an extra or a group, under a marker | the project or a group, without a marker | the place |
    /// | the project, an extra or a group | a later group, or the project or a group under a marker | 1.8.5 to 2.5.3: the place; 1.4.2: also the highest version |
    /// | a package                        | nobody         | the place                    |
    /// | a package                        | anyone         | where the highest version is not the place, 1.4.2 and 1.8.5 take another one than 2.1.4 and 2.5.3, by the markers and the order of the packages |
    ///
    /// What Poetry does for a place that the lockfile does not have was not tried: it
    /// gets it from there. The entries are open then.
    #[test]
    fn a_version_from_two_places_is_taken_as_poetry_takes_it() {
        const ANY: &str = "left = \"*\"\n";
        const URL: &str = "left = {url = \"URL\"}\n";
        const DEV: &str = "[tool.poetry.group.dev.dependencies]\n";
        const EXTRA: &str = "[tool.poetry.extras]\nx = [\"left\"]\n";
        let a = "a = \"*\"\n";
        for (index, first, highest) in [
            ("1.0", true, "URL"),
            ("1.0", false, "URL"),
            ("2.0", true, "2.0"),
            ("2.0", false, "URL"),
            ("3.0", true, "3.0"),
            ("3.0", false, "3.0"),
        ] {
            let check = |py: &str, needs: &str, want: &[String]| {
                let mut want = want.to_vec();
                want.sort_unstable();
                let mut rows = left_of_two(index, first, py, needs);
                rows.sort_unstable();
                assert_eq!(rows, want, "{index} {first}\n{py}\n{needs}");
            };
            let other = if highest == "URL" { index } else { "URL" };
            let of_index = highest != "URL";
            let one = |of: &str, scope: &str| format!("{of} {scope}");
            let none = |of: &str| format!("{of}; not installed dev");
            let open = |of: &str, scope: &str| format!("{of}; or none {scope}");
            // Nothing names the place.
            let optional = "left = {version = \"*\", optional = true}\n";
            for (py, needs, scope) in [
                (ANY.to_string(), "", "compile"),
                (a.to_string(), ANY, "runtime"),
                (format!("{DEV}{ANY}"), "", "dev"),
                (format!("{optional}{EXTRA}"), "", "optional"),
            ] {
                check(&py, needs, &[one(highest, scope), none(other)]);
            }
            // The project, a group or an extra names it, and nothing or a package asks
            // without it.
            for needs in ["", ANY] {
                let py = format!("{a}{URL}");
                check(&py, needs, &[one("URL", "compile"), none(index)]);
                let py = format!("{DEV}{a}{URL}");
                check(&py, needs, &[one("URL", "dev"), none(index)]);
            }
            let py = format!("{}{EXTRA}", URL.replace('}', ", optional = true}"));
            check(&py, "", &[one("URL", "optional"), none(index)]);
            // A group names it, and the project asks without it: the project has the
            // place together with the group alone.
            let py = format!("{ANY}{DEV}{URL}");
            match of_index {
                true => check(
                    &py,
                    "",
                    &[
                        one(index, "compile"),
                        open("URL", "compile"),
                        one("URL", "dev"),
                    ],
                ),
                false => check(
                    &py,
                    "",
                    &[one("URL", "compile"), one("URL", "dev"), none(index)],
                ),
            }
            // The other way round versions differ in what both have together.
            let py = format!("{URL}{DEV}{ANY}");
            match of_index {
                true => check(
                    &py,
                    "",
                    &[
                        one("URL", "compile"),
                        open(index, "runtime"),
                        one(index, "dev"),
                        open("URL", "dev"),
                    ],
                ),
                false => check(
                    &py,
                    "",
                    &[one("URL", "compile"), one("URL", "dev"), none(index)],
                ),
            }
            // A package names it, alone or beside the project.
            check(a, URL, &[one("URL", "runtime"), none(index)]);
            let py = format!("{a}{ANY}");
            match of_index {
                true => check(&py, URL, &[open(index, "compile"), open("URL", "compile")]),
                false => check(&py, URL, &[one("URL", "compile"), none(index)]),
            }
        }
        // One package names it, and another one asks without it.
        let of = |index: &str, first: bool| {
            let url = format!("[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"");
            let a = format!("[package.dependencies]\nleft = {{url = \"{LEFT}\"}}");
            let mut left = [("left", index, ""), ("left", "2.0", url.as_str())];
            if !first {
                left.reverse();
            }
            let b = ("b", "1.0", "[package.dependencies]\nleft = \"*\"");
            let all = [("a", "1.0", a.as_str()), b, left[0], left[1]];
            let mut rows = rows_of_poetry("a = \"*\"\nb = \"*\"\n", &all, "");
            rows.retain(|r| r.starts_with("left") && !r.ends_with("not installed dev"));
            rows
        };
        let url = format!("left 2.0 @ {LEFT}");
        assert_eq!(of("1.0", true), [format!("{url} runtime")]);
        assert_eq!(of("2.0", false), [format!("{url} runtime")]);
        for index in ["2.0", "3.0"] {
            let want = [url.as_str(), &format!("left {index}")];
            let want = want.map(|v| format!("{v}; or none runtime"));
            assert_eq!(of(index, true), want);
        }
        // Where only the package asks, for the other platforms, the place is certain.
        let py = format!("{a}left = {{version = \"*\", markers = \"sys_platform == 'win32'\"}}\n");
        let rows = left_of_two("3.0", true, &py, URL);
        assert_eq!(sorted(rows), ["3.0; or none compile", "URL compile"]);
        // Two groups name it, each for a platform.
        let on =
            |p: &str| format!("left = {{url = \"URL\", markers = \"sys_platform == '{p}'\"}}\n");
        let test = "[tool.poetry.group.test.dependencies]\n";
        let py = format!("{ANY}{DEV}{}{test}{}", on("win32"), on("linux"));
        let rows = left_of_two("2.0", true, &py, "");
        let want = ["2.0 compile", "URL dev", "URL test", "URL; or none compile"];
        assert_eq!(sorted(rows), want);
        // The old table of the group is read after the others: for Poetry 1.4 it is
        // the last one that asks.
        let test = "[tool.poetry.group.test.dependencies]\n";
        let old = "[tool.poetry.dev-dependencies]\n";
        for py in [
            format!("{old}{ANY}{test}{URL}"),
            format!("{test}{URL}{old}{ANY}"),
        ] {
            let rows = left_of_two("3.0", true, &py, "");
            assert!(rows.contains(&"URL test".to_string()), "{rows:?}");
            assert!(rows.contains(&"3.0; or none test".to_string()), "{rows:?}");
        }
        let py = format!("{DEV}{ANY}{test}{URL}");
        let rows = left_of_two("3.0", true, &py, "");
        assert!(rows.contains(&"URL test".to_string()), "{rows:?}");
        assert!(!rows.iter().any(|r| r.starts_with("3.0;")), "{rows:?}");
        // So it is one with a marker, also when the group comes after it.
        let marked = "left = {version = \"*\", markers = \"sys_platform == 'win32'\"}\n";
        let rows = left_of_two("3.0", true, &format!("{marked}{DEV}{URL}"), "");
        let want = [
            "3.0 compile",
            "3.0; or none dev",
            "URL dev",
            "URL; or none compile",
        ];
        assert_eq!(sorted(rows), want);
        // Also where it does not admit the version from the place.
        let other = "left = {version = \"!=2.0\", markers = \"python_version >= '3.12'\"}\n";
        let rows = left_of_two("3.0", true, &format!("{other}{DEV}{URL}"), "");
        assert_eq!(sorted(rows), ["3.0 compile", "3.0; or none dev", "URL dev"]);
        // One without a marker does not count more than a place with one.
        let place = marked.replace("version = \"*\"", "url = \"URL\"");
        let rows = left_of_two("3.0", true, &format!("{place}{DEV}{ANY}"), "");
        let want = ["3.0 dev", "URL compile", "URL dev"];
        assert_eq!(sorted(rows), want);
        // Nor where both are of the project: only the place is there on Windows.
        let py = format!(
            "left = [{}, {{version = \"*\"}}]\n",
            &place.trim()["left = ".len()..]
        );
        let rows = left_of_two("3.0", true, &py, "");
        assert_eq!(sorted(rows), ["3.0 compile", "URL compile"]);
        // A bound counts beside what names a place in another group.
        let py = format!("left = \"<2\"\n{DEV}{URL}");
        let rows = left_of_two("1.0", true, &py, "");
        assert!(rows.contains(&"1.0 compile".to_string()), "{rows:?}");
        assert!(rows.contains(&"URL dev".to_string()), "{rows:?}");
    }

    /// A list names a place for some platforms and none for the others: each entry of
    /// it counts under its own marker. What 1.4.2, 1.8.5, 2.1.4 and 2.5.3 install.
    #[test]
    fn each_entry_of_a_list_with_a_place_counts_under_its_own_marker() {
        const WIN: &str = "sys_platform == 'win32'";
        const REST: &str = "sys_platform != 'win32'";
        let places = [
            (
                "type = \"url\"\nurl = \"https://h.invalid/l.whl\"",
                "url = \"https://h.invalid/l.whl\"",
                "https://h.invalid/l.whl",
            ),
            (
                "type = \"directory\"\nurl = \"libs/left\"",
                "path = \"./libs/left/\"",
                "libs/left",
            ),
            (
                "type = \"file\"\nurl = \"libs/l.whl\"",
                "file = \"libs/l.whl\"",
                "libs/l.whl",
            ),
            (
                "type = \"git\"\nurl = \"https://h.invalid/l.git\"\nreference = \"v2\"\nresolved_reference = \"abc\"",
                "git = \"https://h.invalid/l.git\", tag = \"v2\"",
                "git+https://h.invalid/l.git@abc",
            ),
        ];
        let of = |py: &str, index: &str, source: &str, end: &str| {
            let source = format!("[package.source]\n{source}");
            let all = [("left", index, ""), ("left", "2.0", source.as_str())];
            rows_of_poetry(py, &all, end)
        };
        for (source, named, at) in places {
            let place = format!("{{{named}, markers = \"{WIN}\"}}");
            let rest = format!("{{version = \"*\", markers = \"{REST}\"}}");
            let url = format!("left 2.0 @ {at}");
            for list in [[&place, &rest], [&rest, &place]] {
                let list = format!("left = [{}, {}]\n", list[0], list[1]);
                let rows = of(&list, "3.0", source, "");
                assert_eq!(rows, [format!("{url} compile"), "left 3.0 compile".into()]);
                // The older one of the index is taken nowhere.
                let rows = of(&list, "1.0", source, "");
                let want = [
                    format!("{url} compile"),
                    "left 1.0; not installed dev".into(),
                ];
                assert_eq!(sorted(rows), sorted(want.into()));
                // What a package needs.
                let from = format!("[package.source]\n{source}");
                let a = format!("[package.dependencies]\n{list}");
                let all = [
                    ("a", "1.0", a.as_str()),
                    ("left", "1.0", ""),
                    ("left", "2.0", from.as_str()),
                    ("left", "3.0", ""),
                ];
                let want = [
                    "a 1.0 compile".to_string(),
                    "left 1.0; not installed dev".into(),
                    format!("{url} runtime"),
                    "left 3.0 runtime".into(),
                ];
                assert_eq!(rows_of_poetry("a = \"*\"\n", &all, ""), sorted(want.into()));
                // In a group, and in an extra.
                let dev = format!("[tool.poetry.group.dev.dependencies]\n{list}");
                let rows = of(&dev, "3.0", source, "");
                assert_eq!(rows, [format!("{url} dev"), "left 3.0 dev".into()]);
                let extra = list.replace("markers", "optional = true, markers");
                let extra = format!("{extra}[tool.poetry.extras]\nx = [\"left\"]\n");
                let rows = of(&extra, "3.0", source, "[extras]\nx = [\"left\"]\n");
                assert_eq!(
                    rows,
                    [format!("{url} optional"), "left 3.0 optional".into()]
                );
                // Optional, and no extra has it.
                let lone = list.replace("markers", "optional = true, markers");
                let rows = of(&lone, "3.0", source, "");
                assert!(
                    rows.iter().all(|r| r.ends_with("; not installed optional")),
                    "{rows:?}"
                );
            }
        }
    }

    fn sorted(mut all: Vec<String>) -> Vec<String> {
        all.sort_unstable();
        all
    }

    /// The table of Poetry gives a requirement of `[project]` its places, each where
    /// the markers of both are met. What 2.1.4 and 2.5.3 install; older ones do not
    /// read `[project]`.
    #[test]
    fn places_for_a_requirement_of_the_project_count_under_both_markers() {
        const WIN: &str = "sys_platform == 'win32'";
        const REST: &str = "sys_platform != 'win32'";
        let with = |needs: &[&str], places: &str, more: &str| {
            let needs: Vec<String> = needs.iter().map(|n| format!("\"{n}\"")).collect();
            let py = format!(
                "[project]\nname = \"app\"\nversion = \"1.0\"\nrequires-python = \">=3.11\"\ndependencies = [{}]\n[tool.poetry.dependencies]\nleft = {}\n",
                needs.join(", "),
                places.replace("URL", LEFT)
            );
            let lock = format!(
                "{more}[[package]]\nname = \"left\"\nversion = \"3.0\"\n[[package]]\nname = \"left\"\nversion = \"2.0\"\n[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"\n[metadata]\nlock-version = \"2.0\"\npython-versions = \">=3.11\"\n"
            );
            let rows = locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]));
            let short = |r: &String| r.replace(&format!("left 2.0 @ {LEFT}"), "URL");
            sorted(rows.iter().map(short).collect())
        };
        let of = |needs: &[&str], places: &str| with(needs, places, "");
        let two = format!(
            "[{{url = \"URL\", markers = \"{WIN}\"}}, {{version = \"*\", markers = \"{REST}\"}}]"
        );
        let both = ["URL compile", "left 3.0 compile"];
        let url = ["URL compile", "left 3.0; not installed dev"];
        let index = ["URL; not installed dev", "left 3.0 compile"];
        let (win, rest) = (format!("left ; {WIN}"), format!("left ; {REST}"));
        assert_eq!(of(&["left"], "{url = \"URL\"}"), url);
        assert_eq!(of(&["left"], &two), both);
        assert_eq!(of(&[&win, &rest], &two), both);
        assert_eq!(of(&[&win], &two), url);
        assert_eq!(of(&["left ; sys_platform == 'linux'"], &two), index);
        let below = two.replace("\"*\"", "\"<3\"");
        assert_eq!(of(&["left<4"], &below), url);
        // Both bounds count.
        let one = "[[package]]\nname = \"left\"\nversion = \"1.0\"\n";
        let want = [
            "URL compile",
            "left 1.0 compile",
            "left 3.0; not installed dev",
        ];
        let below = two.replace("\"*\"", "\"<2\"");
        assert_eq!(with(&["left<4"], &below, one), want);
        let each = [WIN, REST].map(|on| format!("left<4 ; {on}"));
        assert_eq!(with(&[&each[0], &each[1]], &below, one), want);
        let other = two.replace("\"*\"", "\"!=2.0\"");
        assert_eq!(with(&["left<3"], &other, one), want);
        // A platform and a range of Python limit an entry too.
        let limits = [
            ["platform = \"win32\"", &format!("markers = \"{REST}\"")],
            ["python = \"<3.12\"", "python = \">=3.12\""],
        ];
        for [url_on, other_on] in limits {
            let two = format!("[{{url = \"URL\", {url_on}}}, {{version = \"*\", {other_on}}}]");
            assert_eq!(of(&["left"], &two), both, "{two}");
            let one = format!("{{url = \"URL\", {url_on}}}");
            assert_eq!(of(&["left"], &one), url, "{one}");
        }
        assert_eq!(
            of(
                &["left ; sys_platform == 'linux'"],
                "{version = \"*\", platform = \"win32\"}"
            ),
            index
        );
        // Where none of them has a marker in common with it, it stands as it is.
        let place = format!("{{url = \"URL\", markers = \"{WIN}\"}}");
        assert_eq!(of(&["left>=1"], &place), url);
        assert_eq!(of(&[&win, &rest], &place), both);
    }

    /// Of several places the one that is named is taken, whatever versions they have.
    /// What 1.4.2, 1.8.5, 2.1.4 and 2.5.3 install.
    #[test]
    fn of_several_places_the_one_that_is_named_is_taken() {
        let at = |of: &str| format!("https://h.invalid/{of}/left.whl");
        let of = |py: &str, versions: [&str; 2], index: &str| {
            let source = |o: &str| format!("[package.source]\ntype = \"url\"\nurl = \"{}\"", at(o));
            let (x, y) = (source("x"), source("y"));
            let all = [
                ("left", versions[0], x.as_str()),
                ("left", versions[1], y.as_str()),
                ("left", index, ""),
            ];
            let py = py.replace("X", &at("x")).replace("Y", &at("y"));
            let mut rows = rows_of_poetry(&py, &all, "");
            rows.retain(|r| !r.contains("not installed"));
            let short = |r: &String| r.replace("https://h.invalid/", "").replace("/left.whl", "");
            rows.iter().map(short).collect::<Vec<_>>()
        };
        for versions in [["1.0", "2.0"], ["2.0", "1.0"], ["1.0", "1.0"]] {
            let [x, y] = versions;
            for index in ["0.5", "3.0"] {
                let rows = of("left = {url = \"X\"}\n", versions, index);
                assert_eq!(rows, [format!("left {x} @ x compile")]);
                let rows = of("left = {url = \"Y\"}\n", versions, index);
                assert_eq!(rows, [format!("left {y} @ y compile")]);
                let two = "left = [{url = \"X\", markers = \"sys_platform == 'win32'\"}, {url = \"Y\", markers = \"sys_platform != 'win32'\"}]\n";
                let want = [
                    format!("left {x} @ x compile"),
                    format!("left {y} @ y compile"),
                ];
                assert_eq!(of(two, versions, index), sorted(want.into()));
            }
        }
        // A place that the lockfile has not in these words can be any of them.
        let rows = of(
            "left = {url = \"https://h.invalid/z\"}\n",
            ["1.0", "2.0"],
            "3.0",
        );
        assert_eq!(
            rows,
            [
                "left 1.0 @ x; or none compile",
                "left 2.0 @ y; or none compile"
            ]
        );
        // So it can where it has one, beside an index of whatever name.
        let url = format!("[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"");
        let named = "[package.source]\ntype = \"legacy\"\nurl = \"https://h.invalid/simple\"\nreference = \"h\"";
        let all = [("left", "3.0", named), ("left", "2.0", url.as_str())];
        let rows = rows_of_poetry("left = {url = \"https://h.invalid/z\"}\n", &all, "");
        let want = [
            format!("left 2.0 @ {LEFT}; or none compile"),
            "left 3.0; not installed dev".into(),
        ];
        assert_eq!(rows, want);
        // And beside entries that are all of an index: Poetry takes none of these.
        let all = [("left", "1.0", ""), ("left", "2.0", named)];
        let rows = rows_of_poetry("left = {url = \"https://h.invalid/z\"}\n", &all, "");
        assert_eq!(rows, ["left 1.0 || 2.0 compile"; 2]);
        // A repository is known without its revision, also where its URL has a user.
        for repo in ["https://h.invalid/l", "ssh://git@h.invalid/l"] {
            let git = |n: &str| {
                format!(
                    "[package.source]\ntype = \"git\"\nurl = \"{repo}/{n}.git\"\nreference = \"v1\"\nresolved_reference = \"{n}\""
                )
            };
            let (one, two) = (git("one"), git("two"));
            let all = [("left", "1.0", one.as_str()), ("left", "2.0", two.as_str())];
            for rev in ["", ", tag = \"v1\""] {
                let py = format!("left = {{git = \"{repo}/one.git\"{rev}}}\n");
                let rows = rows_of_poetry(&py, &all, "");
                let want = [
                    format!("left 1.0 @ git+{repo}/one.git@one compile"),
                    format!("left 2.0 @ git+{repo}/two.git@two; not installed dev"),
                ];
                assert_eq!(rows, want);
            }
        }
        // Of one repository the revision is not compared.
        let git = |rev: &str| {
            format!(
                "[package.source]\ntype = \"git\"\nurl = \"https://h.invalid/l.git\"\nreference = \"{rev}\"\nresolved_reference = \"{rev}\""
            )
        };
        let (one, two) = (git("one"), git("two"));
        let all = [("left", "1.0", one.as_str()), ("left", "2.0", two.as_str())];
        let py = "left = {git = \"https://h.invalid/l.git\", rev = \"one\"}\n";
        let rows = rows_of_poetry(py, &all, "");
        assert!(
            rows.iter().all(|r| r.ends_with("; or none compile")),
            "{rows:?}"
        );
    }

    /// The project of [`the_place_of_one_package_leaves_the_version_of_another_open`]
    /// with its lockfile: `ant` is from `place` for Windows, and the lockfile has it
    /// from `source`. A group takes `bee` below 2 from Python 3.11 on.
    fn bee_beside_ant(place: &str, source: &str) -> Vec<String> {
        let py = format!(
            "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.10\"\nbee = \"*\"\nant = [{{{place}, markers = \"sys_platform == 'win32'\"}}, {{version = \">=3\", markers = \"sys_platform != 'win32'\"}}]\n[tool.poetry.group.test.dependencies]\nbee = [{{version = \"<2\", python = \">=3.11\"}}, {{version = \">=2\", python = \"<3.11\"}}]\n"
        );
        let lock = format!(
            r#"[[package]]
name = "ant"
version = "2.0"
groups = ["main"]
markers = "sys_platform == \"win32\""
[package.source]
{source}
[[package]]
name = "ant"
version = "3.0"
groups = ["main"]
markers = "sys_platform != \"win32\""
[[package]]
name = "bee"
version = "1.0"
groups = ["main", "test"]
markers = "python_version >= \"3.11\""
[[package]]
name = "bee"
version = "3.0"
groups = ["main", "test"]
markers = "python_version == \"3.10\""
[metadata]
lock-version = "2.1"
python-versions = "^3.10"
"#
        );
        locked_rows(&run(&[
            file("app/pyproject.toml", &py),
            file("app/poetry.lock", &lock),
        ]))
    }

    /// Where it is not known which entry of a package is there, that makes no other
    /// package certain. For the project alone 1.4.2, 1.8.5, 2.1.4 and 2.2.1 install
    /// `bee` 3.0 with each Python, and 2.5.3 goes by the lockfile.
    #[test]
    fn the_place_of_one_package_leaves_the_version_of_another_open() {
        let git = "type = \"git\"\nurl = \"https://h.invalid/ant.git\"\nreference = \"HEAD\"\nresolved_reference = \"abc\"";
        let folder = "type = \"directory\"\nurl = \"../ant\"";
        // A place that the lockfile does not have: an older Poetry goes there.
        let by = "; Poetry version decides";
        for (place, source, at, by) in [
            ("path = \"../ant/\"", folder, "../ant", ""),
            ("path = \"../other\"", folder, "../ant", by),
            (
                "path = \"../ant/\"",
                git,
                "git+https://h.invalid/ant.git@abc",
                by,
            ),
        ] {
            let want = [
                format!("ant 2.0 @ {at}{by} compile"),
                "ant 3.0 compile".into(),
                "bee 1.0 test".into(),
                "bee 1.0; Poetry version decides compile".into(),
                "bee 3.0 compile".into(),
                "bee 3.0 test".into(),
            ];
            assert_eq!(bee_beside_ant(place, source), want, "{place}");
        }
    }

    /// Places are compared as Poetry does it: a path from the folder that has it, as
    /// short as it can be, and a URL by its text. What 1.4.2, 1.8.5, 2.1.4, 2.2.1 and
    /// 2.5.3 take. A URL in other words is another place for them, and they go there.
    #[test]
    fn a_place_is_compared_as_poetry_does_it() {
        let of = |named: &str, kind: &str, at: &str| {
            let py = format!(
                "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = {{{named}}}\n"
            );
            let lock = format!(
                "[[package]]\nname = \"left\"\nversion = \"3.0\"\n[[package]]\nname = \"left\"\nversion = \"2.0\"\n[package.source]\ntype = \"{kind}\"\nurl = \"{at}\"\n[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n"
            );
            let rows = locked_rows(&run(&[
                file("svc/app/pyproject.toml", &py),
                file("svc/app/poetry.lock", &lock),
            ]));
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert!(
                rows.contains(&"left 3.0; not installed dev".into()),
                "{rows:?}"
            );
            let other = rows.iter().find(|r| r.starts_with("left 2.0")).unwrap();
            other.ends_with(&format!("{at} compile"))
        };
        for (path, at, same) in [
            ("../left", "../left", true),
            ("../left/", "../left", true),
            ("./../left", "../left", true),
            ("../left/.", "../left", true),
            ("../x/../left", "../left", true),
            ("libs//left", "libs/left", true),
            // The folder of the project itself.
            ("../app/libs/left", "libs/left", true),
            ("../../svc/left", "../left", true),
            ("../../../left", "../../../left/", true),
            ("/opt/left/", "/opt/left", true),
            ("opt/left", "/opt/left", false),
            ("../../opt/left", "/opt/left", false),
            ("../left2", "../left", false),
            ("../Left", "../left", false),
            ("left", "../left", false),
            ("../../../left", "../../left", false),
        ] {
            let named = format!("path = \"{path}\"");
            assert_eq!(of(&named, "directory", at), same, "{path} {at}");
        }
        // A folder of an archive.
        let named = "path = \"../left.zip\", subdirectory = \"py\"";
        assert!(!of(named, "file", "../left.zip"));
        let all = [
            ("left", "3.0", ""),
            (
                "left",
                "2.0",
                "[package.source]\ntype = \"file\"\nurl = \"left.zip\"\nsubdirectory = \"py\"",
            ),
        ];
        for (sub, how) in [(", subdirectory = \"py\"", ""), ("", "; or none")] {
            let py = format!("left = {{path = \"left.zip\"{sub}}}\n");
            let rows = rows_of_poetry(&py, &all, "");
            assert!(
                rows.contains(&format!("left 2.0 @ left.zip{how} compile")),
                "{rows:?}"
            );
        }
        const GIT: &str = "https://h.invalid/x/left.git";
        for (git, at, same) in [
            (GIT, GIT, true),
            ("https://H.invalid/x/left.git", GIT, false),
            ("https://h.invalid/x/left", GIT, false),
            ("https://h.invalid/x/left.git/", GIT, false),
            ("http://h.invalid/x/left.git", GIT, false),
            ("https://h.invalid/X/left.git", GIT, false),
            // Poetry 2 writes the short form of SSH as a URL.
            ("git@h.invalid:x/left.git", "git@h.invalid:x/left.git", true),
            (
                "git@h.invalid:x/left.git",
                "ssh://git@h.invalid/x/left.git",
                true,
            ),
            (
                "ssh://git@h.invalid:22/x/left.git",
                "ssh://git@h.invalid/x/left.git",
                false,
            ),
            (
                "ssh://git@h.invalid:22/x/left.git",
                "ssh://git@h.invalid:22/x/left.git",
                true,
            ),
            (
                "ssh://git@h.invalid:22/x/left.git",
                "ssh://git@h.invalid/22/x/left.git",
                false,
            ),
            (
                "ssh://git@h.invalid:x/left.git",
                "git@h.invalid:x/left.git",
                true,
            ),
        ] {
            let found = |rev: &str| {
                let named = format!("git = \"{git}\"{rev}");
                of(&named, "git", at)
            };
            assert_eq!(found(""), same, "{git} {at}");
            assert_eq!(found(", tag = \"left@1\""), same, "{git} {at}");
        }
        const URL: &str = "https://h.invalid/left-2.0.zip";
        for (url, same) in [
            (URL, true),
            ("https://h.invalid/left-2.0.zip#sha256=0", true),
            ("https://H.invalid/left-2.0.zip", false),
            ("https://h.invalid/left-2.0.zip?a=1", false),
        ] {
            assert_eq!(of(&format!("url = \"{url}\""), "url", URL), same, "{url}");
        }
    }

    /// A project that the lockfile has from a folder writes its paths from there.
    #[test]
    fn a_path_of_a_package_starts_from_its_folder() {
        let folder =
            |of: &str| format!("[package.source]\ntype = \"directory\"\nurl = \"../{of}\"");
        let one = format!(
            "[package.dependencies]\nleft = {{path = \"../left\", develop = true}}\n{}",
            folder("libs/one")
        );
        let left = folder("libs/left");
        let all = [
            ("left", "1.0", ""),
            ("left", "2.0", left.as_str()),
            ("one", "1.0", one.as_str()),
        ];
        // The project asks for it for Windows alone, without the place.
        let py = "one = {path = \"../libs/one\"}\nleft = {version = \"*\", markers = \"sys_platform == 'win32'\"}\n";
        let rows = rows_of_poetry(py, &all, "");
        let want = [
            "left 1.0; not installed dev",
            "left 2.0 @ ../libs/left compile",
            "one 1.0 @ ../libs/one compile",
        ];
        assert_eq!(rows, want);
    }

    /// A table of Poetry says more of a package that the same list of the project
    /// names, and asks for none itself. What 2.1.4, 2.2.1 and 2.5.3 install for a
    /// project where no older version reads the table.
    #[test]
    fn a_table_that_says_more_of_a_requirement_asks_for_nothing() {
        let of = |top: &str, named: &str, groups: &str, source: &str| {
            let py = format!(
                "[project]\nname = \"app\"\nrequires-python = \">=3.11,<4.0\"\n[project.optional-dependencies]\nx = [\"elk\"]\n{top}[tool.poetry.dependencies]\nelk = {named}\n[tool.poetry.group.dev.dependencies]\nelk = \"*\"\n"
            );
            let lock = format!(
                "[[package]]\nname = \"elk\"\nversion = \"4.0\"\n{groups}\n{source}[extras]\nx = [\"elk\"]\n[metadata]\nlock-version = \"2.1\"\npython-versions = \">=3.11,<4.0\"\n"
            );
            locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]))
        };
        let apart = "groups = [\"main\", \"dev\"]\nmarkers = {main = \"extra == \\\"x\\\"\"}\n";
        let folder = "[package.source]\ntype = \"directory\"\nurl = \"../elk\"\n";
        let index = "[package.source]\ntype = \"legacy\"\nurl = \"https://h.invalid/simple\"\nreference = \"own\"\n";
        for (named, source, version) in [
            ("{path = \"../elk\"}", folder, "4.0 @ ../elk"),
            ("{source = \"own\"}", index, "4.0"),
            ("{version = \"*\", source = \"own\"}", index, "4.0"),
        ] {
            let both = [
                format!("elk {version} dev"),
                format!("elk {version} optional"),
            ];
            assert_eq!(of("", named, apart, source), both, "{named}");
            // What Poetry 2.1 writes for an entry of a group and an extra: from 2.3 on
            // that is installed, and 2.1.4 and 2.2.1 do not go by it.
            let joined = "groups = [\"main\", \"dev\"]\n";
            let by = format!("elk {version}; Poetry version decides runtime");
            let want = [both[0].clone(), both[1].clone(), by];
            assert_eq!(of("", named, joined, source), want, "{named}");
            // An older one reads the table when that has a name, and nothing else.
            let by = format!("elk {version}; Poetry version decides compile");
            let named_too = "[tool.poetry]\nname = \"app\"\n";
            let rows = of(named_too, named, apart, source);
            assert!(rows.contains(&by), "{rows:?}");
            assert!(
                !rows.contains(&format!("elk {version} compile")),
                "{rows:?}"
            );
        }
    }

    /// What the table of Poetry says of a requirement of `[project]` narrows it also
    /// where it names no place. What 2.1.4, 2.2.1 and 2.5.3 install.
    #[test]
    fn a_table_narrows_a_requirement_of_the_project() {
        let of = |needs: &str, table: &str| {
            let py = format!(
                "[project]\nname = \"app\"\nrequires-python = \">=3.11,<4.0\"\n{needs}\n[tool.poetry.dependencies]\n{table}\n"
            );
            let elk = "[package.dependencies]\ngnu = {version = \"*\", markers = \"sys_platform == 'linux'\"}\n";
            let lock = format!(
                "[[package]]\nname = \"elk\"\nversion = \"1.0\"\n{elk}[[package]]\nname = \"elk\"\nversion = \"2.0\"\n{elk}[[package]]\nname = \"gnu\"\nversion = \"1.0\"\n[extras]\nx = [\"elk\"]\n[metadata]\nlock-version = \"2.0\"\npython-versions = \">=3.11,<4.0\"\n"
            );
            locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]))
        };
        let all = "dependencies = [\"elk\"]";
        let gone = "elk 1.0; not installed dev";
        let want = [gone, "elk 2.0 compile", "gnu 1.0 runtime"];
        assert_eq!(of(all, "other = \"*\""), want);
        assert_eq!(of(all, "elk = {version = \"*\"}"), want);
        let none = "gnu 1.0; not installed dev";
        let want = ["elk 1.0 compile", "elk 2.0; not installed dev", none];
        assert_eq!(
            of(all, "elk = {version = \"<2\", platform = \"win32\"}"),
            want
        );
        // For a Python that the project is not for: it is asked for nowhere.
        let nowhere = [gone, "elk 2.0; not installed dev", none];
        let table = "elk = {version = \"*\", markers = \"python_version < '3.10'\"}";
        assert_eq!(of(all, table), nowhere);
        // One of an extra has a say in the versions with that extra alone then.
        let both = "dependencies = [\"elk\"]\n[project.optional-dependencies]\nx = [\"elk<3\"]";
        let table = "elk = [{version = \"*\", python = \"<3.12\"}, {version = \"<3\", python = \">=3.12\"}]";
        let rows = of(both, table);
        assert!(rows.contains(&"elk 2.0 compile".into()), "{rows:?}");
        assert!(rows.contains(&"elk 2.0 optional".into()), "{rows:?}");
    }

    /// A `[project]` can leave its requirements to the table of Poetry and list the
    /// extras itself, and a URL in it stands beside what the table says. What 2.1.4,
    /// 2.2.1 and 2.5.3 install. Before 2.2 Poetry does not read
    /// `[dependency-groups]`, and takes the group from the table.
    #[test]
    fn the_list_of_the_project_and_the_table_go_together() {
        let of = |project: &str, lock: &str| {
            let py =
                format!("[project]\nname = \"app\"\nrequires-python = \">=3.11,<4.0\"\n{project}");
            let lock = format!(
                "{lock}[metadata]\nlock-version = \"2.1\"\npython-versions = \">=3.11,<4.0\"\n"
            );
            locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]))
        };
        let entry = |name: &str, more: &str| {
            format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n{more}\n")
        };
        let main = "groups = [\"main\"]";
        let x = "optional = true\ngroups = [\"main\"]\nmarkers = \"extra == \\\"x\\\"\"";
        let rows = of(
            "dynamic = [\"dependencies\"]\n[project.optional-dependencies]\nx = [\"b\"]\n[tool.poetry.dependencies]\na = \"*\"\nb = {version = \"<2\", optional = true}\n",
            &(entry("a", main) + &entry("b", x) + "[extras]\nx = [\"b\"]\n"),
        );
        assert_eq!(rows, ["a 1.0 compile", "b 1.0 optional"]);
        // Only an older one takes `b` for the group.
        let needs_b = format!("{main}\n[package.dependencies]\nb = \"*\"");
        let rows = of(
            "dependencies = [\"a\"]\n[dependency-groups]\ndev = [\"c\"]\n[tool.poetry.group.dev.dependencies]\nb = \"*\"\n",
            &(entry("a", &needs_b) + &entry("b", main) + &entry("c", "groups = [\"dev\"]")),
        );
        let by = "b 1.0; Poetry version decides dev";
        assert_eq!(rows, ["a 1.0 compile", "b 1.0 runtime", by, "c 1.0 dev"]);
        // The URL stays where the table names no place.
        let url = format!(
            "[[package]]\nname = \"left\"\nversion = \"3.0\"\n[[package]]\nname = \"left\"\nversion = \"2.0\"\n[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"\n"
        );
        let rows = of(
            &format!(
                "dependencies = [\"left @ {LEFT}\"]\n[tool.poetry.dependencies]\nleft = {{version = \"*\", markers = \"sys_platform == 'win32'\"}}\n"
            ),
            &url,
        );
        let want = [
            format!("left 2.0 @ {LEFT} compile"),
            "left 3.0; not installed dev".into(),
        ];
        assert_eq!(rows, want);
    }

    /// The marker of an extra leaves a need to it, also where the lockfile does not
    /// say that the need is optional. What 1.4.2, 1.8.5, 2.1.4, 2.2.1 and 2.5.3 do.
    #[test]
    fn a_need_with_the_marker_of_an_extra_is_left_to_it() {
        let a = "[package.dependencies]\nleft = {version = \"*\", markers = \"extra == 'fast'\"}\n[package.extras]\nfast = [\"left\"]";
        let all = [("a", "1.0", a), ("left", "1.0", "")];
        let rows = rows_of_poetry("a = \"*\"\n", &all, "");
        assert_eq!(rows, ["a 1.0 compile", "left 1.0; not installed dev"]);
        let rows = rows_of_poetry("a = {version = \"*\", extras = [\"fast\"]}\n", &all, "");
        assert_eq!(rows, ["a 1.0 compile", "left 1.0 runtime"]);
    }

    /// A list of the project and a list in the table of Poetry, both for one package:
    /// the work grows with the file. Past a limit it is not said which entry counts.
    #[test]
    fn many_requirements_with_many_entries_take_few_steps() {
        let of = |n: usize, entry: &dyn Fn(usize) -> String| {
            let needs: Vec<String> = (0..n).map(|i| format!("\"left<{}\"", i + 2)).collect();
            let list: Vec<String> = (0..n).map(entry).collect();
            let py = format!(
                "[project]\nname = \"app\"\ndependencies = [{}]\n[tool.poetry.dependencies]\nleft = [{}]\n",
                needs.join(", "),
                list.join(", ")
            );
            let lock = "[[package]]\nname = \"left\"\nversion = \"1.0\"\ngroups = [\"main\"]\n[metadata]\nlock-version = \"2.1\"\n";
            let files = [file("pyproject.toml", &py), file("poetry.lock", lock)];
            let mut rows = Vec::new();
            let steps = crate::work::steps_of(|| rows = locked_rows(&run(&files)));
            (steps, rows)
        };
        let bound = |i: usize| format!("{{version = \"*\", python = \">=3.{i}\"}}");
        let place = |i: usize| format!("{{path = \"l{}\", python = \">=3.{i}\"}}", i % 4);
        for entry in [&bound as &dyn Fn(usize) -> String, &place] {
            assert_eq!(of(20, entry).1, ["left 1.0 compile"]);
            let (few, many) = (of(500, entry), of(2000, entry));
            assert!(many.0 < few.0 * 6, "{} {}", few.0, many.0);
            assert!(
                !many.1.contains(&"left 1.0 compile".to_string()),
                "{:?}",
                many.1
            );
        }
    }

    /// Poetry 1 counts an optional package with the marker of an extra for the
    /// versions of the project itself, and Poetry 2 does not: a version that one of
    /// them takes is not certain, though a lockfile with groups has it.
    #[test]
    fn a_version_has_to_be_that_of_each_poetry() {
        let main = "groups = [\"main\"]\nmarkers = \"extra";
        let a =
            format!("optional = true\n{main} == \\\"x\\\"\"\n[package.dependencies]\nhen = \"<2\"");
        let all = [
            ("a", "1.0", a.as_str()),
            ("hen", "1.0", &format!("{main} == \\\"x\\\"\"")),
            ("hen", "2.0", &format!("{main} != \\\"x\\\"\"")),
        ];
        let py = "hen = \"*\"\na = {version = \"*\", optional = true, markers = \"extra == 'x'\"}\n[tool.poetry.extras]\nx = [\"a\"]\n";
        let rows = rows_of_poetry(py, &all, "[extras]\nx = [\"a\"]\n");
        let want = [
            "a 1.0 optional",
            "hen 1.0 optional",
            "hen 1.0; Poetry version decides compile",
            "hen 2.0; Poetry version decides compile",
        ];
        assert_eq!(rows, want);
    }

    /// Every entry of a package is looked at for the extras that an extra names, and
    /// every entry of a need that is a list. What 1.4.2, 1.8.5, 2.1.4 and 2.5.3
    /// install.
    #[test]
    fn all_entries_of_a_package_and_of_a_need_count() {
        let own = "[package.dependencies]\nleft = {version = \"*\", optional = true, markers = \"extra == 'array'\"}\n[package.extras]\narray = [\"left\"]\ncomplete = [\"dask[array]\"]";
        let none = "[package.extras]\narray = []\ncomplete = []";
        let py = "dask = {version = \"*\", extras = [\"complete\"]}\n";
        for (first, last, left) in [
            (none, own, "left 1.0; Poetry version decides runtime"),
            (own, none, "left 1.0; not installed dev"),
        ] {
            let all = [
                ("dask", "1.0", first),
                ("dask", "2.0", last),
                ("left", "1.0", "optional = true"),
            ];
            let rows = rows_of_poetry(py, &all, "");
            assert_eq!(
                rows,
                ["dask 1.0; not installed dev", "dask 2.0 compile", left]
            );
        }
        let need = |bound: &str, python: &str| {
            format!(
                "{{version = \"{bound}\", optional = true, markers = \"python_version {python} '3.12' and extra == 's'\"}}"
            )
        };
        let a = format!(
            "[package.dependencies]\nleft = [{}, {}]\n[package.extras]\ns = [\"left (<2)\", \"left (>=2)\"]",
            need("<2", "<"),
            need(">=2", ">=")
        );
        let all = [
            ("a", "1.0", a.as_str()),
            ("left", "1.0", ""),
            ("left", "2.0", ""),
        ];
        let rows = rows_of_poetry("a = {version = \"*\", extras = [\"s\"]}\n", &all, "");
        assert_eq!(
            rows,
            ["a 1.0 compile", "left 1.0 runtime", "left 2.0 runtime"]
        );
    }

    /// What names a place may get another entry, for all that this one needs, and
    /// also where it was given up to choose the versions.
    #[test]
    fn what_another_entry_than_the_named_one_needs_may_be_there() {
        let url = format!("[package.source]\ntype = \"url\"\nurl = \"{LEFT}\"");
        let on = |p: &str| {
            format!(
                "[package.dependencies]\nleft = {{url = \"{LEFT}\", markers = \"sys_platform == '{p}'\"}}"
            )
        };
        let (a, b) = (on("win32"), on("linux"));
        let left = "[package.dependencies]\nsub = {version = \"*\", markers = \"sys_platform == 'win32'\"}";
        let all = [
            ("a", "1.0", a.as_str()),
            ("b", "1.0", b.as_str()),
            ("left", "3.0", left),
            ("left", "2.0", url.as_str()),
            ("sub", "1.0", ""),
        ];
        let py = "a = \"*\"\nb = \"*\"\n[tool.poetry.group.dev.dependencies]\nleft = \"*\"\n";
        let rows = rows_of_poetry(py, &all, "");
        assert!(
            rows.contains(&"sub 1.0; or none runtime".to_string()),
            "{rows:?}"
        );
        assert!(
            rows.contains(&format!("left 2.0 @ {LEFT} runtime")),
            "{rows:?}"
        );
        // One package after the other leaves out a version of the next one.
        let names: Vec<String> = (0..40).map(|i| format!("c{i}")).collect();
        let needs: Vec<String> = (1..41)
            .map(|i| format!("[package.dependencies]\nc{i} = \"<2\""))
            .collect();
        let mut all = vec![("left", "3.0", ""), ("left", "2.0", url.as_str())];
        for (name, needs) in names.iter().zip(&needs) {
            all.extend([(name.as_str(), "1.0", needs.as_str()), (name, "2.0", "")]);
        }
        all.push(("c40", "1.0", ""));
        let py = format!(
            "c0 = \"<2\"\nleft = {{url = \"{LEFT}\"}}\n[tool.poetry.group.dev.dependencies]\nleft = \"*\"\n"
        );
        let rows = rows_of_poetry(&py, &all, "");
        assert!(
            rows.contains(&"c30 1.0; or none runtime".to_string()),
            "{rows:?}"
        );
        let other = |r: &String| r.starts_with("left 3.0; or none") && !r.ends_with("dev");
        assert!(rows.iter().any(other), "{rows:?}");
    }

    /// uv does not read the tables of Poetry: beside its lockfile the entries of a
    /// list have the marker of the first one, as before.
    #[test]
    fn a_list_with_a_place_changes_nothing_for_uv() {
        let py = "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\nleft = [{url = \"https://h.invalid/l\", markers = \"sys_platform == 'win32'\"}, {version = \"*\", markers = \"sys_platform == 'linux'\"}]\n";
        let lock = "version = 1\nrequires-python = \">=3.11\"\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\ndependencies = [{ name = \"sub\", marker = \"sys_platform == 'linux'\" }]\n[[package]]\nname = \"sub\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
        let rows = locked_rows(&run(&[file("pyproject.toml", py), file("uv.lock", lock)]));
        assert_eq!(rows, ["left 1.0 compile", "sub 1.0; not installed dev"]);
    }

    /// Many requirements for one package, with a place and without, and many entries
    /// of one version: the limit of steps holds, so that the work does not grow with the
    /// square of the files.
    #[test]
    fn many_places_of_one_package_take_few_steps() {
        let steps = |n: usize| {
            let mut py = String::from("[tool.poetry]\nname = \"app\"\n");
            for i in 0..n {
                let at = match i % 2 {
                    0 => format!("{{url = \"https://h.invalid/{i}\"}}"),
                    _ => "\"*\"".to_string(),
                };
                py += &format!("[tool.poetry.group.g{i}.dependencies]\nleft = {at}\n");
            }
            let entry = |i: usize| {
                format!(
                    "[[package]]\nname = \"left\"\nversion = \"1.0\"\n[package.source]\ntype = \"url\"\nurl = \"https://h.invalid/{i}\"\n"
                )
            };
            let lock: String = (0..n).map(entry).collect();
            let lock = lock + "[metadata]\nlock-version = \"2.0\"\n";
            let files = [file("pyproject.toml", &py), file("poetry.lock", &lock)];
            crate::work::steps_of(|| assert!(!locked_rows(&run(&files)).is_empty()))
        };
        let (few, many) = (steps(1500), steps(6000));
        assert!(many < few * 6, "{few} {many}");
    }

    /// What is certain for one scope of a lockfile with groups is asked for that
    /// scope alone. What 1.4.2, 1.8.5, 2.1.4 and 2.5.3 install.
    #[test]
    fn a_version_that_only_the_groups_have_is_told_for_its_scope_alone() {
        let (old, new) = ("python_version < '3.12'", "python_version >= '3.12'");
        // With the extra alone a Poetry that chooses again takes 3.0 everywhere, and
        // that it takes 1.0 together with the group says nothing of the extra.
        let py = format!(
            "e = {{version = \">=1\", optional = true}}\n[tool.poetry.extras]\nx = [\"e\"]\n[tool.poetry.group.docs.dependencies]\ne = {{version = \"<2\", markers = \"{new}\"}}\n"
        );
        let one = format!(
            "groups = [\"main\", \"docs\"]\nmarkers = {{main = \"extra == 'x' and {new}\", docs = \"{new}\"}}"
        );
        let three = format!("groups = [\"main\"]\nmarkers = \"extra == 'x' and {old}\"");
        let all = [("e", "1.0", one.as_str()), ("e", "3.0", &three)];
        let rows = rows_of_poetry(&py, &all, "[extras]\nx = [\"e\"]\n");
        let want = [
            "e 1.0 dev",
            "e 1.0; Poetry version decides optional",
            "e 3.0 optional",
        ];
        assert_eq!(rows, want);
        // What a group gets from such a Poetry says nothing of the project.
        let py = format!(
            "e = {{version = \"<2\", markers = \"{old}\"}}\n[tool.poetry.group.test.dependencies]\ne = {{version = \">=2\", markers = \"{new}\"}}\n"
        );
        let test = format!("groups = [\"test\"]\nmarkers = \"{new}\"");
        let all = [
            ("e", "1.0", "groups = [\"main\", \"test\"]"),
            ("e", "3.0", test.as_str()),
        ];
        let want = [
            "e 1.0 compile",
            "e 1.0; Poetry version decides test",
            "e 3.0 test",
        ];
        assert_eq!(rows_of_poetry(&py, &all, ""), want);
    }

    /// In a lockfile with groups Poetry 2.3 takes each version that the groups and
    /// markers have, and 1.8 to 2.2 the highest one that all needs admit. What only
    /// the first installs is not certain.
    #[test]
    fn a_version_that_only_the_groups_have_is_told() {
        let entry = |version: &'static str, groups: &str, marker: &str, more: &str| {
            let text = format!("groups = [{groups}]\nmarkers = \"{marker}\"\n{more}");
            ("e", version, text)
        };
        let of = |py: &str, all: &[(&str, &str, String)]| {
            let all: Vec<_> = all.iter().map(|(n, v, t)| (*n, *v, t.as_str())).collect();
            rows_of_poetry(py, &all, "")
        };
        let (old, new) = ("python_version == '3.11'", "python_version >= '3.12'");
        let docs = format!(
            "e = \">=1\"\n[tool.poetry.group.docs.dependencies]\ne = {{version = \"<2\", markers = \"{new}\"}}\n"
        );
        // The group holds the version down in the lockfile for the project too.
        let both = "\"main\", \"docs\"";
        let sub = "[package.dependencies]\nsub = \"*\"";
        let all = [
            entry("1.0", both, new, sub),
            entry("3.0", "\"main\"", old, ""),
            (
                "sub",
                "1.0",
                format!("groups = [{both}]\nmarkers = \"{new}\""),
            ),
        ];
        let want = [
            "e 1.0 dev",
            "e 1.0; Poetry version decides compile",
            "e 3.0 compile",
            "sub 1.0 dev",
            "sub 1.0; Poetry version decides runtime",
        ];
        assert_eq!(of(&docs, &all), want);
        // Where the project itself asks for two versions each Poetry has both.
        let two = format!(
            "e = [{{version = \"<2\", markers = \"{new}\"}}, {{version = \">=2\", markers = \"{old}\"}}]\n"
        );
        let all = [
            entry("1.0", "\"main\"", new, ""),
            entry("3.0", "\"main\"", old, ""),
        ];
        assert_eq!(of(&two, &all), ["e 1.0 compile", "e 3.0 compile"]);
        // Nothing that is known leads to it: that the lockfile has it stands.
        assert_eq!(of("", &all), ["e 1.0 runtime", "e 3.0 runtime"]);
    }

    /// To choose the versions of a lockfile with groups again takes a limited number
    /// of steps. Past these it is not said which Poetry installs a version, and the
    /// row says why.
    #[test]
    fn choosing_the_versions_of_a_large_lockfile_again_is_limited() {
        let of = |n: usize| {
            let groups: Vec<String> = (0..15).map(|g| format!("g{g}")).collect();
            let mut py = String::from("[tool.poetry.dependencies]\nz = \"<2\"\np0 = \"*\"\n");
            for (i, g) in groups.iter().enumerate() {
                let first = i * n / 15;
                py += &format!(
                    "[tool.poetry.group.{g}.dependencies]\nz = \"<2\"\np{first} = \"*\"\n"
                );
            }
            // One long circle, and one of its packages needs `z`.
            let word = format!("groups = [\"main\", \"{}\"]", groups.join("\", \""));
            let entry = |name: &str, version: &str, needs: &str| {
                format!(
                    "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{word}\n[package.dependencies]\n{needs}\n"
                )
            };
            let mut lock = entry("z", "1.0", "") + &entry("z", "2.0", "");
            for i in 0..n {
                let z = if i == n / 2 { "z = \"*\"" } else { "" };
                lock += &entry(
                    &format!("p{i}"),
                    "1.0",
                    &format!("p{} = \"*\"\n{z}", (i + 1) % n),
                );
            }
            lock += "[metadata]\nlock-version = \"2.1\"\n";
            let mut rows = locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]));
            rows.retain(|r| !r.starts_with('p') || r.contains(';'));
            rows
        };
        let by = "z 2.0; Poetry version decides";
        let both = ["z 1.0 compile", "z 1.0 dev"].map(str::to_string);
        let want = |dev: &str| {
            let two = [format!("{by} runtime"), format!("{dev} dev")];
            let mut all = [both.clone(), two].concat();
            all.sort_unstable();
            all
        };
        assert_eq!(of(30), want(by));
        let limit = "z 2.0; or none, limit of steps reached";
        assert_eq!(of(4000), want(limit));
        assert_eq!(locked_reason(limit), Some(NOT_SAID));
        assert_eq!(bare_version(limit), "z 2.0");
    }

    /// Of several entries of a package Poetry 1.8 goes from an extra by the names
    /// that the last one lists, and Poetry 2 by those of the one that is there.
    #[test]
    fn the_last_entry_says_which_names_an_extra_leads_to() {
        let (old, new) = ("python_version < '3.12'", "python_version >= '3.12'");
        let mid = |bound: &str, on: &str| format!("{{version = \"{bound}\", markers = \"{on}\"}}");
        let py = "a = {version = \"*\", optional = true}\n[tool.poetry.extras]\nx = [\"a\"]\n";
        let a = format!(
            "optional = true\n[package.dependencies]\nmid = [{}, {}]",
            mid("<2", old),
            mid(">=2", new)
        );
        let needs = "optional = true\n[package.dependencies]\nleft = \"*\"";
        let none = "optional = true";
        for (first, last, want) in [
            (needs, none, "left 1.0; Poetry version decides optional"),
            (none, needs, "left 1.0 optional"),
        ] {
            let all = [
                ("a", "1.0", a.as_str()),
                ("left", "1.0", none),
                ("mid", "1.0", first),
                ("mid", "2.0", last),
            ];
            let rows = rows_of_poetry(py, &all, "[extras]\nx = [\"a\"]\n");
            assert!(rows.contains(&want.to_string()), "{rows:?}");
        }
    }

    /// An extra that only the manifest has is newer than the lockfile, and no Poetry
    /// installs it. It says nothing of what the lockfile has for a group that is
    /// gone.
    #[test]
    fn an_extra_that_is_not_locked_changes_no_row_of_a_group() {
        let main = "groups = [\"main\"]";
        let dev = "groups = [\"dev\"]";
        let a = format!("{dev}\n[package.dependencies]\nleft = \"*\"");
        let all = [
            ("a", "1.0", a.as_str()),
            ("left", "1.0", dev),
            ("m", "1.0", main),
        ];
        let py = "m = \"*\"\na = {version = \"*\", optional = true}\n[tool.poetry.extras]\ndev = [\"a\"]\n";
        let rows = rows_of_poetry(py, &all, "");
        assert_eq!(rows, ["a 1.0 dev", "left 1.0 dev", "m 1.0 compile"]);
    }

    /// Projects of Poetry with lockfiles of each format, and all rows for them. No
    /// row says what 1.8.5, 2.0.1, 2.1.4, 2.2.1, 2.3.4 and 2.5.3 do not do. The last
    /// 19 are of lockfiles that Poetry wrote for packages of its own index, and were
    /// compared with 1.4.2 too.
    #[test]
    fn the_scopes_of_whole_projects_are_what_poetry_installs() {
        #[derive(serde::Deserialize)]
        struct Project {
            pyproject: Vec<String>,
            lock: Vec<String>,
            rows: Vec<String>,
        }
        let all = include_str!("fixtures/poetry-scopes.json");
        let all: Vec<Project> = serde_json::from_str(all).unwrap();
        assert!(!all.is_empty());
        for p in all {
            let (py, lock) = (p.pyproject.join("\n"), p.lock.join("\n"));
            let rows = locked_rows(&run(&[
                file("pyproject.toml", &py),
                file("poetry.lock", &lock),
            ]));
            let mut want = p.rows;
            want.sort_unstable();
            assert_eq!(rows, want, "{py}\n{lock}");
        }
    }

    /// The marker of an optional package can name an extra that is not asked for:
    /// it is met when another one has the package. When none is, Poetry 1.8 alone
    /// installs it. What 1.4.2, 1.8.5, 2.1.4, 2.2.1 and 2.5.3 do.
    #[test]
    fn a_marker_can_name_an_extra_that_is_left_out() {
        let of = |marker: &str, extras: &str| {
            let py = format!(
                "a = {{version = \"*\", optional = true, markers = \"{marker}\"}}\n[tool.poetry.extras]\n{extras}\n"
            );
            let a = "optional = true\n[package.dependencies]\nleft = \"*\"";
            let all = [("a", "1.0", a), ("left", "1.0", "optional = true")];
            rows_of_poetry(&py, &all, &format!("[extras]\n{extras}\n"))
        };
        let both = ["a 1.0 optional", "left 1.0 optional"];
        let by = [
            "a 1.0; Poetry version decides optional",
            "left 1.0; Poetry version decides optional",
        ];
        let one = "extra == 'cpu' and extra != 'cuda'";
        assert_eq!(of(one, "cpu = [\"a\"]\ncuda = [\"a\"]"), both);
        assert_eq!(of("extra != 'x'", "x = [\"a\"]\ny = [\"a\"]"), both);
        assert_eq!(of("extra != 'x'", "x = [\"a\"]"), by);
        assert_eq!(of("extra == 'y'", "x = [\"a\"]"), by);
        // With two of them it is, but not for Poetry 1.4: a marker has one extra there.
        let two = "extra == 'x' and extra == 'y'";
        assert_eq!(of(two, "x = [\"a\"]\ny = [\"a\"]"), by);
    }

    /// A lockfile before 1.5 can have an entry whose way is met on no platform.
    /// Its word for the group does not make it installed.
    #[test]
    fn a_category_does_not_say_that_the_way_is_met() {
        let need =
            |name: &str, on: &str| format!("{name} = {{version = \"*\", markers = \"{on}\"}}\n");
        for category in ["main", "dev"] {
            let word = format!("category = \"{category}\"\noptional = false\n");
            let c = format!(
                "{word}[package.dependencies]\n{}",
                need("d", "sys_platform == 'win32'")
            );
            let py = format!(
                "[tool.poetry.group.dev.dependencies]\n{}",
                need("c", "os_name == 'posix'")
            );
            let rows = rows_of_poetry(&py, &[("c", "1.0", &c), ("d", "1.0", &word)], "");
            assert_eq!(
                rows,
                ["c 1.0 dev", "d 1.0; not installed dev"],
                "{category}"
            );
            // For Linux `d` is installed.
            let c = c.replace("win32", "linux");
            let rows = rows_of_poetry(&py, &[("c", "1.0", &c), ("d", "1.0", &word)], "");
            assert_eq!(rows, ["c 1.0 dev", "d 1.0 dev"], "{category}");
        }
    }

    /// A version that the lockfile has twice is one: Poetry takes either entry.
    #[test]
    fn a_version_with_two_entries_has_one_answer() {
        const PY: &str = "a = \"*\"\nb = {version = \"*\", optional = true}\n[tool.poetry.extras]\nx = [\"b\"]\n[tool.poetry.group.dev.dependencies]\nd = \"*\"\n";
        let py = PY;
        let end = "[extras]\nx = [\"b\"]\n";
        let a = "[package.dependencies]\nleft = \"*\"";
        let one = [
            ("a", "1.0", a),
            ("b", "1.0", "optional = true"),
            ("d", "1.0", ""),
            ("left", "1.0", ""),
        ];
        let want = [
            "a 1.0 compile",
            "b 1.0 optional",
            "d 1.0 dev",
            "left 1.0 runtime",
        ];
        assert_eq!(rows_of_poetry(py, &one, end), want);
        // Each of them again, next to it and after all of them.
        let twice: Vec<_> = one.iter().flat_map(|e| [*e, *e]).collect();
        assert_eq!(rows_of_poetry(py, &twice, end), want);
        let twice: Vec<_> = one.iter().chain(&one).copied().collect();
        assert_eq!(rows_of_poetry(py, &twice, end), want);
        // Entries that say different things of one version have the same rows, and
        // no row is for a version that is not installed beside them.
        let of = |more: &str| {
            let mut all = one.to_vec();
            all.push(("left", "1.0", more));
            let mut rows = rows_of_poetry(py, &all, end);
            rows.retain(|r| r.starts_with("left"));
            rows
        };
        for more in [
            "optional = true",
            "[package.dependencies]\nd = \"*\"",
            "[package.source]\ntype = \"legacy\"\nurl = \"https://h.invalid/simple\"\nreference = \"h\"",
        ] {
            let rows = of(more);
            assert_eq!(rows.len() % 2, 0, "{more}: {rows:?}");
            assert_eq!(rows[..rows.len() / 2].len() * 2, rows.len());
            let (once, again): (Vec<_>, Vec<_>) =
                rows.iter().enumerate().partition(|(i, _)| i % 2 == 0);
            let text =
                |of: Vec<(usize, &String)>| of.into_iter().map(|r| r.1.clone()).collect::<Vec<_>>();
            assert_eq!(text(once), text(again), "{more}");
            assert!(
                !rows.iter().any(|r| r.contains("not installed")),
                "{more}: {rows:?}"
            );
        }
        // One from git is not the version that an index has.
        let git = "[package.source]\ntype = \"git\"\nurl = \"https://h.invalid/left.git\"\nreference = \"main\"\nresolved_reference = \"abc\"";
        let rows = of(git);
        assert!(
            rows.iter()
                .any(|r| r.contains("@ git+https://h.invalid/left.git")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|r| !r.contains('@')), "{rows:?}");
        // Each has its own rows.
        let of_dev = format!("groups = [\"dev\"]\n{git}");
        let all = [
            (
                "a",
                "1.0",
                "groups = [\"main\"]\n[package.dependencies]\nleft = \"*\"",
            ),
            ("left", "1.0", "groups = [\"main\"]"),
            ("left", "1.0", of_dev.as_str()),
        ];
        let py = "a = \"*\"\n[tool.poetry.group.dev.dependencies]\nleft = {git = \"https://h.invalid/left.git\"}\n";
        let rows = rows_of_poetry(py, &all, "");
        let want = [
            "a 1.0 compile",
            "left 1.0 @ git+https://h.invalid/left.git@abc dev",
            "left 1.0 runtime",
        ];
        assert_eq!(rows, want);
        // One that differs does not hide two that are the same.
        let other = "[package.dependencies]\nd = \"*\"";
        let mut all = one.to_vec();
        all.extend([("left", "1.0", other), ("left", "1.0", other)]);
        let rows = rows_of_poetry(PY, &all, end);
        assert_eq!(rows.iter().filter(|r| r.starts_with("left")).count(), 2);
    }

    /// In a lockfile with groups a package can have a marker that is not the one
    /// of the way to it. Each Poetry installs it then, though not on the same
    /// platforms.
    #[test]
    fn a_marker_of_a_lockfile_beside_the_way_is_no_matter_of_the_version() {
        const WIN: &str = "sys_platform == 'win32'";
        let of = |marker: &str, more: &[(&str, &str, &str)]| {
            let main = "groups = [\"main\"]";
            let a = format!(
                "{main}\n[package.dependencies]\nleft = {{version = \"*\", markers = \"{WIN}\"}}"
            );
            let left = format!("{main}\nmarkers = \"{marker}\"");
            let mut all = vec![("a", "1.0", a.as_str()), ("left", "1.0", &left)];
            all.extend(more);
            let mut rows = rows_of_poetry("a = \"*\"\n", &all, "");
            rows.retain(|r| r.starts_with("left"));
            rows
        };
        assert_eq!(of(WIN, &[]), ["left 1.0 runtime"]);
        assert_eq!(of("sys_platform == 'linux'", &[]), ["left 1.0 runtime"]);
        // Also where the project asks for what has it with an extra.
        let groups = "groups = [\"main\"]";
        let a = format!(
            "{groups}\n[package.dependencies]\nleft = {{version = \"*\", markers = \"{WIN}\"}}"
        );
        let left = format!("{groups}\nmarkers = \"sys_platform == 'linux'\"");
        let py = "a = {version = \"*\", extras = [\"t\"]}\n";
        let rows = rows_of_poetry(py, &[("a", "1.0", &a), ("left", "1.0", &left)], "");
        assert_eq!(rows, ["a 1.0 compile", "left 1.0 runtime"]);
        // Or the project names it under a marker that is not met, and something
        // optional has it there.
        let main = "groups = [\"main\"]";
        let b = format!("optional = true\n{main}\n[package.dependencies]\nleft = \"*\"");
        let left = format!("{main}\nmarkers = \"sys_platform == 'linux'\"");
        let never = "markers = \"python_version < '3.9'\"";
        for (named, want) in [
            (
                format!("left = {{version = \"*\", {never}}}"),
                "left 1.0 runtime",
            ),
            (String::new(), "left 1.0; Poetry version decides runtime"),
        ] {
            let py = format!("b = {{version = \"*\", optional = true}}\n{named}\n");
            let rows = rows_of_poetry(&py, &[("b", "1.0", &b), ("left", "1.0", &left)], "");
            assert!(rows.contains(&want.to_string()), "{rows:?}");
        }
        // Among several versions of a package that is not looked at.
        let two = [("z", "1.0", main), ("z", "2.0", main)];
        let by = "left 1.0; Poetry version decides runtime";
        assert_eq!(of("sys_platform == 'linux'", &two), [by]);
    }

    /// Poetry 1.8 reads the last entry of a name for a lockfile with groups too,
    /// and does not come to what only another one needs.
    #[test]
    fn what_one_entry_of_an_extra_needs_depends_on_poetry_with_groups_too() {
        const POETRY: &str = "[tool.poetry]\nname = \"app\"\n[tool.poetry.dependencies]\npython = \"^3.11\"\na = [{version = \"<2\", python = \"<3.12\", optional = true}, {version = \">=2\", python = \">=3.12\", optional = true}]\n[tool.poetry.extras]\nx = [\"a\"]\n";
        const PROJECT: &str = "[project]\nname = \"app\"\nrequires-python = \">=3.11,<4\"\n[project.optional-dependencies]\nx = [\"a<2 ; python_version < '3.12'\", \"a>=2 ; python_version >= '3.12'\"]\n";
        let of = |py: &str, last: &str| {
            let on = |marker: &str| {
                format!(
                    "optional = true\ngroups = [\"main\"]\nmarkers = \"{marker} and extra == \\\"x\\\"\"\n"
                )
            };
            let old = on("python_version == \\\"3.11\\\"") + "[package.dependencies]\nleft = \"*\"";
            let new =
                on("python_version >= \\\"3.12\\\"") + &format!("[package.dependencies]\n{last}");
            let left = on("python_version == \\\"3.11\\\"");
            let entry = |name: &str, version: &str, more: &str| {
                format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{more}\n")
            };
            let lock = entry("a", "1.0", &old)
                + &entry("a", "2.0", &new)
                + &entry("left", "1.0", &left)
                + "[extras]\nx = [\"a\"]\n[metadata]\nlock-version = \"2.1\"\npython-versions = \"^3.11\"\n";
            let files = [file("pyproject.toml", py), file("poetry.lock", &lock)];
            let mut rows = locked_rows(&run(&files));
            rows.retain(|r| r.starts_with("left"));
            rows
        };
        let certain = ["left 1.0 optional"];
        assert_eq!(
            of(POETRY, ""),
            ["left 1.0; Poetry version decides optional"]
        );
        assert_eq!(of(POETRY, "left = \"*\""), certain);
        // Poetry 1 does not read a project without its table.
        assert_eq!(of(PROJECT, ""), certain);
    }

    /// A package of an extra that a group has too can be in a lockfile with
    /// groups as if the project itself needed it. Poetry from 2.3 on installs it
    /// then, and 1.8 to 2.2 do not.
    #[test]
    fn a_package_of_an_extra_and_a_group_depends_on_the_version_of_poetry() {
        let of = |main: &str, group: &str, groups: &str| {
            let py = format!(
                "{main}\n[tool.poetry.extras]\nx = [\"left\"]\n[tool.poetry.group.dev.dependencies]\n{group}\n"
            );
            let left = format!("{groups}\n[package.dependencies]\nsub = \"*\"");
            let all = [("left", "1.0", left.as_str()), ("sub", "1.0", groups)];
            rows_of_poetry(&py, &all, "[extras]\nx = [\"left\"]\n")
        };
        let optional = "left = {version = \"*\", optional = true}";
        let both = "groups = [\"main\", \"dev\"]";
        assert_eq!(
            of(optional, "left = \"*\"", both),
            [
                "left 1.0 dev",
                "left 1.0 optional",
                "left 1.0; Poetry version decides runtime",
                "sub 1.0 dev",
                "sub 1.0 optional",
                "sub 1.0; Poetry version decides runtime"
            ]
        );
        // With the marker of the extra it is not there without it.
        let marked = format!("{both}\nmarkers = {{main = \"extra == \\\"x\\\"\"}}");
        assert_eq!(
            of(optional, "left = \"*\"", &marked),
            [
                "left 1.0 dev",
                "left 1.0 optional",
                "sub 1.0 dev",
                "sub 1.0 optional"
            ]
        );
        // What the project needs as well is there with every version.
        let with = format!("{optional}\nsub = \"*\"");
        assert!(of(&with, "left = \"*\"", both).contains(&"sub 1.0 compile".to_string()));
        // The markers on the way to it are never met together.
        let mac = "left = {version = \"*\", markers = \"sys_platform == 'darwin'\"}";
        let left = "groups = [\"main\"]\nmarkers = \"sys_platform == 'darwin'\"\n[package.dependencies]\nsub = {version = \"*\", markers = \"sys_platform == 'linux'\"}";
        let py = format!("{mac}\n[tool.poetry.group.dev.dependencies]\nsub = \"*\"\n");
        assert_eq!(
            rows_of_poetry(&py, &[("left", "1.0", left), ("sub", "1.0", both)], ""),
            [
                "left 1.0 compile",
                "sub 1.0 dev",
                "sub 1.0; Poetry version decides runtime"
            ]
        );
        // Nothing that is known needs it: the lockfile is believed.
        let older = of("", "", both);
        assert!(older.contains(&"left 1.0 runtime".to_string()), "{older:?}");
    }

    /// A version that needs another one than can be there is not there, and so
    /// the one beside it is certain, as with Poetry 1.8 to 2.5.
    #[test]
    fn a_version_whose_needs_cannot_be_met_leaves_the_other_certain() {
        let two = "p2 = [{version = \"<2\", markers = \"python_version < '3.12'\"}, {version = \">=2\", markers = \"python_version >= '3.12'\"}]\n";
        let needs = |what: &str| format!("[package.dependencies]\np2 = {what}");
        let of = |need: &str| {
            let need = needs(need);
            let all = [
                ("p0", "1.0", ""),
                ("p0", "2.0", need.as_str()),
                ("p2", "1.0", ""),
                ("p2", "3.0", ""),
            ];
            let rows = rows_of_poetry(&format!("p0 = \"*\"\n{two}"), &all, "");
            rows[..rows.len() - 2].to_vec()
        };
        assert_eq!(of("\"<2\""), ["p0 1.0 compile", "p0 2.0 compile"]);
        // Met everywhere: the highest one.
        assert_eq!(of("\"*\""), ["p0 1.0; not installed dev", "p0 2.0 compile"]);
        // None of the versions in the lockfile fits: it is older than this.
        let unfit = ["p0 1.0 || 2.0 compile"; 2];
        assert_eq!(of("\"9\""), unfit);
        // A marker that is not known does not leave one out.
        let odd = of("{version = \"<2\", markers = \"python_version in '3.12 3.13'\"}");
        assert_eq!(odd, ["p0 1.0 || 2.0 compile"; 2]);
        // One that only an extra of the package needs does not either.
        let extra = of("{version = \"<2\", optional = true}");
        assert_eq!(extra, ["p0 1.0; not installed dev", "p0 2.0 compile"]);
        // None of several that it could be is left.
        let need = needs("\">=2\"");
        let all = [
            ("p0", "1.0", ""),
            ("p0", "2.0", need.as_str()),
            ("p2", "1.0", ""),
            ("p2", "2.0", ""),
            ("p2", "3.0", ""),
        ];
        let rows = rows_of_poetry("p0 = \"*\"\np2 = \"<2\"\n", &all, "");
        assert_eq!(rows[..2], ["p0 1.0 compile", "p0 2.0; not installed dev"]);
        // Along a row of packages.
        let first = needs("\"<2\"");
        let rows = rows_of_poetry(
            &format!("p0 = \"*\"\n{two}"),
            &[
                ("p0", "1.0", ""),
                ("p0", "2.0", "[package.dependencies]\np1 = \">=2\""),
                ("p1", "1.0", ""),
                ("p1", "2.0", &first),
                ("p2", "1.0", ""),
                ("p2", "3.0", ""),
            ],
            "",
        );
        assert_eq!(rows[..2], ["p0 1.0 compile", "p0 2.0 compile"]);
    }

    /// The same along a longer row, from its end on: each version that is left out
    /// leaves out the one that needs it. No Poetry from 1.8.5 to 2.5.3 installs
    /// the first of them.
    #[test]
    fn a_row_of_versions_that_cannot_be_met_is_followed_to_its_start() {
        let need = |i: usize| format!("[package.dependencies]\np{i} = \">=2\"");
        let needs = [need(1), need(2), need(3)];
        let mut all = Vec::new();
        for (name, need) in ["p0", "p1", "p2"].into_iter().zip(&needs) {
            all.extend([(name, "1.0", ""), (name, "2.0", need.as_str())]);
        }
        all.extend([("p3", "1.0", ""), ("p3", "2.0", "")]);
        let rows = rows_of_poetry("p0 = \"*\"\np3 = \"<2\"\n", &all, "");
        assert_eq!(rows[..2], ["p0 1.0 compile", "p0 2.0; not installed dev"]);
        let left = "p1 1.0; not installed dev";
        assert!(rows.contains(&left.to_string()), "{rows:?}");
    }

    /// A bound under a marker that is not known does not refuse a version, and so
    /// what needs that version may be there.
    #[test]
    fn a_bound_that_may_not_count_refuses_nothing() {
        let odd = "[package.dependencies]\nx = {version = \"<2\", markers = \"python_version in '3.11 3.12'\"}";
        let all = [
            ("old", "1.0", odd),
            ("x", "1.0", ""),
            ("x", "2.0", ""),
            ("y", "1.0", ""),
            ("y", "2.0", "[package.dependencies]\nx = \">=2\""),
        ];
        let py = "old = \"*\"\nx = \"*\"\ny = \"*\"\n";
        assert_eq!(
            rows_of_poetry(py, &all, "")[1..],
            [
                "x 1.0 || 2.0 compile",
                "x 1.0 || 2.0 compile",
                "y 1.0 || 2.0 compile",
                "y 1.0 || 2.0 compile"
            ]
        );
    }

    /// With many groups not each of their combinations is looked at: a version
    /// that nothing refuses may be there, and one that the project refuses not.
    #[test]
    fn with_many_groups_a_version_that_is_refused_is_not_there() {
        let entries = [
            ("left", "1.0", ""),
            ("left", "2.0", ""),
            ("left", "3.0", ""),
            ("tool", "1.0", ""),
            ("web", "1.0", "[package.dependencies]\nleft = \"*\""),
        ];
        let groups: String = ["dev", "docs", "test"]
            .map(|g| format!("[tool.poetry.group.{g}.dependencies]\ntool = \"*\"\n"))
            .concat();
        let py = format!("left = \"<3\"\nweb = \"*\"\n{groups}");
        let rows = rows_of_poetry(&py, &entries, "");
        assert_eq!(
            rows[..3],
            [
                "left 1.0; or none compile",
                "left 2.0 compile",
                "left 3.0; not installed dev"
            ]
        );
    }

    /// What rests on one of very many releases is not certain for Poetry either.
    #[test]
    fn a_package_for_one_of_very_many_releases_is_not_certain() {
        let on =
            |i: usize| format!("{{version = \"*\", markers = \"platform_release >= '{i}.0'\"}}");
        for (n, want) in [(3, "left 1.0 compile"), (90, "left 1.0; or none compile")] {
            let more: String = (0..n).map(|i| format!("m{i} = {}\n", on(i + 10))).collect();
            let py = format!("left = {}\n{more}", on(9));
            for two in [&[][..], &[("two", "1.0", ""), ("two", "2.0", "")]] {
                let mut all = vec![("left", "1.0", "")];
                all.extend(two);
                let py = if two.is_empty() {
                    py.clone()
                } else {
                    format!("{py}two = \"*\"\n")
                };
                assert_eq!(rows_of_poetry(&py, &all, "")[0], want, "{n} {two:?}");
            }
        }
    }

    /// Something that only one of two possible versions brings is not certain,
    /// though which version of it that is does not depend on them.
    #[test]
    fn what_one_of_two_versions_brings_is_not_certain() {
        let py = "p0 = \"*\"\np1 = \"*\"\np2 = {version = \"*\", optional = true}\n[tool.poetry.extras]\nx = [\"p2\"]\n";
        let all = [
            ("p0", "1.0", ""),
            (
                "p0",
                "2.0",
                "[package.dependencies]\np1 = \"<2\"\np2 = \"*\"",
            ),
            ("p1", "1.0", ""),
            ("p1", "2.0", ""),
            ("p2", "2.0", ""),
        ];
        let rows = rows_of_poetry(py, &all, "[extras]\nx = [\"p2\"]\n");
        assert_eq!(
            rows[rows.len() - 2..],
            ["p2 2.0 optional", "p2 2.0; or none runtime"]
        );
    }

    /// Many groups, each with a choice between versions, and many rounds of it.
    #[test]
    fn many_groups_and_choices_take_few_steps() {
        let steps = |n: usize, groups: usize| {
            let mut lock = String::new();
            for i in 0..n {
                let next = i + 1;
                lock += &format!(
                    "[[package]]\nname = \"p{i}\"\nversion = \"2\"\n[package.dependencies]\np{next} = \"<2\"\n[[package]]\nname = \"p{i}\"\nversion = \"1\"\n[package.dependencies]\np{next} = \"*\"\n"
                );
            }
            lock += "[metadata]\nlock-version = \"2.0\"\n";
            let group = |g: usize| {
                format!(
                    "[tool.poetry.group.g{g}.dependencies]\np{g} = \"*\"\np{} = \"*\"\n",
                    g + 1
                )
            };
            let py: String = (0..groups).map(group).collect();
            let files = [file("pyproject.toml", &py), file("poetry.lock", &lock)];
            crate::work::steps_of(|| {
                run(&files);
            })
        };
        let (few, many) = (steps(300, 12), steps(1200, 12));
        assert!(many < few * 6, "{few} {many}");
        let groups = steps(1200, 200);
        assert!(groups < many * 2, "{groups} {many}");
    }

    /// Each search is small, and there are very many of them: one for each two
    /// groups. What is left out then may be there.
    #[test]
    fn many_searches_have_an_end_together() {
        let groups: Vec<String> = (0..16).map(|g| format!("g{g}")).collect();
        let sets: Vec<String> = groups
            .iter()
            .map(|g| format!("[{{ package = \"app\", group = \"{g}\" }}]"))
            .collect();
        let needs: Vec<String> = (0..600).map(|i| format!("{{ name = \"p{i}\" }}")).collect();
        let mut lock = format!(
            "version = 1\nconflicts = [{}]\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{}]\n[package.dev-dependencies]\n",
            sets.join(", "),
            needs.join(", ")
        );
        for g in &groups {
            lock += &format!("{g} = [{{ name = \"p0\" }}]\n");
        }
        // Only all of the groups together bring it.
        let all: Vec<String> = groups
            .iter()
            .map(|g| format!("extra == 'group-3-app-{g}'"))
            .collect();
        for i in 0..600 {
            let marker = all.join(" and ");
            let odd = format!(", {{ name = \"odd\", marker = \"{marker}\" }}");
            let odd = if i == 0 { odd.as_str() } else { "" };
            lock += &format!(
                "[[package]]\nname = \"p{i}\"\nversion = \"1\"\ndependencies = [{{ name = \"left\" }}{odd}]\n"
            );
        }
        for i in 0..60 {
            lock += &format!("[[package]]\nname = \"left\"\nversion = \"{i}\"\n");
        }
        lock += "[[package]]\nname = \"odd\"\nversion = \"1\"\n";
        let py = "[project]\nname = \"app\"\n";
        let files = [file("pyproject.toml", py), file("uv.lock", &lock)];
        let mut out = None;
        let steps = crate::work::steps_of(|| out = Some(run(&files)));
        let out = out.unwrap();
        let capped = |d: &Diagnostic| d.code == DiagCode::CountCap;
        assert!(out.diagnostics.iter().any(capped));
        assert!(locked_rows(&out).contains(&"odd 1; or none runtime".to_string()));
        assert!(steps < 4_000_000, "{steps}");
    }

    /// Long markers, each to be read again for every group in conflict.
    #[test]
    fn long_markers_and_many_groups_in_conflict_take_few_steps() {
        let steps = |n: usize| {
            let groups: Vec<String> = (0..16).map(|g| format!("g{g}")).collect();
            let sets: Vec<String> = groups
                .iter()
                .map(|g| format!("[{{ package = \"app\", group = \"{g}\" }}]"))
                .collect();
            let mut lock = format!(
                "version = 1\nrequires-python = \">=3.8\"\nconflicts = [{}]\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{{ name = \"p0\" }}]\n[package.dev-dependencies]\n",
                sets.join(", ")
            );
            for g in &groups {
                lock += &format!("{g} = [{{ name = \"p0\" }}]\n");
            }
            let part = |i: usize| {
                let g = &groups[i % 16];
                format!(
                    "(python_full_version < '3.{}.{}' and platform_machine == 'm{}' and extra == 'group-3-app-{g}')",
                    8 + i % 6,
                    i % 11,
                    i % 40
                )
            };
            for i in 0..n {
                let parts: Vec<String> = (i..i + 100).map(part).collect();
                lock += &format!(
                    "[[package]]\nname = \"p{i}\"\nversion = \"1\"\ndependencies = [{{ name = \"p{}\" }}, {{ name = \"p{}\", marker = \"{}\" }}]\n",
                    i + 1,
                    i + 2,
                    parts.join(" or ")
                );
            }
            let py = "[project]\nname = \"app\"\ndependencies = [\"p0\"]\n";
            let files = [file("pyproject.toml", py), file("uv.lock", &lock)];
            (
                lock.len() as u64,
                crate::work::steps_of(|| {
                    run(&files);
                }),
            )
        };
        let ((_, few), (len, many)) = (steps(50), steps(400));
        assert!(many < few * 16, "{few} {many}");
        assert!(many < len * 400, "{len} {many}");
    }

    /// The entries of a lockfile do not each repeat a long list of extras.
    #[test]
    fn many_extras_of_a_build_requirement_are_not_repeated() {
        let extras: Vec<String> = (0..500).map(|i| format!("x{i}")).collect();
        let long = "y".repeat(500);
        let py = format!(
            "[build-system]\nrequires = [\"left[{},{long}]\"]\n[project]\nname = \"app\"\ndependencies = [\"left\"]\n",
            extras.join(",")
        );
        let lists: Vec<String> = extras.iter().map(|e| format!("{e} = []")).collect();
        let lock = format!(
            "version = 1\n[[package]]\nname = \"left\"\nversion = \"1\"\nsource = {{ registry = \"r\" }}\n[package.optional-dependencies]\n{}\n{long} = []\n",
            lists.join("\n")
        );
        let o = run(&[file("pyproject.toml", &py), file("uv.lock", &lock)]);
        let left = one(&o, Ecosystem::Pypi, "left", DepSource::Locked);
        assert_eq!(extras_of(&left.raw_name).count(), MAX_EXTRAS);
        assert!(!left.raw_name.contains('y'), "{}", left.raw_name);
    }

    /// The places of a requirement are not taken for a range that is not
    /// understood.
    #[test]
    fn a_requirement_with_places_is_not_noted_as_unreadable() {
        let uv = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n[tool.uv.sources]\nleft = [{ git = \"https://h.invalid/left\", marker = \"sys_platform == 'linux'\" }, { index = \"cpu\", marker = \"sys_platform == 'win32'\" }]\n";
        let poetry = "[tool.poetry.dependencies]\nleft = [{ version = \"^1\", python = \"<3.10\" }, { git = \"https://h.invalid/left\", python = \">=3.10\" }]\n";
        for text in [uv, poetry] {
            let o = run(&[file("pyproject.toml", text)]);
            assert_eq!(dep(&o, Ecosystem::Pypi, "left").len(), 2, "{text}");
            assert!(o.diagnostics.is_empty(), "{text}: {:?}", o.diagnostics);
        }
    }

    #[test]
    fn poetry_lock() {
        let py = "[tool.poetry]\nname = \"p\"\n[tool.poetry.dependencies]\nrequests = \"^2\"\n[tool.poetry.group.dev.dependencies]\nblack = \"*\"\n";
        let lock = r#"
[[package]]
name = "requests"
version = "2.31.0"
optional = false

[package.dependencies]
urllib3 = ">=1.21.1,<3"
"charset-normalizer" = ">=2,<4"

[[package]]
name = "urllib3"
version = "2.2.0"

[[package]]
name = "charset-normalizer"
version = "3.3.2"

[[package]]
name = "black"
version = "24.1.0"
category = "dev"

[[package]]
name = "local-thing"
version = "0.0.0"

[package.source]
type = "directory"
url = "../local-thing"

[metadata]
lock-version = "2.0"
"#;
        let o = run(&[file("pyproject.toml", py), file("poetry.lock", lock)]);
        let locked = |n| one(&o, Ecosystem::Pypi, n, DepSource::Locked);
        assert_eq!(locked("requests").scope, Scope::Compile);
        assert_eq!(locked("urllib3").scope, Scope::Runtime);
        assert_eq!(
            locked("charset_normalizer").locked_version.as_deref(),
            Some("3.3.2")
        );
        assert_eq!(locked("black").scope, Scope::Dev);
        let local = locked("local-thing");
        assert_eq!(
            local.locked_version.as_deref(),
            Some("0.0.0 @ ../local-thing")
        );
        assert!(matches!(local.target, Resolution::Unresolved { .. }));
    }

    #[test]
    fn toml_subset() {
        let src = r#"
# comment
title = "a \"quoted\" \u00e9 string"
lit = 'C:\path'
ml = """
line one \
   continued"""
mll = '''
raw\n'''
num = 3
bool = true
date = 1979-05-27T07:32:00Z
"dotted.key" = 1
a.b.c = "deep"
inline = { x = 1, y = { z = "w" } }
arr = [ [1, 2], ["x", 'y'], ]

[t."quoted header"]
k = "v"

[[aot]]
n = "1"
[aot.sub]
s = "x"
[[aot]]
n = "2"
"#;
        let (v, errs) = toml_lite::parse(src, 64);
        assert!(errs.is_empty(), "{errs:#?}");
        assert_eq!(
            v.get("title").and_then(|x| x.as_str()),
            Some("a \"quoted\" \u{e9} string")
        );
        assert_eq!(v.get("lit").and_then(|x| x.as_str()), Some("C:\\path"));
        assert_eq!(
            v.get("ml").and_then(|x| x.as_str()),
            Some("line one continued")
        );
        assert_eq!(v.get("mll").and_then(|x| x.as_str()), Some("raw\\n"));
        assert!(v.get("bool").unwrap().is_true());
        assert_eq!(
            v.get("date"),
            Some(&toml_lite::Value::Other("1979-05-27T07:32:00Z".into(), 12))
        );
        assert!(v.get("dotted.key").is_some());
        assert_eq!(
            v.path(&["a", "b", "c"]).and_then(|x| x.as_str()),
            Some("deep")
        );
        assert_eq!(
            v.path(&["inline", "y", "z"]).and_then(|x| x.as_str()),
            Some("w")
        );
        assert_eq!(
            v.get("arr").and_then(|x| x.as_arr()).map(<[_]>::len),
            Some(2)
        );
        assert_eq!(
            v.path(&["t", "quoted header", "k"])
                .and_then(|x| x.as_str()),
            Some("v")
        );
        let aot = v.get("aot").and_then(|x| x.as_arr()).unwrap();
        assert_eq!(aot.len(), 2);
        assert_eq!(
            aot[0].path(&["sub", "s"]).and_then(|x| x.as_str()),
            Some("x")
        );
        assert_eq!(aot[1].get("n").and_then(|x| x.as_str()), Some("2"));

        // Errors are reported and parsing resumes at the next header.
        let (v, errs) = toml_lite::parse("a = \"unterminated\nb = [1,\n[ok]\nc = \"yes\"\n", 64);
        assert!(!errs.is_empty());
        assert_eq!(v.path(&["ok", "c"]).and_then(|x| x.as_str()), Some("yes"));
        let (_, errs) = toml_lite::parse("x = 1\nx = 2\n", 64);
        assert_eq!(errs.len(), 1);
    }

    /// A table with many keys, or many tables, and one with a long name: the
    /// work grows with the size of the file.
    #[test]
    fn a_wide_toml_table_takes_few_steps() {
        type Shape = fn(usize) -> String;
        let shapes: &[(&str, Shape)] = &[
            ("keys", |n| {
                let all: String = (0..n).map(|i| format!("k{i}=1\n")).collect();
                format!("version = 1\n[a]\n{all}")
            }),
            ("tables", |n| {
                (0..n).map(|i| format!("[k{i}]\nx=1\n")).collect()
            }),
            ("lists of tables", |n| {
                (0..n).map(|i| format!("[[k{i}]]\nx=1\n")).collect()
            }),
            ("inline", |n| {
                let all: Vec<String> = (0..n).map(|i| format!("k{i}=1")).collect();
                format!("a = {{{}}}\n", all.join(","))
            }),
            ("dotted", |n| {
                (0..n).map(|i| format!("a.k{i}.x=1\n")).collect()
            }),
            ("a long name", |n| {
                let all: String = (0..n).map(|i| format!("k{i}=1\n")).collect();
                format!("[{}]\n{all}", "a".repeat(8 * n))
            }),
        ];
        for (shape, text) in shapes {
            let steps = |n: usize| {
                let text = text(n);
                crate::work::steps_of(|| {
                    let (_, errs) = toml_lite::parse(&text, 64);
                    assert!(errs.is_empty(), "{shape}: {errs:?}");
                })
            };
            let (few, many) = (steps(250), steps(1000));
            assert!(many < 6 * few, "{shape}: {few} {many}");
        }
    }

    /// The keys of a wide table keep their order, and one that is there twice
    /// or is no table has its error.
    #[test]
    fn a_wide_toml_table_keeps_its_order_and_errors() {
        let keys: Vec<String> = (0..100).map(|i| format!("k{}", 99 - i)).collect();
        let all: String = keys.iter().map(|k| format!("{k} = \"{k}\"\n")).collect();
        let src = format!(
            "[a]\n{all}k7 = 2\n\n[a.k5]\n\n[[a]]\n\n[a.t]\nx = 1\n[[a.t]]\n\n[a.t]\ny = 2\n"
        );
        let (v, errs) = toml_lite::parse(&src, 64);
        let said: Vec<(u32, &str)> = errs.iter().map(|e| (e.line, e.msg.as_str())).collect();
        let want = [
            (103, "duplicate key k7"),
            (105, "k5 is not a table"),
            (107, "a is not an array of tables"),
            (111, "t is not an array of tables"),
        ];
        assert_eq!(said, want);
        let a = v.get("a").and_then(|a| a.as_table()).unwrap();
        let names: Vec<&str> = a.iter().map(|(k, _)| k.as_str()).collect();
        let want: Vec<&str> = keys.iter().map(String::as_str).chain(["t"]).collect();
        assert_eq!(names, want);
        for k in &keys {
            assert_eq!(v.path(&["a", k]).and_then(|x| x.as_str()), Some(&**k));
        }
        assert!(v.path(&["a", "t", "x"]).is_some() && v.path(&["a", "t", "y"]).is_some());
    }

    /// Many dependency groups take few steps, and of two with one name the
    /// first counts.
    #[test]
    fn many_dependency_groups_take_few_steps() {
        let py = |n: usize| {
            let all: String = (0..n).map(|i| format!("g{i} = []\n")).collect();
            format!("[project]\nname = \"x\"\n[dependency-groups]\n{all}")
        };
        let steps = |n: usize| {
            let files = [file("pyproject.toml", &py(n))];
            crate::work::steps_of(|| drop(run(&files)))
        };
        let (few, many) = (steps(250), steps(1000));
        assert!(many < 6 * few, "{few} {many}");
        let twice = "a_b = [\"one\"]\nA-B = [\"two\"]\nc = [{include-group = \"A.b\"}]\n";
        let out = run(&[file("pyproject.toml", &(py(0) + twice))]);
        assert!(!dep(&out, Ecosystem::Pypi, "one").is_empty());
        assert!(dep(&out, Ecosystem::Pypi, "two").is_empty());
    }

    #[test]
    fn xml_subset() {
        let src = "\u{feff}<?xml version=\"1.0\"?>\n<!DOCTYPE x>\n<Project Sdk='Microsoft.NET.Sdk'>\n  <!-- <PackageReference Include=\"Commented\" /> -->\n  <PropertyGroup><PackageId>A&amp;B</PackageId><D><![CDATA[<raw>]]></D></PropertyGroup>\n  <ItemGroup>\n    <PackageReference\n       Include=\"X\" Version=\"1.0\"/>\n  </ItemGroup>\n</Project>\n";
        let src = src.trim_start_matches('\u{feff}');
        let doc = xml_lite::parse(src, 64, 1000).unwrap();
        let root = doc.root().unwrap();
        assert_eq!(root.name, "project");
        assert_eq!(root.attr("sdk"), Some("Microsoft.NET.Sdk"));
        assert_eq!(root.line, 3);
        let pg = doc.children(root).next().unwrap();
        let ids: Vec<_> = doc.children(pg).map(|e| e.text.clone()).collect();
        assert_eq!(ids, ["A&B", "<raw>"]);
        let ig = doc.children(root).nth(1).unwrap();
        let pr = doc.children(ig).next().unwrap();
        assert_eq!(
            (pr.name.as_str(), pr.attr("include"), pr.line),
            ("packagereference", Some("X"), 7)
        );
        assert_eq!(doc.children(ig).count(), 1);
        for bad in [
            "<a><b></a>",
            "<a>",
            "</a>",
            "<a x=1/>",
            "<!DOCTYPE x [<!ENTITY e 'x'>]><a/>",
            "<a><!-- x</a>",
        ] {
            assert!(xml_lite::parse(bad, 64, 1000).is_err(), "{bad}");
        }
        assert_eq!(xml_lite::decode("&lt;&#65;&#x42;&bogus;&"), "<AB&bogus;&");
    }

    const CPM: &str = r#"<Project>
  <ItemGroup>
    <PackageVersion Include="Newtonsoft.Json" Version="13.0.4" />
    <PackageVersion Include="Microsoft.SourceLink.GitHub" Version="8.0.0" />
    <PackageVersion Include="NUnit" Version="4.0.0" />
    <GlobalPackageReference Include="Nerdbank.GitVersioning" Version="3.6.0" />
  </ItemGroup>
</Project>"#;

    const ROOT_PROPS: &str = r#"<Project>
  <PropertyGroup>
    <VersionPrefix>12.0.0</VersionPrefix>
    <VersionSuffix>preview.1</VersionSuffix>
    <ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.SourceLink.GitHub" PrivateAssets="All" />
  </ItemGroup>
</Project>"#;

    const TEST_PROPS: &str = r#"<Project>
  <Import Project="$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))" />
  <PropertyGroup>
    <IsPackable>false</IsPackable>
  </PropertyGroup>
</Project>"#;

    const LIB: &str = "\u{feff}<Project Sdk=\"Microsoft.NET.Sdk\">
  <PropertyGroup>
    <TargetFramework>net8.0</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <!-- <PackageReference Include=\"Commented.Out\" Version=\"1.0\" /> -->
    <PackageReference Include=\"Newtonsoft.Json\" Condition=\"'$(TargetFramework)' == 'net8.0'\" />
    <PackageReference Include=\"Newtonsoft.Json\" Condition=\"'$(TargetFramework)' == 'net6.0'\" />
    <PackageReference Include=\"Explicit.Pkg\">
      <Version>[1.0,2.0)</Version>
    </PackageReference>
    <PackageReference Include=\"No.Version.Anywhere\" />
  </ItemGroup>
  <ItemGroup>
    <ProjectReference Include=\"..\\Gen\\Gen.csproj\" OutputItemType=\"Analyzer\" ReferenceOutputAssembly=\"false\" />
    <ProjectReference Include=\"..\\..\\..\\outside\\Nope.csproj\" />
  </ItemGroup>
</Project>";

    const GEN: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <PackageId>My.Generators</PackageId>
    <AssemblyName>Ignored.Assembly</AssemblyName>
    <Version>2.0.0</Version>
  </PropertyGroup>
</Project>"#;

    const TESTS: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="NUnit" />
    <ProjectReference Include="../../src/Lib/Lib.csproj" />
  </ItemGroup>
</Project>"#;

    fn dotnet_fixture() -> Vec<SourceFile> {
        vec![
            file("Directory.Packages.props", CPM),
            file("Directory.Build.props", ROOT_PROPS),
            file("src/Lib/Lib.csproj", LIB),
            file("src/Gen/Gen.csproj", GEN),
            file("test/Directory.Build.props", TEST_PROPS),
            file("test/Lib.Tests/Lib.Tests.csproj", TESTS),
            file(
                "samples/Demo/Demo.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"/>",
            ),
        ]
    }

    #[test]
    fn msbuild_projects_cpm_props_and_references() {
        let o = run(&dotnet_fixture());
        assert_eq!(o.modules.len(), 4);
        let names: Vec<_> = o.modules.iter().map(|m| m.name.clone().unwrap()).collect();
        assert_eq!(names, ["Lib", "My.Generators", "Lib.Tests", "Demo"]);
        // Tests are not packable (inherited IsPackable=false and stem); samples are not primary.
        assert_eq!(pubs(&o), ["nuget:lib", "nuget:my.generators"]);
        let lib = &o.publications[0];
        assert_eq!(lib.version.as_deref(), Some("12.0.0-preview.1"));
        assert_eq!(lib.confidence, Confidence::Inferred);
        let g = &o.publications[1];
        assert_eq!(
            (g.confidence, g.version.as_deref()),
            (Confidence::Exact, Some("2.0.0"))
        );
        assert_eq!(g.provenance.path, "src/Gen/Gen.csproj");
        assert_eq!(g.provenance.line, Some(3));

        // Of two references with a condition, the one for its framework.
        let nj: Vec<_> = dep(&o, Ecosystem::Nuget, "Newtonsoft.Json");
        assert_eq!(nj.len(), 1, "that of its framework: {nj:#?}");
        for d in &nj {
            assert_eq!(d.source, DepSource::CentralPackage);
            assert_eq!(d.constraint, Some(constraint("13.0.4", true)));
            assert_eq!(d.provenance.path, "src/Lib/Lib.csproj");
        }
        let lines: Vec<_> = nj.iter().map(|d| d.provenance.line).collect();
        assert_eq!(lines, [Some(7)]);
        assert!(dep(&o, Ecosystem::Nuget, "Commented.Out").is_empty());
        let ex = one(&o, Ecosystem::Nuget, "explicit.pkg", DepSource::Declared);
        assert_eq!(ex.constraint, Some(constraint("[1.0,2.0)", true)));
        assert!(
            one(
                &o,
                Ecosystem::Nuget,
                "No.Version.Anywhere",
                DepSource::Declared
            )
            .constraint
            .is_none()
        );

        // Directory.Build.props items apply to every project under it, at the props line.
        let sl = dep(&o, Ecosystem::Nuget, "Microsoft.SourceLink.GitHub");
        assert_eq!(sl.len(), 4);
        assert!(
            sl.iter()
                .all(|d| d.provenance.path == "Directory.Build.props"
                    && d.provenance.line == Some(8))
        );
        assert!(sl.iter().all(|d| d.scope >= Scope::Build));
        let gv = dep(&o, Ecosystem::Nuget, "Nerdbank.GitVersioning");
        assert_eq!(gv.len(), 4);
        assert!(
            gv.iter()
                .all(|d| d.scope == Scope::Build && d.source == DepSource::CentralPackage)
        );

        let gen_ref = one(&o, Ecosystem::Nuget, "my.generators", DepSource::Declared);
        assert_eq!(
            gen_ref.target,
            Resolution::InternalResolved {
                module: ModuleIdx(1)
            }
        );
        assert_eq!(gen_ref.scope, Scope::Build);
        let nope = one(&o, Ecosystem::Nuget, "Nope", DepSource::Declared);
        assert!(matches!(nope.target, Resolution::Unresolved { .. }));

        let nunit = one(&o, Ecosystem::Nuget, "NUnit", DepSource::CentralPackage);
        assert_eq!(nunit.scope, Scope::Test);
        let lib_ref: Vec<_> = dep(&o, Ecosystem::Nuget, "Lib");
        assert_eq!(lib_ref.len(), 1);
        assert_eq!(
            lib_ref[0].target,
            Resolution::InternalResolved {
                module: ModuleIdx(0)
            }
        );
        assert_eq!(lib_ref[0].scope, Scope::Test);
    }

    #[test]
    fn msbuild_imports_properties_and_update_remove() {
        let props = r#"<Project>
  <Import Project="$(MSBuildThisFileDirectory)eng/Common.props" />
  <Import Project="eng/$(Missing).props" />
  <Import Project="$(MSBuildThisFileDirectory)eng/NotRead.props" />
</Project>"#;
        let common = r#"<Project>
  <PropertyGroup>
    <ProjectType Condition="'$(ProjectType)' == ''">Library</ProjectType>
    <Company>Acme</Company>
    <PackageId>$(Company).$(MSBuildProjectName)</PackageId>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="MinVer" Version="5.0.0" PrivateAssets="all" />
    <PackageReference Include="Removed.Pkg" Version="1.0" />
  </ItemGroup>
</Project>"#;
        let targets = r#"<Project>
  <Import Project="$(MSBuildThisFileDirectory)eng/$(ProjectType).targets" />
</Project>"#;
        let lib_targets = r#"<Project>
  <ItemGroup>
    <PackageReference Update="MinVer" Version="6.0.0" />
    <PackageReference Remove="Removed.Pkg" />
  </ItemGroup>
</Project>"#;
        let proj = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><ProjectType>Library</ProjectType></PropertyGroup>
</Project>"#;
        let o = run(&[
            file("Directory.Build.props", props),
            file("eng/Common.props", common),
            file("Directory.Build.targets", targets),
            file("eng/Library.targets", lib_targets),
            file("src/Core/Core.csproj", proj),
        ]);
        assert_eq!(pubs(&o), ["nuget:acme.core"]);
        assert_eq!(o.publications[0].confidence, Confidence::Inferred);
        let mv = one(&o, Ecosystem::Nuget, "MinVer", DepSource::Declared);
        assert_eq!(mv.constraint, Some(constraint("6.0.0", true)));
        assert_eq!(mv.scope, Scope::Build);
        assert!(dep(&o, Ecosystem::Nuget, "Removed.Pkg").is_empty());
        let msgs: Vec<&str> = o.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(msgs.iter().any(|m| m.contains("$(Missing)")), "{msgs:#?}");
        assert!(
            msgs.iter().any(|m| m.contains("NotRead.props")),
            "{msgs:#?}"
        );
    }

    /// dotnet/orleans' layout: `$(SourceRoot)` is set in the root
    /// `Directory.Build.props`; `test/` has its own `Directory.Build.*` that
    /// chain to the parent through the SDK's `_DirectoryBuild*File` names
    /// and `Path.Combine`; the root `Directory.Build.targets` adds analyzer
    /// references through `$(SourceRoot)`, only for projects that opt in
    /// with `<CodeGen>true</CodeGen>`.
    fn orleans_like() -> Vec<SourceFile> {
        const PARENT_PROPS: &str = r#"<Project>
  <PropertyGroup>
    <_ParentDirectoryBuildPropsPath Condition="'$(_DirectoryBuildPropsFile)' != ''">$([System.IO.Path]::Combine('..', '$(_DirectoryBuildPropsFile)'))</_ParentDirectoryBuildPropsPath>
  </PropertyGroup>
  <Import Project="$(_ParentDirectoryBuildPropsPath)" Condition="Exists('$(_ParentDirectoryBuildPropsPath)')"/>
</Project>"#;
        const PARENT_TARGETS: &str = r#"<Project>
  <PropertyGroup>
    <_ParentDirectoryBuildTargetsPath Condition="'$(_DirectoryBuildTargetsFile)' != ''">$([System.IO.Path]::Combine('..', '$(_DirectoryBuildTargetsFile)'))</_ParentDirectoryBuildTargetsPath>
  </PropertyGroup>
  <Import Project="$(_ParentDirectoryBuildTargetsPath)" Condition="Exists('$(_ParentDirectoryBuildTargetsPath)')"/>
</Project>"#;
        vec![
            file(
                "Directory.Build.props",
                r#"<Project>
  <PropertyGroup>
    <SourceRoot>$(MSBuildThisFileDirectory)</SourceRoot>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="$(SourceRoot)src/Abs/Abs.csproj" />
    <PackageReference Include="Late.Pkg" Condition="'$(CodeGen)' == 'true'" />
  </ItemGroup>
</Project>"#,
            ),
            file(
                "Directory.Build.targets",
                r#"<Project>
  <ItemGroup>
    <ProjectReference Include="$(SourceRoot)src/Gen/Gen.csproj" OutputItemType="Analyzer" Condition="'$(CodeGen)' == 'true'" />
  </ItemGroup>
</Project>"#,
            ),
            file("test/Directory.Build.props", PARENT_PROPS),
            file("test/Directory.Build.targets", PARENT_TARGETS),
            file("src/Abs/Abs.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"/>"),
            file("src/Gen/Gen.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"/>"),
            file(
                "src/Lib/Lib.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">
<PropertyGroup><CodeGen>true</CodeGen></PropertyGroup><ItemGroup>
  <ProjectReference Include=\"$(SourceRoot)src\\Abs\\Abs.csproj\" />
</ItemGroup></Project>",
            ),
            file(
                "test/Lib.Tests/Lib.Tests.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup>
  <ProjectReference Include=\"$(SourceRoot)src\\Lib\\Lib.csproj\" />
</ItemGroup></Project>",
            ),
            // A snippet tree that does not chain to the root: `$(SourceRoot)`
            // is not defined there, so its references stay unresolved.
            file(
                "docs/Directory.Build.props",
                "<Project><PropertyGroup><Nullable>enable</Nullable></PropertyGroup></Project>",
            ),
            file(
                "docs/snip/Snip.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><CodeGen>True</CodeGen></PropertyGroup><ItemGroup>
  <ProjectReference Include="$([System.IO.Path]::GetFullPath('$(MSBuildThisFileDirectory)..\..\'))src\Lib\Lib.csproj" />
  <ProjectReference Include="$(SourceRoot)src\Lib\Lib.csproj" />
  <ProjectReference Include="$([System.IO.Path]::GetFullPath('..\..\src\Lib\Lib.csproj'))" />
  <ProjectReference Include="$([System.IO.Path]::GetFullPath('$(MSBuildThisFileDirectory)..\..\..\'))src\Lib\Lib.csproj" />
  <ProjectReference Include="$([System.Environment]::GetEnvironmentVariable('ROOT'))src\Lib\Lib.csproj" />
  <ProjectReference Include="$([System.IO.Path]::GetFullPath('$(MSBuildThisFileDirectory)..\..\').Replace('x','y'))src\Lib\Lib.csproj" />
</ItemGroup></Project>"#,
            ),
        ]
    }

    /// Item conditions are decided only when every property they read is
    /// known: an undecided conditional assignment (a method of a value that a
    /// method gave) or an SDK default (`IsPackable`) keeps the item.
    #[test]
    fn msbuild_item_conditions_drop_only_definitely_false_items() {
        let o = run(&[
            file(
                "Directory.Build.props",
                r#"<Project>
  <PropertyGroup>
    <TestProject>false</TestProject>
    <TestProject Condition="$(MSBuildProjectName.ToLower().EndsWith('.test'))">true</TestProject>
    <Gen Condition="'$(Gen)' == ''">false</Gen>
  </PropertyGroup>
  <ItemGroup Condition="'$(TestProject)'=='true'">
    <PackageReference Include="NUnit" />
  </ItemGroup>
  <ItemGroup Condition="'$(IsPackable)' == 'true'">
    <PackageReference Include="SourceLink" />
  </ItemGroup>
  <ItemGroup Condition="'$(AssemblyName)' != 'App.Test'">
    <PackageReference Include="NotInTests" />
  </ItemGroup>
  <ItemGroup Condition=" '$(MSBuildProjectName)' != 'App.Test' AND '$(Configuration)' == 'Debug' ">
    <PackageReference Include="Analyzers" />
  </ItemGroup>
</Project>"#,
            ),
            file(
                "Directory.Build.targets",
                r#"<Project>
  <ItemGroup>
    <PackageReference Include="Gen.Pkg" Condition=" '$(Gen)' == 'true' " />
    <PackageReference Include="Multi" Condition="'$(TargetFramework)' == 'net8.0'" />
  </ItemGroup>
</Project>"#,
            ),
            file(
                "App/App.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><Gen>true</Gen></PropertyGroup></Project>",
            ),
            file(
                "App.Test/App.Test.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"/>",
            ),
        ]);
        let owners = |name: &str| -> Vec<String> {
            dep(&o, Ecosystem::Nuget, name)
                .into_iter()
                .map(|d| o.modules[d.module.0 as usize].name.clone().unwrap())
                .collect()
        };
        assert_eq!(owners("nunit"), ["App", "App.Test"]);
        assert_eq!(owners("sourcelink"), ["App", "App.Test"]);
        assert_eq!(owners("multi"), ["App", "App.Test"]);
        // `Gen` defaults to false and only App sets it.
        assert_eq!(owners("gen.pkg"), ["App"]);
        // `AssemblyName` defaults to the project name.
        assert_eq!(owners("notintests"), ["App"]);
        // `MSBuildProjectName` is known; `Configuration` is not.
        assert_eq!(owners("analyzers"), ["App"]);
    }

    #[test]
    fn msbuild_nested_directory_build_files_chain_to_the_parent() {
        let o = run(&orleans_like());
        let names: Vec<_> = o.modules.iter().map(|m| m.name.clone().unwrap()).collect();
        assert_eq!(names, ["Abs", "Gen", "Lib", "Lib.Tests", "Snip"]);
        let m = |name: &str| Resolution::InternalResolved {
            module: ModuleIdx(names.iter().position(|n| n == name).unwrap() as u32),
        };
        let owner = |d: &Dependency| names[d.module.0 as usize].as_str();

        // The project-file reference resolves whether the project's nearest
        // `Directory.Build.props` is the root one (src/Lib) or a nested one
        // that chains to it (test/Lib.Tests).
        let lib: Vec<_> = dep(&o, Ecosystem::Nuget, "Lib")
            .into_iter()
            .filter(|d| d.provenance.path == "test/Lib.Tests/Lib.Tests.csproj")
            .collect();
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].raw_name, "//src\\Lib\\Lib.csproj");
        assert_eq!((owner(lib[0]), &lib[0].target), ("Lib.Tests", &m("Lib")));
        let abs: Vec<_> = dep(&o, Ecosystem::Nuget, "Abs")
            .into_iter()
            .filter(|d| d.provenance.path == "src/Lib/Lib.csproj")
            .collect();
        assert_eq!(abs.len(), 1);
        assert_eq!(abs[0].target, m("Abs"));

        // Root props items and root targets items reach the same projects,
        // with `$(SourceRoot)` resolved on both paths.
        let by_file = |name: &str, path: &str| -> Vec<&str> {
            dep(&o, Ecosystem::Nuget, name)
                .into_iter()
                .filter(|d| d.provenance.path == path && owner(d) != "Snip")
                .map(|d| {
                    assert_eq!(d.target, m(name), "{d:#?}");
                    owner(d)
                })
                .collect()
        };
        // Abs itself and Gen itself are skipped: a project never references
        // itself.
        assert_eq!(
            by_file("Abs", "Directory.Build.props"),
            ["Gen", "Lib", "Lib.Tests"]
        );
        // The targets reference is conditional: only Lib (and Snip, below)
        // set `CodeGen`, and a property some file sets is empty where it is
        // not set, so Abs and Lib.Tests do not get it.
        assert_eq!(by_file("Gen", "Directory.Build.targets"), ["Lib"]);
        // MSBuild evaluates every property before any item: a root props
        // item sees `CodeGen` that the project body sets later.
        let late: Vec<&str> = dep(&o, Ecosystem::Nuget, "Late.Pkg")
            .into_iter()
            .map(owner)
            .collect();
        assert_eq!(late, ["Lib"]);
        // Snip reaches the root targets but not the root props, so
        // `$(SourceRoot)` is undefined there, as in MSBuild: unresolved.
        let snip_gen: Vec<_> = dep(&o, Ecosystem::Nuget, "Gen")
            .into_iter()
            .filter(|d| owner(d) == "Snip")
            .collect();
        assert_eq!(snip_gen.len(), 1);
        assert_eq!(snip_gen[0].raw_name, "$(SourceRoot)src/Gen/Gen.csproj");
        assert!(matches!(snip_gen[0].target, Resolution::Unresolved { .. }));
        let gen_scope = dep(&o, Ecosystem::Nuget, "Gen")
            .into_iter()
            .all(|d| d.scope >= Scope::Build);
        assert!(gen_scope);
        let msgs: Vec<&str> = o.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(
            msgs.iter().any(|m| m.contains("names the project itself")),
            "{msgs:#?}"
        );

        // docs/: no chain to the root, so only pure functions of the file's
        // own location resolve.
        let snip: Vec<_> = o
            .dependencies
            .iter()
            .filter(|d| d.provenance.path == "docs/snip/Snip.csproj")
            .collect();
        assert_eq!(snip.len(), 6);
        assert_eq!(
            snip[0].target,
            m("Lib"),
            "rooted GetFullPath: {:#?}",
            snip[0]
        );
        for d in &snip[1..] {
            assert_eq!(
                d.target,
                Resolution::Unresolved {
                    reason: "project reference outside the snapshot or computed".into()
                },
                "{d:#?}"
            );
            assert!(d.raw_name.contains("$("), "left raw: {d:#?}");
        }
    }

    #[test]
    fn msbuild_import_directory_build_targets_switch() {
        let mut files = orleans_like();
        files.push(file(
            "test/Off/Off.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><ImportDirectoryBuildTargets>false</ImportDirectoryBuildTargets></PropertyGroup>
</Project>"#,
        ));
        let o = run(&files);
        let names: Vec<_> = o.modules.iter().map(|m| m.name.clone().unwrap()).collect();
        let off = names.iter().position(|n| n == "Off").unwrap();
        let rows: Vec<_> = o
            .dependencies
            .iter()
            .filter(|d| d.module.0 as usize == off)
            .map(|d| (d.provenance.path.as_str(), d.coordinate.name.as_str()))
            .collect();
        // Props still chain to the root; targets are switched off.
        assert_eq!(rows, [("Directory.Build.props", "abs")]);
    }

    #[test]
    fn msbuild_pure_property_functions() {
        let mut props = HashMap::new();
        for (k, v) in [("dir", "/a/b/"), ("file", "X.props"), ("rel", "c")] {
            props.insert(
                k.to_string(),
                Prop {
                    value: v.into(),
                    file: None,
                    line: 0,
                    unresolved: false,
                    uncertain: false,
                    alts: Vec::new(),
                },
            );
        }
        let ev = |s: &str| interp(s, &props);
        let ok = |s: &str| (s.to_string(), true);
        assert_eq!(
            ev("$([System.IO.Path]::Combine('..', '$(File)'))"),
            ok("../X.props")
        );
        assert_eq!(
            ev("$([System.IO.Path]::Combine($(Dir), 'x', '/abs', 'y'))"),
            ok("/abs/y")
        );
        assert_eq!(
            ev("$([System.IO.Path]::GetFullPath('$(Dir)..\\c'))"),
            ok("/a/c")
        );
        assert_eq!(
            ev("$([MSBuild]::NormalizeDirectory('$(Dir)', '..', 'd'))"),
            ok("/a/d/")
        );
        assert_eq!(ev("$([MSBuild]::EnsureTrailingSlash('$(Rel)'))"), ok("c/"));
        // Computed or host-dependent: left raw, unresolved.
        for raw in [
            "$([System.IO.Path]::GetFullPath('$(Rel)'))",
            "$([System.IO.Path]::GetFullPath('$(Dir)..\\..\\..\\'))",
            "$([System.IO.Path]::Combine('$(Missing)', 'x'))",
            "$([System.IO.Path]::Combine($(Dir)x, 'y'))",
            "$([System.Environment]::GetEnvironmentVariable('HOME'))",
            "$([MSBuild]::GetDirectoryNameOfFileAbove('$(Dir)', 'x'))",
            "$([System.IO.Path]::Combine('a', 'b').Replace('a', 'c'))",
            "$([System.IO.Path]::Combine('a, 'b'))",
            "$(Dir.TrimEnd('/'))",
        ] {
            assert_eq!(ev(raw), (raw.to_string(), false), "{raw}");
        }
    }

    #[test]
    fn msbuild_import_cycles_and_depth() {
        let a = r#"<Project><Import Project="b.props" /></Project>"#;
        let b = r#"<Project><Import Project="a.props" /></Project>"#;
        let o = run(&[
            file("a.props", a),
            file("b.props", b),
            file(
                "Directory.Build.props",
                r#"<Project><Import Project="a.props" /></Project>"#,
            ),
            file("P.csproj", "<Project/>"),
        ]);
        assert_eq!(o.modules.len(), 1);
        let files: Vec<SourceFile> = (0..10)
            .map(|i| {
                file(
                    &format!("p{i}.props"),
                    &format!("<Project><Import Project=\"p{}.props\" /></Project>", i + 1),
                )
            })
            .chain([
                file(
                    "Directory.Build.props",
                    "<Project><Import Project=\"p0.props\" /></Project>",
                ),
                file("P.csproj", "<Project/>"),
            ])
            .collect();
        let tight = Limits {
            max_indirection: 3,
            ..Limits::DEFAULT
        };
        let o = run_with(&files, &tight);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    }

    #[test]
    fn fsproj_references_csproj() {
        let fs = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="FSharp.Core" Version="8.0.200" />
    <ProjectReference Include="../Core/Core.csproj" />
  </ItemGroup>
</Project>"#;
        let o = run(&[
            file("src/Core/Core.csproj", "<Project/>"),
            file("src/Intro.FSharp/Intro.FSharp.fsproj", fs),
        ]);
        assert_eq!(o.modules.len(), 2);
        assert!(o.modules.iter().all(|m| m.ecosystem == Ecosystem::Nuget));
        assert_eq!(pubs(&o), ["nuget:core", "nuget:intro.fsharp"]);
        let core = one(&o, Ecosystem::Nuget, "Core", DepSource::Declared);
        assert_eq!(core.module, ModuleIdx(1));
        assert_eq!(
            core.target,
            Resolution::InternalResolved {
                module: ModuleIdx(0)
            }
        );
        // The SDK adds the package too, and NuGet takes one of the two.
        let core = dep(&o, Ecosystem::Nuget, "FSharp.Core");
        let versions: Vec<_> = core.iter().map(|d| d.constraint.clone()).collect();
        assert_eq!(versions, [None, Some(constraint("8.0.200", false))]);
    }

    #[test]
    fn explicit_package_ids_set_the_repo_convention() {
        let named = |id: &str| {
            format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <Authors>Team</Authors>\n    <PackageId>{id}</PackageId>\n    <PackageLicenseExpression>MIT</PackageLicenseExpression>\n  </PropertyGroup>\n</Project>"
            )
        };
        let plain = "<Project Sdk=\"Microsoft.NET.Sdk\"/>";
        // jellyfin's shape: the shipped projects carry a PackageId and
        // metadata; the application libraries carry neither.
        let o = run(&[
            file(
                "MediaBrowser.Model/MediaBrowser.Model.csproj",
                &named("Jellyfin.Model"),
            ),
            file(
                "Jellyfin.Data/Jellyfin.Data.csproj",
                &named("Jellyfin.Data"),
            ),
            file("Jellyfin.Api/Jellyfin.Api.csproj", plain),
            file(
                "Jellyfin.Tool/Jellyfin.Tool.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><IsPackable>true</IsPackable></PropertyGroup></Project>",
            ),
            file(
                "Jellyfin.Meta/Jellyfin.Meta.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><Authors>Team</Authors></PropertyGroup></Project>",
            ),
        ]);
        assert_eq!(
            pubs(&o),
            [
                "nuget:jellyfin.model",
                "nuget:jellyfin.data",
                "nuget:jellyfin.tool",
                "nuget:jellyfin.meta"
            ]
        );
        assert!(
            o.diagnostics
                .iter()
                .any(|d| d.provenance.path == "Jellyfin.Api/Jellyfin.Api.csproj"
                    && d.message.ends_with("; no publication"))
        );
        // The module is still there, so references to it still resolve.
        assert!(
            o.modules
                .iter()
                .any(|m| m.name.as_deref() == Some("Jellyfin.Api"))
        );

        // Metadata inherited from Directory.Build.props reaches every
        // project, so nothing is dropped.
        let o = run(&[
            file(
                "Directory.Build.props",
                "<Project><PropertyGroup><Authors>Team</Authors></PropertyGroup></Project>",
            ),
            file("A/A.csproj", &named("Org.A")),
            file("B/B.csproj", plain),
        ]);
        assert_eq!(pubs(&o), ["nuget:org.a", "nuget:b"]);

        // An inherited PackageId is not a per-project convention.
        let o = run(&[
            file(
                "Directory.Build.props",
                "<Project><PropertyGroup><PackageId>Org.$(MSBuildProjectName)</PackageId></PropertyGroup></Project>",
            ),
            file("A/A.csproj", plain),
            file("B/B.csproj", plain),
        ]);
        assert_eq!(pubs(&o), ["nuget:org.a", "nuget:org.b"]);

        // No PackageId anywhere: inferred ids publish as before.
        let o = run(&[file("A/A.csproj", plain), file("B/B.csproj", plain)]);
        assert_eq!(pubs(&o), ["nuget:a", "nuget:b"]);
    }

    #[test]
    fn applications_fuzzers_and_tools_do_not_publish() {
        let exe = "<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup></Project>";
        let tool = "<Project><PropertyGroup><OutputType>Exe</OutputType><PackAsTool>true</PackAsTool></PropertyGroup></Project>";
        let o = run(&[
            file("src/Server/Server.csproj", exe),
            file("src/Tool/Tool.csproj", tool),
            file("fuzz/Api.Fuzz/Api.Fuzz.csproj", "<Project/>"),
            file("test/AotTestApp/AotTestApp.csproj", "<Project/>"),
        ]);
        assert_eq!(o.modules.len(), 4);
        assert_eq!(pubs(&o), ["nuget:tool"]);
    }

    /// A lockfile can give a project the name of its file, which is not that of
    /// its package.
    #[test]
    fn a_locked_project_is_known_by_the_name_of_its_file() {
        let project = |id: &str, uses: &str| {
            let uses = match uses.is_empty() {
                true => String::new(),
                false => format!("<ProjectReference Include=\"..\\{uses}\\{uses}.csproj\" />"),
            };
            format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><PackageId>{id}</PackageId></PropertyGroup><ItemGroup>{uses}</ItemGroup></Project>"
            )
        };
        for (near, deep) in [("near", "deep"), ("acme.near", "acme.deep")] {
            let lock = format!(
                "{{\"version\": 1, \"dependencies\": {{\"net8.0\": {{\n\"{near}\": {{\"type\": \"Project\"}},\n\"{deep}\": {{\"type\": \"Project\"}}\n}}}}}}"
            );
            let o = run(&[
                file("App/App.csproj", &project("Acme.App", "Near")),
                file("App/packages.lock.json", &lock),
                file("Near/Near.csproj", &project("Acme.Near", "Deep")),
                file("Deep/Deep.csproj", &project("Acme.Deep", "")),
            ]);
            let locked: Vec<_> = o
                .dependencies
                .iter()
                .filter(|d| d.source == DepSource::Locked)
                .map(|d| (d.coordinate.name.as_str(), &d.target))
                .collect();
            let of = |p: &str| {
                let at = o.modules.iter().position(|m| m.manifest_path == p);
                ModuleIdx(u32::try_from(at.unwrap()).unwrap())
            };
            // `Near` has the row of the project file.
            let module = of("Deep/Deep.csproj");
            let want = Resolution::InternalResolved { module };
            assert_eq!(locked, [("acme.deep", &want)], "{lock}");
        }
    }

    #[test]
    fn packages_config_and_lock_json() {
        let cfg = r#"<?xml version="1.0" encoding="utf-8"?>
<packages>
  <package id="Newtonsoft.Json" version="12.0.1" targetFramework="net472" />
  <package id="StyleCop.Analyzers" version="1.1.118" developmentDependency="true" />
</packages>"#;
        let lock = r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Serilog": { "type": "Direct", "requested": "[3.1.1, )", "resolved": "3.1.1" },
      "System.Memory": { "type": "Transitive", "resolved": "4.5.5" },
      "Other.Project": { "type": "Project" }
    },
    "net6.0": {
      "Serilog": { "type": "Direct", "requested": "[3.1.1, )", "resolved": "3.1.1" }
    }
  }
}"#;
        let o = run(&[
            file("Legacy/Legacy.csproj", "<Project ToolsVersion=\"15.0\" />"),
            file("Legacy/packages.config", cfg),
            file("App/packages.lock.json", lock),
        ]);
        assert_eq!(o.modules.len(), 2);
        let nj = one(&o, Ecosystem::Nuget, "Newtonsoft.Json", DepSource::Declared);
        assert_eq!(nj.module, ModuleIdx(0));
        assert_eq!(nj.constraint, Some(constraint("12.0.1", true)));
        assert_eq!(nj.provenance.line, Some(3));
        assert_eq!(
            one(
                &o,
                Ecosystem::Nuget,
                "StyleCop.Analyzers",
                DepSource::Declared
            )
            .scope,
            Scope::Dev
        );
        let s = one(&o, Ecosystem::Nuget, "serilog", DepSource::Locked);
        assert_eq!(s.locked_version.as_deref(), Some("3.1.1"));
        assert_eq!(s.module, ModuleIdx(1));
        assert_eq!(dep(&o, Ecosystem::Nuget, "System.Memory").len(), 1);
        let other = one(&o, Ecosystem::Nuget, "Other.Project", DepSource::Locked);
        assert_eq!(other.locked_version, None);
        assert!(matches!(other.target, Resolution::Unresolved { .. }));
        // Lock rows cite their `"<Id>": {` line under the first framework
        // (in key order) that pins that version.
        assert_eq!(s.provenance.line, Some(10));
        assert_eq!(
            dep(&o, Ecosystem::Nuget, "System.Memory")[0]
                .provenance
                .line,
            Some(6)
        );

        let o = run(&[file("X/packages.lock.json", "{ not json")]);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::ParseError));
    }

    #[test]
    fn caps_and_bad_input() {
        // Non-UTF-8.
        let mut bad = file("pyproject.toml", "");
        bad.bytes = b"[project]\nname = \"\xff\"\n".to_vec();
        let o = run(&[bad]);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::NotUtf8));

        // Deep nesting: TOML and XML.
        let deep_toml = format!(
            "[project]\ndependencies = {}{}\n",
            "[".repeat(200),
            "]".repeat(200)
        );
        let o = run(&[file("pyproject.toml", &deep_toml)]);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
        let deep_xml = format!(
            "<Project>{}{}</Project>",
            "<a>".repeat(200),
            "</a>".repeat(200)
        );
        let o = run(&[file("P.csproj", &deep_xml)]);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));

        // Facts per file.
        let reqs: String = (0..50).map(|i| format!("pkg{i}\n")).collect();
        let tight = Limits {
            max_facts_per_file: 10,
            ..Limits::DEFAULT
        };
        let o = run_with(&[file("requirements.txt", &reqs)], &tight);
        assert!(o.dependencies.len() <= 10);
        assert_eq!(
            o.diagnostics
                .iter()
                .filter(|d| d.code == DiagCode::CountCap)
                .count(),
            1
        );

        // Size cap re-checked in the parser.
        let tiny = Limits {
            max_manifest_bytes: 4,
            ..Limits::DEFAULT
        };
        let o = run_with(&[file("requirements.txt", "requests\n")], &tiny);
        assert!(o.diagnostics.iter().any(|d| d.code == DiagCode::SizeCap));
        assert!(o.dependencies.is_empty());
    }

    /// Every prefix of every fixture parses without panicking.
    #[test]
    fn no_panic_on_truncated_input() {
        let mut fixtures: Vec<SourceFile> = dotnet_fixture();
        fixtures.extend([
            file("pyproject.toml", "[project]\nname = \"x\"\ndependencies = [\"a>=1\", 'b']\n[tool.poetry.dependencies]\nc = { version = \"^1\" }\nml = \"\"\"\nx\"\"\"\nu = \"\\u00e9\"\n"),
            file("setup.cfg", "[metadata]\nname = n\n[options]\ninstall_requires =\n  a\n"),
            file("setup.py", "setup(name='é', install_requires=[\"a\", r'''b''', f\"{x}\"])\n"),
            file("requirements.txt", "-r other.txt\n-e ../x\nfoo[bar]>=1 ; python_version<'3' \\\n --hash=sha256:00\n"),
            file("uv.lock", "[[package]]\nname = \"a\"\nversion = \"1\"\nsource = { editable = \".\" }\ndependencies = [{ name = \"b\" }]\n"),
            file("P/packages.lock.json", "{\"dependencies\":{\"net8.0\":{\"A\":{\"type\":\"Direct\",\"resolved\":\"1.0\"}}}}"),
            file("Q/packages.config", "<packages><package id=\"A\" version=\"1\"/></packages>"),
        ]);
        for f in &fixtures {
            for n in 0..=f.bytes.len() {
                let mut g = f.clone();
                g.bytes.truncate(n);
                let _ = run(&[g]);
            }
        }
    }

    /// Run over T0's default branches:
    /// `LANTERNFISH_T0_MANIFEST=<data-dir>/manifests/T0.json
    ///  cargo test -p lanternfish-deps --release t0_counts -- --ignored --nocapture`.
    /// With `LANTERNFISH_T0_OUT=<file.json>` the summary is also written there.
    #[test]
    #[ignore = "needs LANTERNFISH_T0_MANIFEST and the T0 mirrors"]
    fn t0_counts() {
        use std::collections::BTreeMap;
        let Ok(path) = std::env::var("LANTERNFISH_T0_MANIFEST") else {
            eprintln!("LANTERNFISH_T0_MANIFEST not set; skipping");
            return;
        };
        let manifest = lanternfish_core::Manifest::load(&path).expect("manifest");
        let parser = PythonDotnetParser;
        let parsers: [&dyn EcosystemParser; 1] = [&parser];
        let mut per_eco: BTreeMap<String, [usize; 3]> = BTreeMap::new();
        let mut diags: BTreeMap<String, usize> = BTreeMap::new();
        let mut diag_list: Vec<String> = Vec::new();
        let mut resolutions: BTreeMap<String, usize> = BTreeMap::new();
        let mut sources: BTreeMap<String, usize> = BTreeMap::new();
        let mut files = 0usize;
        let mut publishers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut dependents: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
        let watch = [
            "nuget:newtonsoft.json",
            "nuget:polly",
            "nuget:npgsql",
            "pypi:requests",
            "pypi:flask",
        ];
        for repo in &manifest.repos {
            let Some(rf) = crate::default_ref(repo) else {
                continue;
            };
            let res =
                crate::extract_snapshot(repo, rf, &parsers, &Limits::DEFAULT).expect("extract");
            files += res.files_read.values().sum::<usize>();
            let o = &res.output;
            for m in &o.modules {
                per_eco.entry(m.ecosystem.to_string()).or_default()[0] += 1;
            }
            for p in &o.publications {
                per_eco
                    .entry(p.coordinate.ecosystem.to_string())
                    .or_default()[1] += 1;
                publishers
                    .entry(p.coordinate.to_string())
                    .or_default()
                    .push(format!(
                        "{} ({})",
                        repo.repo_id, o.modules[p.module.0 as usize].manifest_path
                    ));
            }
            for d in &o.dependencies {
                per_eco
                    .entry(d.coordinate.ecosystem.to_string())
                    .or_default()[2] += 1;
                let kind = match &d.target {
                    Resolution::Pending => "pending",
                    Resolution::InternalResolved { .. } => "internal-resolved",
                    Resolution::Unresolved { .. } => "unresolved",
                    _ => "other",
                };
                *resolutions
                    .entry(format!("{}:{kind}", d.coordinate.ecosystem))
                    .or_default() += 1;
                *sources
                    .entry(format!("{}:{:?}", d.coordinate.ecosystem, d.source))
                    .or_default() += 1;
                let c = d.coordinate.to_string();
                if watch.contains(&c.as_str()) {
                    dependents
                        .entry(c)
                        .or_default()
                        .entry(repo.repo_id.clone())
                        .or_default()
                        .push(format!("{:?}/{:?}", d.source, d.scope));
                }
            }
            for d in &o.diagnostics {
                *diags.entry(format!("{:?}", d.code)).or_default() += 1;
                diag_list.push(format!(
                    "{:?} {}: {}",
                    d.code,
                    d.provenance.cite(&res.snapshot),
                    d.message
                ));
            }
        }
        let watched: BTreeMap<&str, serde_json::Value> = watch
            .iter()
            .map(|w| {
                (
                    *w,
                    serde_json::json!({
                        "publishers": publishers.get(*w).cloned().unwrap_or_default(),
                        "dependents": dependents.get(*w).cloned().unwrap_or_default(),
                    }),
                )
            })
            .collect();
        let tests_publishing: Vec<&String> = publishers
            .keys()
            .filter(|k| k.ends_with(".tests") || k.ends_with(".test"))
            .collect();
        let summary = serde_json::json!({
            "files_read": files,
            "per_ecosystem_modules_publications_dependencies": per_eco,
            "diagnostics_by_code": diags,
            "diagnostics": diag_list,
            "resolutions": resolutions,
            "sources": sources,
            "watched": watched,
            "test_projects_publishing": tests_publishing,
            "publications": publishers,
        });
        let text = serde_json::to_string_pretty(&summary).expect("json");
        if let Ok(out) = std::env::var("LANTERNFISH_T0_OUT") {
            std::fs::write(&out, &text).expect("write summary");
        }
        println!("{text}");
    }

    /// `name scope line` of every row, and the messages of the notes that a
    /// dependency may have none.
    fn told(path: &str, text: &str) -> (Vec<String>, Vec<String>) {
        let out = run(&[file(path, text)]);
        let rows = out.dependencies.iter().map(|d| {
            let line = d.provenance.line.unwrap_or(0);
            format!("{} {:?} {line}", d.coordinate.name, d.scope).to_lowercase()
        });
        let notes = out.diagnostics.iter().filter(|d| {
            d.severity == Severity::Warn
                || d.message.starts_with(not_in_full::PREFIX)
                || d.message == DYNAMIC_DEPENDENCIES
                || d.message == "non-string requirement entry"
        });
        let notes = notes.map(|d| d.message.clone()).collect();
        (rows.collect(), notes)
    }

    #[test]
    fn a_dotnet_cli_tool_is_a_package() {
        let of = |items: &str| {
            let text = format!("<Project>\n<ItemGroup>{items}</ItemGroup></Project>");
            told("a.csproj", &text)
        };
        const TOOL: &str = "<DotNetCliToolReference Include=\"X\" Version=\"1.0\"/>";
        assert_eq!(of(TOOL).0, ["x build 2"]);
        assert_eq!(
            of(&format!("{TOOL}<DotnetCliToolReference Remove=\"x\"/>")).0,
            [""; 0]
        );
        assert_eq!(
            of(&format!("{TOOL}<PackageReference Remove=\"x\"/>")).0,
            ["x build 2"]
        );
        let out = run(&[file(
            "a.csproj",
            &format!(
                "<Project><ItemGroup>{TOOL}\n<PackageReference Include=\"X\" Version=\"3.0\"/><DotNetCliToolReference Update=\"x\" Version=\"2.0\"/></ItemGroup></Project>"
            ),
        )]);
        let versions = out.dependencies.iter().map(|d| {
            let c = d.constraint.as_ref().map_or("", |c| c.raw.as_str());
            (d.scope, c)
        });
        assert_eq!(
            versions.collect::<Vec<_>>(),
            [(Scope::Compile, "3.0"), (Scope::Build, "2.0")]
        );
    }

    /// The items of a target are made when it runs.
    #[test]
    fn a_package_in_a_target_is_noted() {
        for (body, want) in [
            ("<PackageReference Include=\"X\" Version=\"1\"/>", true),
            ("<PackageDownload Include=\"X\" Version=\"[1]\"/>", true),
            (
                "<DotNetCliToolReference Include=\"X\" Version=\"1\"/>",
                true,
            ),
            ("<ProjectReference Include=\"x.csproj\"/>", true),
            ("<PackageReference Remove=\"X\"/>", false),
            ("<PackageVersion Include=\"X\" Version=\"1\"/>", false),
            ("<Compile Include=\"x.cs\"/>", false),
        ] {
            let text = format!(
                "<Project><Target Name=\"T\"><ItemGroup>{body}</ItemGroup></Target></Project>"
            );
            assert_eq!(!told("a.csproj", &text).1.is_empty(), want, "{body}");
        }
    }

    /// The tables of the tools that take their dependencies from
    /// `pyproject.toml`.
    #[test]
    fn the_tables_of_python_tools_are_read() {
        for (text, want) in [
            (
                "[tool.pdm.dev-dependencies]\ntest = [\"a>=1\"]\nlint = [\"b\"]",
                "a test 2, b dev 3",
            ),
            (
                "[tool.pdm.dev-dependencies]\nx = [\"-e file:///${PROJECT_ROOT}/sub#egg=c\"]",
                "c dev 2",
            ),
            (
                "[tool.pdm]\nplugins = [\"a\", \"-e file:///${PROJECT_ROOT}\"]",
                "a build 2",
            ),
            (
                "[tool.hatch.envs.default]\ndependencies = [\"a\"]\nextra-dependencies = [\"b\"]",
                "a dev 2, b dev 3",
            ),
            ("[tool.hatch.envs.test]\ndependencies = [\"a\"]", "a test 2"),
            (
                "[tool.hatch.envs.test.overrides]\nmatrix.x.dependencies = [\"a\", {value = \"b\", if = [\"1\"]}]\nplatform.linux.set-extra-dependencies = [\"c\"]\nenv.CI.scripts = [\"d\"]",
                "a test 2, b test 2, c test 3",
            ),
            ("[tool.hatch.env]\nrequires = [\"a\"]", "a build 2"),
            ("[tool.hatch.build]\ndependencies = [\"a\"]", "a build 2"),
            (
                "[tool.hatch.build.hooks.custom]\ndependencies = [\"a\"]",
                "a build 2",
            ),
            (
                "[tool.hatch.build.targets.wheel]\ndependencies = [\"a\"]",
                "a build 2",
            ),
            (
                "[tool.hatch.build.targets.wheel.hooks.x]\ndependencies = [\"a\"]",
                "a build 2",
            ),
            ("[tool.poetry.requires-plugins]\na = \">=1\"", "a build 2"),
            (
                "[tool.uv.extra-build-dependencies]\np = [\"a\", {requirement = \"b\", match-runtime = true}]",
                "a build 2, b build 2",
            ),
            ("[tool.rye]\ndev-dependencies = [\"a\"]", "a dev 2"),
            (
                "[tool.pixi.pypi-dependencies]\nme = {path = \".\", editable = true}\na = \"*\"\n[tool.pixi.feature.f.pypi-dependencies]\nb = \">=1\"\n[tool.pixi.target.linux.pypi-dependencies]\nc = \"*\"\n[tool.pixi.feature.f.target.linux.pypi-dependencies]\nd = \"*\"",
                "a compile 3, c compile 7, b dev 5, d dev 9",
            ),
        ] {
            let (rows, notes) = told("pyproject.toml", text);
            assert_eq!(
                (rows.join(", "), notes),
                (want.to_string(), vec![]),
                "{text}"
            );
        }
    }

    /// What narrows a version, or describes a package, declares none.
    #[test]
    fn a_table_that_only_constrains_is_not_noted() {
        for text in [
            "[tool.uv]\nconstraint-dependencies = [\"a\"]\noverride-dependencies = [\"a\"]\nbuild-constraint-dependencies = [\"a\"]\nexclude-dependencies = [\"a\"]",
            "[tool.uv.sources]\na = {path = \"../a\"}",
            "[tool.pdm.resolution.overrides]\na = \"1\"",
            "[tool.poetry.build-constraints.a]\nb = \"1\"",
            "[tool.poetry.extras]\nx = [\"a\"]",
            "[tool.tox]\nenv_list = [\"py\"]\n[tool.tox.env.py]\ndeps = []",
            "[tool.hatch.envs.test]\nfeatures = [\"x\"]\ndependency-groups = [\"y\"]",
        ] {
            assert_eq!(told("pyproject.toml", text), (vec![], vec![]), "{text}");
        }
    }

    #[test]
    fn what_a_tox_section_installs_is_noted() {
        for (path, text) in [
            ("pyproject.toml", "[tool.tox.env.py]\ndeps = [\"a\"]"),
            ("pyproject.toml", "[tool.tox.env_run_base]\ndeps = [\"a\"]"),
            ("pyproject.toml", "[tool.tox]\nrequires = [\"a\"]"),
            (
                "pyproject.toml",
                "[tool.tox]\nlegacy_tox_ini = \"\"\"\n[testenv]\ndeps = a\n\"\"\"",
            ),
            ("setup.cfg", "[testenv]\ndeps =\n    a\n"),
            ("setup.cfg", "[testenv:lint]\ndeps = a\n"),
            ("setup.cfg", "[tox:tox]\nrequires = a\n"),
        ] {
            assert_eq!(told(path, text).1, [not_in_full::SECTION], "{text}");
        }
        let plain =
            "[tox:tox]\nenvlist = py\n[testenv]\ndeps =\ncommands = x\n[flake8]\ndeps = a\n";
        assert_eq!(told("setup.cfg", plain), (vec![], vec![]));
    }

    #[test]
    fn the_extras_of_a_setup_cfg_are_read() {
        for section in ["options.extras_require", "extras"] {
            let text = format!("[{section}]\nx =\n    a>=1\n    b\n");
            let want = vec!["a optional 3".to_string(), "b optional 4".into()];
            assert_eq!(told("setup.cfg", &text), (want, vec![]), "{section}");
        }
    }

    /// Each entry of a group is a requirement, or the name of a group.
    #[test]
    fn a_group_entry_that_is_not_read_is_noted() {
        for (groups, rows, noted) in [
            (
                "a = [\"x\", {include-group = \"b\"}]\nb = [\"y\"]",
                2,
                false,
            ),
            ("a = [{other = \"b\"}]", 0, true),
            ("a = [1]", 0, true),
            ("a = \"x\"", 0, true),
            ("a = [{include-group = \"gone\"}]", 0, true),
        ] {
            let text = format!("[dependency-groups]\n{groups}");
            let (r, n) = told("pyproject.toml", &text);
            assert_eq!(
                (r.len(), !n.is_empty()),
                (rows, noted),
                "{groups}: {r:?} {n:?}"
            );
        }
    }

    /// What `dynamic` leaves open: the dependencies, the extras, and one
    /// extra of several.
    #[test]
    fn dynamic_extras_and_a_computed_group_are_noted() {
        const REQS: (&str, &str) = ("requirements.txt", "x\n");
        for (dynamic, table, want) in [
            ("\"version\"", "", false),
            ("\"dependencies\"", "", true),
            ("\"optional-dependencies\"", "", true),
            (
                "\"dependencies\"",
                "dependencies = {file = \"requirements.txt\"}",
                false,
            ),
            (
                "\"dependencies\"",
                "dependencies = {file = [\"gone.txt\"]}",
                true,
            ),
            ("\"dependencies\"", "dependencies = {file = []}", true),
            (
                "\"dependencies\"",
                "optional-dependencies.a = {file = \"requirements.txt\"}",
                true,
            ),
            (
                "\"optional-dependencies\"",
                "dependencies = {file = \"requirements.txt\"}",
                true,
            ),
            (
                "\"optional-dependencies\"",
                "optional-dependencies.a = {file = \"requirements.txt\"}",
                false,
            ),
            (
                "\"optional-dependencies\"",
                "optional-dependencies.a = {file = \"requirements.txt\"}\noptional-dependencies.b = {file = \"gone.txt\"}",
                true,
            ),
            (
                "\"optional-dependencies\"",
                "optional-dependencies.a = {file = \"requirements.txt\"}\noptional-dependencies.b = {attr = \"m.b\"}",
                true,
            ),
        ] {
            let text = format!(
                "[build-system]\nrequires = []\nbuild-backend = \"setuptools.build_meta\"\n[project]\nname = \"p\"\ndynamic = [{dynamic}]\n[tool.setuptools.dynamic]\n{table}\n"
            );
            let out = run(&[file("pyproject.toml", &text), file(REQS.0, REQS.1)]);
            let noted = out
                .diagnostics
                .iter()
                .any(|d| d.message == DYNAMIC_DEPENDENCIES);
            assert_eq!(noted, want, "{dynamic} {table}");
        }
    }

    /// A `[project]` table settles the dependencies and the extras that it
    /// does not call dynamic, each on its own.
    #[test]
    fn a_project_table_settles_the_arguments_of_a_setup_py() {
        const EXTRAS: &str = "extras_require=E";
        const DEPS: &str = "install_requires=D";
        const ALL: &str = "**kw";
        for (dynamic, open) in [
            ("", &[][..]),
            ("dynamic = [\"optional-dependencies\"]", &[EXTRAS, ALL]),
            ("dynamic = [\"dependencies\"]", &[DEPS, ALL]),
            (
                "dynamic = [\"dependencies\", \"optional-dependencies\"]",
                &[EXTRAS, DEPS, ALL],
            ),
            ("dynamic = [1]", &[EXTRAS, DEPS, ALL]),
        ] {
            for args in [EXTRAS, DEPS, ALL] {
                let out = run(&[
                    file(
                        "pyproject.toml",
                        &format!("[project]\nname = \"p\"\n{dynamic}\n"),
                    ),
                    file("setup.py", &format!("setup({args})\n")),
                ]);
                let noted = out
                    .diagnostics
                    .iter()
                    .any(|d| d.provenance.path == "setup.py");
                assert_eq!(noted, open.contains(&args), "{dynamic}: {args}");
            }
        }
    }

    /// pip reads every option of a line.
    #[test]
    fn a_second_option_of_a_requirements_line_is_noted() {
        for (line, want) in [
            ("--pre -r other.txt", true),
            ("--no-index --requirement=other.txt", true),
            ("-i https://h.invalid/simple -e ./x", true),
            ("--index-url https://h.invalid/a-r/simple --pre", false),
            ("--no-binary :all:", false),
        ] {
            assert_eq!(!told("requirements.txt", line).1.is_empty(), want, "{line}");
        }
    }

    /// Who says what a `dynamic` project depends on: a file of its own, a
    /// setup.py or setup.cfg beside it, or the tables of Poetry.
    #[test]
    fn a_dynamic_project_is_noted_unless_something_read_declares() {
        let noted = |backend: &str, table: &str, beside: &[(&str, &str)]| {
            let text = format!(
                "[build-system]\nrequires = []\nbuild-backend = \"{backend}\"\n[project]\nname = \"p\"\ndynamic = [\"dependencies\"]\n{table}\n"
            );
            let mut files = vec![file("s/pyproject.toml", &text)];
            files.extend(beside.iter().map(|(p, t)| file(p, t)));
            let out = run(&files);
            out.diagnostics
                .iter()
                .any(|d| d.message == DYNAMIC_DEPENDENCIES)
        };
        const SETUP: &str = "setuptools.build_meta";
        const OTHER: &str = "hatchling.build";
        const REQS: &str =
            "[tool.setuptools.dynamic]\ndependencies = {file = \"../requirements.txt\"}";
        assert!(noted(SETUP, "", &[]));
        assert!(!noted(SETUP, "", &[("s/setup.cfg", "[flake8]\nx = 1\n")]));
        assert!(!noted(SETUP, "", &[("s/setup.py", "setup()\n")]));
        // Another backend reads neither, so one that names no requirement
        // does not settle it.
        assert!(noted(OTHER, "", &[("s/setup.cfg", "[flake8]\nx = 1\n")]));
        assert!(noted(OTHER, "", &[("s/setup.py", "setup()\n")]));
        for cfg in [
            "[options]\ninstall_requires = a\n",
            "[options.extras_require]\nx = a\n",
        ] {
            assert!(!noted(OTHER, "", &[("s/setup.cfg", cfg)]), "{cfg}");
        }
        assert!(!noted(OTHER, "[tool.poetry.dependencies]\na = \"1\"", &[]));
        // The rows of that file are of the module of its own folder.
        assert!(noted(SETUP, REQS, &[("requirements.txt", "a\n")]));
    }

    /// A conditional import may be missing; one of a kind that is not read
    /// may be there.
    #[test]
    fn a_conditional_import_of_another_kind_is_noted() {
        for (path, want) in [
            ("gone.proj", true),
            ("gone.props", false),
            ("gone.TARGETS", false),
        ] {
            let text = format!(
                "<Project><Import Project=\"{path}\" Condition=\"'$(X)' == ''\"/></Project>"
            );
            assert_eq!(!told("a.csproj", &text).1.is_empty(), want, "{path}");
        }
    }

    /// The version of an SDK is in its name or beside it.
    #[test]
    fn an_sdk_element_keeps_its_version() {
        for sdk in [
            "<Sdk Name=\"Microsoft.NET.Sdk\" Version=\"1.2.3\"/>",
            "<Import Project=\"Sdk.props\" Sdk=\"Microsoft.NET.Sdk\" Version=\"1.2.3\"/>",
            "<Import Project=\"Sdk.props\" Sdk=\"Microsoft.NET.Sdk/1.2.3\"/>",
        ] {
            let out = run(&[file("a.csproj", &format!("<Project>{sdk}</Project>"))]);
            let versions = out
                .dependencies
                .iter()
                .map(|d| d.constraint.as_ref().unwrap());
            let versions: Vec<_> = versions.map(|c| c.raw.as_str()).collect();
            assert_eq!(versions, ["1.2.3"], "{sdk}");
        }
    }

    /// An id made of the names or the metadata of other items is no name.
    #[test]
    fn a_reference_to_other_items_is_noted() {
        for id in ["@(Others)", "%(Others.Identity)", "$(Other)"] {
            let text = format!(
                "<Project><ItemGroup><PackageReference Include=\"{id}\" Version=\"1\"/></ItemGroup></Project>"
            );
            let out = run(&[file("a.csproj", &text)]);
            assert!(out.dependencies.is_empty(), "{id}");
            let noted = |d: &Diagnostic| d.message.starts_with("package id ");
            assert!(out.diagnostics.iter().any(noted), "{id}");
        }
    }

    /// `name version` of every row of the project `path`, and the names that
    /// it may publish under.
    fn project(files: &[(&str, &str)], path: &str) -> (Vec<String>, Vec<String>) {
        let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        let out = run(&files);
        let at = out.modules.iter().position(|m| m.manifest_path == path);
        let own = |m: ModuleIdx| Some(m.0 as usize) == at;
        let rows = out.dependencies.iter().filter(|d| own(d.module));
        let rows = rows.map(|d| {
            let version = d.constraint.as_ref().map_or("-", |c| c.raw.as_str());
            format!("{} {version}", d.coordinate.name)
        });
        let published = out.publications.iter().filter(|p| own(p.module));
        let mut names: Vec<String> = published.map(|p| p.coordinate.name.clone()).collect();
        names.extend(out.diagnostics.iter().filter_map(|d| {
            let name = d.message.strip_prefix(computed_name::PREFIX)?;
            Some(format!("? {name}").to_lowercase())
        }));
        (rows.collect(), names)
    }

    /// An import whose condition is false sets nothing, and one that is not
    /// decided sets nothing for certain.
    #[test]
    fn an_import_counts_as_its_condition_says() {
        let other = "<Project><PropertyGroup><AssemblyName>Other</AssemblyName><V>2</V></PropertyGroup><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>";
        for (condition, names, rows) in [
            ("", vec!["other"], vec!["x 2", "y 1"]),
            (
                "'$(MSBuildProjectName)' == 'A'",
                vec!["other"],
                vec!["x 2", "y 1"],
            ),
            ("Exists('o.props')", vec!["other"], vec!["x 2", "y 1"]),
            (
                "'$(On)' == 'yes' and Exists('$(MSBuildThisFileDirectory)o.props')",
                vec!["other"],
                vec!["x 2", "y 1"],
            ),
            ("'$(On)' == 'no'", vec!["a"], vec!["x 1"]),
            (
                "'$(On)' == 'no' And Exists('o.props')",
                vec!["a"],
                vec!["x 1"],
            ),
            ("!Exists('o.props')", vec!["a"], vec!["x 1"]),
            (
                "'$(TargetFramework)' == 'net8.0'",
                vec!["? a", "? other", "other"],
                vec!["x 1 || 2", "y 1"],
            ),
            (
                "Exists('gone.props')",
                vec!["? a", "? other", "other"],
                vec!["x 1 || 2", "y 1"],
            ),
        ] {
            let import = |c: &str| match c {
                "" => "<Import Project=\"o.props\"/>".to_string(),
                c => format!("<Import Project=\"o.props\" Condition=\"{c}\"/>"),
            };
            let group = |c: &str| {
                let c = if c.is_empty() { "true" } else { c };
                format!(
                    "<ImportGroup Condition=\"{c}\"><Import Project=\"o.props\"/></ImportGroup>"
                )
            };
            for import in [import(condition), group(condition)] {
                let text = format!(
                    "<Project><PropertyGroup><V>1</V><On>yes</On></PropertyGroup>{import}<ItemGroup><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup></Project>"
                );
                let (mut got, mut of) =
                    project(&[("A.csproj", &text), ("o.props", other)], "A.csproj");
                got.sort();
                of.sort();
                assert_eq!(
                    (of.join(", "), got),
                    (
                        names.join(", "),
                        rows.iter().map(|r| (*r).to_string()).collect::<Vec<_>>()
                    ),
                    "{text}"
                );
            }
        }
    }

    /// A value under a condition counts as the condition says, wherever the
    /// condition stands.
    #[test]
    fn a_version_under_a_condition_is_one_of_several() {
        let x = |v: &str| format!("<PackageReference Include=\"X\" Version=\"{v}\"/>");
        let items = |i: &str| format!("<ItemGroup>{i}</ItemGroup>");
        let props = |p: &str| format!("<PropertyGroup>{p}</PropertyGroup>");
        const OPEN: &str = "'$(TargetFramework)' == 'net8.0'";
        const YES: &str = "'$(MSBuildProjectName)' == 'A'";
        const NO: &str = "'$(MSBuildProjectName)' == 'B'";
        for (condition, set, meta, one) in [
            (YES, "x 2", "x 2", "x 2"),
            (NO, "x 1", "x 1", "x -"),
            (OPEN, "x 1 || 2", "x 1 || 2", "x 2"),
        ] {
            let c = format!("Condition=\"{condition}\"");
            let v = props("<V>1</V>");
            for (body, want) in [
                (
                    format!(
                        "{v}{}{}",
                        props(&format!("<V {c}>2</V>")),
                        items(&x("$(V)"))
                    ),
                    set,
                ),
                (
                    format!(
                        "{v}<PropertyGroup {c}><V>2</V></PropertyGroup>{}",
                        items(&x("$(V)"))
                    ),
                    set,
                ),
                // Every property is known before the first item.
                (
                    format!(
                        "{v}{}{}",
                        items(&x("$(V)")),
                        props(&format!("<V {c}>2</V>"))
                    ),
                    set,
                ),
                (
                    format!(
                        "{v}<Choose><When {c}>{}</When></Choose>{}",
                        props("<V>2</V>"),
                        items(&x("$(V)"))
                    ),
                    set,
                ),
                (
                    format!(
                        "<Choose><When {c}>{}</When><Otherwise>{v}</Otherwise></Choose>{}",
                        props("<V>2</V>"),
                        items(&x("$(V)"))
                    ),
                    if condition == OPEN { "x 2 || 1" } else { set },
                ),
                (
                    items(&format!(
                        "{}<PackageReference Update=\"X\" Version=\"2\" {c}/>",
                        x("1")
                    )),
                    meta,
                ),
                (
                    items(&format!(
                        "<PackageReference Include=\"X\"><Version>1</Version><Version {c}>2</Version></PackageReference>"
                    )),
                    meta,
                ),
                (
                    items(&format!(
                        "<PackageReference Include=\"X\"/><PackageVersion Include=\"X\" Version=\"1\"/><PackageVersion Update=\"X\" Version=\"2\" {c}/>"
                    )),
                    meta,
                ),
                (
                    items(&format!(
                        "{}<PackageReference Update=\"X\" VersionOverride=\"2\" {c}/>",
                        x("1")
                    )) + &props(
                        "<ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally>",
                    ),
                    meta,
                ),
                (
                    items(&format!(
                        "<PackageReference Include=\"X\"/><PackageVersion Include=\"X\" Version=\"2\" {c}/>"
                    )),
                    one,
                ),
            ] {
                let text = format!("<Project>{body}</Project>");
                let files = [
                    ("A.csproj", text.as_str()),
                    ("Directory.Packages.props", "<Project/>"),
                ];
                assert_eq!(project(&files, "A.csproj").0, [want], "{text}");
            }
        }
    }

    /// The id of a package that a property under a condition is a part of.
    #[test]
    fn an_id_with_a_value_under_a_condition_is_each_of_them() {
        let text = "<Project><PropertyGroup><P>One</P><P Condition=\"'$(Configuration)' == 'x'\">Two</P><PackageId>$(P).Lib</PackageId></PropertyGroup><ItemGroup><PackageReference Include=\"$(P).Core\" Version=\"1\"/></ItemGroup></Project>";
        let (rows, names) = project(&[("A.csproj", text)], "A.csproj");
        assert_eq!(rows, ["one.core 1", "two.core 1"]);
        assert!(names.contains(&"? two.lib".to_string()), "{names:?}");
        assert!(names.contains(&"? one.lib".to_string()), "{names:?}");
    }

    /// A project that is packed or not by a condition that is not decided may
    /// publish its package.
    #[test]
    fn a_project_that_may_be_packed_is_noted() {
        for (condition, want) in [
            ("'$(MSBuildProjectName)' == 'A'", vec![]),
            ("'$(MSBuildProjectName)' == 'B'", vec!["a"]),
            ("'$(IsPackable)' == ''", vec![]),
            ("'$(Configuration)' == 'Debug'", vec!["? a"]),
        ] {
            let text = format!(
                "<Project><PropertyGroup><IsPackable Condition=\"{condition}\">false</IsPackable></PropertyGroup></Project>"
            );
            assert_eq!(
                project(&[("A.csproj", &text)], "A.csproj").1,
                want,
                "{text}"
            );
        }
    }

    /// The packages of the project `path`, sorted, each with its version. `?`
    /// stands behind a row that a note says is not certain.
    fn marked(files: &[(&str, &str)], path: &str) -> Vec<String> {
        let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        let out = run(&files);
        let at = out.modules.iter().position(|m| m.manifest_path == path);
        let rows = out
            .dependencies
            .iter()
            .filter(|d| Some(d.module.0 as usize) == at);
        let mut all: Vec<String> = rows
            .map(|d| {
                let c = d.constraint.as_ref();
                let noted = out.diagnostics.iter().any(|n| {
                    n.provenance == d.provenance
                        && n.message.contains("needs evaluation")
                        // Those of the SDK have no line of their own.
                        && (d.provenance.line.is_some() || n.message.contains(&d.raw_name))
                });
                assert!(
                    c.is_none_or(|c| c.parsed != noted),
                    "{d:?} {:?}",
                    out.diagnostics
                );
                format!(
                    "{} {}{}",
                    d.coordinate.name,
                    c.map_or("-", |c| c.raw.as_str()),
                    if noted { " ?" } else { "" }
                )
            })
            .collect();
        all.sort();
        all
    }

    /// One SDK project beside a `Directory.Packages.props`, if there is one.
    fn sdk_rows(body: &str, central: &str) -> Vec<String> {
        let app = format!("<Project Sdk=\"Microsoft.NET.Sdk\">{body}</Project>");
        let props = format!(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>{central}</Project>"
        );
        let mut files = vec![("A.csproj", app.as_str())];
        if !central.is_empty() {
            files.push(("Directory.Packages.props", &props));
        }
        marked(&files, "A.csproj")
    }

    const TFM: &str = "Condition=\"'$(TargetFramework)' == 'net8.0'\"";

    /// `GetPathOfFileAbove` and `GetDirectoryNameOfFileAbove` are followed, so
    /// what the files do not set is known to be empty.
    #[test]
    fn an_import_of_a_file_above_is_followed() {
        const ON: &str = "<Project><PropertyGroup><On>yes</On><V>1</V></PropertyGroup></Project>";
        let body = "<ItemGroup Condition=\"'$(On)' == 'yes'\"><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup>";
        for (import, rows) in [
            // The root has `up.props`, and so has the folder of the project.
            ("$([MSBuild]::GetPathOfFileAbove('up.props'))", vec!["x 2"]),
            (
                "$([MSBuild]::GetPathOfFileAbove('up.props', '$(MSBuildThisFileDirectory)../'))",
                vec!["x 1"],
            ),
            (
                "$([MSBuild]::GetPathOfFileAbove('$(Name)', '$(MSBuildThisFileDirectory)..\\'))",
                vec!["x 1"],
            ),
            (
                "$([MSBuild]::GetPathOfFileAbove(up.props, $(MSBuildThisFileDirectory)..))",
                vec!["x 1"],
            ),
            (
                "$([MSBuild]::GetDirectoryNameOfFileAbove('$(MSBuildThisFileDirectory)..', 'up.props'))\\up.props",
                vec!["x 1"],
            ),
            ("$([MSBuild]::GetPathOfFileAbove('none.props'))", vec![]),
            (
                "$([MSBuild]::GetPathOfFileAbove('up.props', '$(MSBuildThisFileDirectory)../../..'))",
                vec![],
            ),
            // A kind of file that is not looked at may be there.
            (
                "$([MSBuild]::GetPathOfFileAbove('up.tasks'))",
                vec!["x $(V) ?"],
            ),
            (
                "$([MSBuild]::GetPathOfFileAbove('$(Unset).props'))",
                vec!["x $(V) ?"],
            ),
            (
                "$([MSBuild]::GetPathOfFileAbove('a/up.props'))",
                vec!["x $(V) ?"],
            ),
        ] {
            let text = format!(
                "<Project><PropertyGroup><Name>up.props</Name></PropertyGroup><Import Project=\"{import}\"/>{body}</Project>"
            );
            let files = [
                ("a/A.csproj", text.as_str()),
                ("up.props", ON),
                ("a/up.props", &ON.replace("<V>1", "<V>2")),
            ];
            assert_eq!(marked(&files, "a/A.csproj"), rows, "{import}");
        }
        // A `Directory.Build.props` that finds the next one by its own name.
        let next = "<Project><Import Project=\"$([MSBuild]::GetPathOfFileAbove('$(MSBuildThisFile)', '$(MSBuildThisFileDirectory)../'))\"/></Project>";
        let files = [
            ("a/b/A.csproj", &*format!("<Project>{body}</Project>")),
            ("a/Directory.Build.props", next),
            ("Directory.Build.props", ON),
        ];
        assert_eq!(marked(&files, "a/b/A.csproj"), ["x 1"]);
    }

    /// The path that the repository gives for the files that the toolset
    /// imports.
    #[test]
    fn the_places_of_the_shared_files_can_be_set() {
        let props = |p: &str| format!("<Project><PropertyGroup>{p}</PropertyGroup></Project>");
        let central = |v: &str| {
            format!(
                "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageVersion Include=\"X\" Version=\"{v}\"/></ItemGroup></Project>"
            )
        };
        let app = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\"/></ItemGroup></Project>";
        const EXTRA: &str = "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>";
        let dir = "$(MSBuildThisFileDirectory)eng/";
        for (set, rows) in [
            (String::new(), vec!["x 1"]),
            (
                format!("<DirectoryPackagesPropsPath>{dir}p.props</DirectoryPackagesPropsPath>"),
                vec!["x 2"],
            ),
            (
                format!(
                    "<DirectoryPackagesPropsPath {TFM}>{dir}p.props</DirectoryPackagesPropsPath>"
                ),
                vec!["x 2 || 1 ?"],
            ),
            (
                format!("<DirectoryBuildTargetsPath>{dir}t.targets</DirectoryBuildTargetsPath>"),
                vec!["x 1", "y 1"],
            ),
        ] {
            let above = props(&set);
            let files = [
                ("A.csproj", app),
                ("Directory.Build.props", above.as_str()),
                ("Directory.Packages.props", &central("1")),
                ("eng/p.props", &central("2")),
                ("eng/t.targets", EXTRA),
            ];
            assert_eq!(marked(&files, "A.csproj"), rows, "{set}");
        }
        let above =
            props("<DirectoryPackagesPropsPath>$(Gone)p.props</DirectoryPackagesPropsPath>");
        let (_, notes) = told("Directory.Build.props", &above);
        assert!(notes.is_empty());
        let out = run(&[file("A.csproj", app), file("Directory.Build.props", &above)]);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.provenance.path == "Directory.Build.props"
                    && d.message.starts_with("import \"$(Gone)p.props\"")),
            "{:?}",
            out.diagnostics
        );
    }

    /// Names that the toolset gives a default have none before it does.
    #[test]
    fn a_name_of_the_toolset_is_empty_until_it_is_set() {
        let row = |n: &str, c: &str| format!("<{n} Condition=\"{c}\">yes</{n}>");
        let ask = |p: &str| {
            [
                row(&format!("{p}A"), "'$(AssemblyName)' == ''"),
                row(&format!("{p}R"), "'$(RootNamespace)' == ''"),
                row(&format!("{p}T"), "'$(TargetName)' == ''"),
            ]
            .concat()
        };
        let items: String = ["P", "B", "E"]
            .iter()
            .flat_map(|p| ["A", "R", "T"].map(|n| format!("{p}{n}")))
            .map(|n| {
                format!("<PackageReference Include=\"{n}\" Version=\"1\" Condition=\"'$({n})' == 'yes'\"/>")
            })
            .chain([String::from(
                "<PackageReference Include=\"End\" Version=\"1\" Condition=\"'$(AssemblyName)' == 'A' And '$(TargetName)' == 'A'\"/>"
            )])
            .collect();
        for (root, rows) in [
            // What MSBuild gives for an SDK project and for an older one.
            (
                "<Project Sdk=\"Microsoft.NET.Sdk\">",
                vec!["bt 1", "end 1", "pa 1", "pr 1", "pt 1"],
            ),
            (
                "<Project>",
                vec![
                    "ba 1", "br 1", "bt 1", "end 1", "er 1", "pa 1", "pr 1", "pt 1",
                ],
            ),
        ] {
            let app = format!(
                "{root}<PropertyGroup>{}</PropertyGroup><ItemGroup>{items}</ItemGroup></Project>",
                ask("B")
            );
            let of = |p: &str| {
                format!(
                    "<Project><PropertyGroup>{}</PropertyGroup></Project>",
                    ask(p)
                )
            };
            let files = [
                ("A.csproj", app.as_str()),
                ("Directory.Build.props", &of("P")),
                ("Directory.Build.targets", &of("E")),
            ];
            assert_eq!(marked(&files, "A.csproj"), rows, "{root}");
        }
        // The name of the package hangs on it.
        let above = "<Project><PropertyGroup Condition=\"'$(AssemblyName)'==''\"><AssemblyName>Org.$(MSBuildProjectName)</AssemblyName></PropertyGroup></Project>";
        let files = [
            ("A.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"/>"),
            ("Directory.Build.props", above),
        ];
        assert_eq!(project(&files, "A.csproj").1, ["org.a"]);
    }

    /// What no file sets is empty, but not when the SDK has a default for it.
    #[test]
    fn a_default_of_the_sdk_is_not_an_empty_value() {
        let other = "<Project><PropertyGroup><Mine>true</Mine><Deterministic>false</Deterministic></PropertyGroup></Project>";
        for (condition, want) in [
            ("'$(Mine)' == ''", vec!["x 1"]),
            ("'$(Mine)' != ''", vec![]),
            ("'$(Deterministic)' == ''", vec!["x 1 ?"]),
            ("'$(Deterministic)' == 'true'", vec!["x 1 ?"]),
        ] {
            let app = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\" Version=\"1\" Condition=\"{condition}\"/></ItemGroup></Project>"
            );
            let files = [("A.csproj", app.as_str()), ("b/o.props", other)];
            assert_eq!(marked(&files, "A.csproj"), want, "{condition}");
        }
    }

    /// An `Update` of every package counts for the version that is used.
    #[test]
    fn an_override_for_all_packages_leaves_the_version_open() {
        const CENTRAL: &str =
            "<ItemGroup><PackageVersion Include=\"X\" Version=\"1\"/></ItemGroup>";
        for (own, want) in [
            ("", "x 1 || ... ?"),
            ("VersionOverride=\"2\"", "x 2 || ... ?"),
        ] {
            let body = format!(
                "<ItemGroup><PackageReference Include=\"X\" {own}/><PackageReference Update=\"*\" VersionOverride=\"3\"/></ItemGroup>"
            );
            assert_eq!(sdk_rows(&body, CENTRAL), [want], "{body}");
        }
    }

    /// In place of a `VersionOverride` that is empty or may be, the version of
    /// the `PackageVersion` counts.
    #[test]
    fn an_override_that_may_be_empty_leaves_the_central_version() {
        const CENTRAL: &str =
            "<ItemGroup><PackageVersion Include=\"X\" Version=\"1\"/></ItemGroup>";
        let two = format!(
            "<ItemGroup><PackageVersion Include=\"X\" Version=\"1\"/><PackageVersion Update=\"X\" Version=\"3\" {TFM}/></ItemGroup>"
        );
        let with = |inner: &str| {
            format!(
                "<ItemGroup><PackageReference Include=\"X\">{inner}</PackageReference></ItemGroup>"
            )
        };
        let later = |a: &str| {
            format!(
                "<ItemGroup><PackageReference Include=\"X\"/><PackageReference Update=\"X\" {a}/></ItemGroup>"
            )
        };
        for (body, central, want) in [
            (with(""), CENTRAL, "x 1"),
            (with(""), &two, "x 1 || 3 ?"),
            (with("<VersionOverride>2</VersionOverride>"), &two, "x 2"),
            (with("<VersionOverride></VersionOverride>"), CENTRAL, "x 1"),
            (
                with(&format!("<VersionOverride {TFM}>2</VersionOverride>")),
                CENTRAL,
                "x 1 || 2 ?",
            ),
            (
                with(&format!("<VersionOverride {TFM}>2</VersionOverride>")),
                &two,
                "x 1 || 3 || 2 ?",
            ),
            (later("VersionOverride=\"2\""), CENTRAL, "x 2"),
            (later("VersionOverride=\"\""), CENTRAL, "x 1"),
            // An `Update` that may set nothing changes nothing then.
            (
                format!(
                    "<ItemGroup><PackageReference Include=\"X\" VersionOverride=\"2\"/><PackageReference Update=\"X\"><VersionOverride {TFM}>3</VersionOverride></PackageReference></ItemGroup>"
                ),
                CENTRAL,
                "x 2 || 3 ?",
            ),
            (
                later(&format!("VersionOverride=\"2\" {TFM}")),
                CENTRAL,
                "x 1 || 2 ?",
            ),
            // The same for a version that is given twice.
            (
                with(&format!("<Version {TFM}>2</Version>")),
                CENTRAL,
                "x 1 || 2 ?",
            ),
        ] {
            assert_eq!(sdk_rows(&body, central), [want], "{body} {central}");
        }
        // Without central versions NuGet reads only `Version`.
        let own = "<ItemGroup><PackageReference Include=\"X\" Version=\"1\" VersionOverride=\"2\"/></ItemGroup>";
        assert_eq!(sdk_rows(own, ""), ["x 1"]);
        let none = "<ItemGroup><PackageReference Include=\"X\" VersionOverride=\"2\"/></ItemGroup>";
        assert_eq!(sdk_rows(none, ""), ["x 2 ?"]);
        // Whether they are used can be open.
        let open = format!(
            "<PropertyGroup><ManagePackageVersionsCentrally {TFM}>false</ManagePackageVersionsCentrally></PropertyGroup>{own}"
        );
        assert_eq!(sdk_rows(&open, CENTRAL), ["x 2 || 1 ?"]);
    }

    /// What depends on a condition that is not evaluated says so in its row.
    #[test]
    fn a_row_that_a_condition_decides_is_marked() {
        const CENTRAL: &str = "<PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>";
        const X: &str = "<PackageReference Include=\"X\" Version=\"1\"/>";
        let items = |i: &str| format!("<ItemGroup>{i}</ItemGroup>");
        for (body, want) in [
            (items(X), vec!["x 1"]),
            (items(&X.replace("/>", &format!(" {TFM}/>"))), vec!["x 1 ?"]),
            (format!("<ItemGroup {TFM}>{X}</ItemGroup>"), vec!["x 1 ?"]),
            (
                format!("<Choose><When {TFM}>{}</When></Choose>", items(X)),
                vec!["x 1 ?"],
            ),
            (
                items(&X.replace("/>", " Condition=\"'a' == 'A'\"/>")),
                vec!["x 1"],
            ),
            // A version under a condition, and none otherwise.
            (
                items(&format!(
                    "<PackageReference Include=\"X\"><Version {TFM}>1</Version></PackageReference>"
                )),
                vec!["x 1 ?"],
            ),
            // An id that can be one of two.
            (
                format!(
                    "<PropertyGroup><P>X</P><P {TFM}>Y</P></PropertyGroup>{}",
                    items("<PackageReference Include=\"$(P)\" Version=\"1\"/>")
                ),
                vec!["x 1 ?", "y 1 ?"],
            ),
            // Removed perhaps, for certain, and by a pattern.
            (
                items(&format!("{X}<PackageReference Remove=\"x\" {TFM}/>")),
                vec!["x 1 ?"],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"x\"/>")),
                vec![],
            ),
            (
                items(&format!("<PackageReference Remove=\"x\"/>{X}")),
                vec!["x 1"],
            ),
            (
                items(&format!(
                    "{X}<PackageReference Remove=\"@(PackageReference)\"/>"
                )),
                vec![],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"*\"/>")),
                vec![],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"*\" {TFM}/>")),
                vec!["x 1 ?"],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"X*\"/>")),
                vec!["x 1 ?"],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"@(Other)\"/>")),
                vec!["x 1 ?"],
            ),
            (
                items(&format!("<PackageReference Remove=\"X*\"/>{X}")),
                vec!["x 1"],
            ),
            // One that can be one of two takes neither away.
            (
                format!(
                    "<PropertyGroup><P>X</P><P {TFM}>Y</P></PropertyGroup>{}",
                    items(&format!("{X}<PackageReference Remove=\"$(P)\"/>"))
                ),
                vec!["x 1 ?"],
            ),
            (
                format!(
                    "<PropertyGroup><P>X</P><P {TFM}>Y</P></PropertyGroup>{}",
                    items(&format!(
                        "{X}<PackageReference Update=\"$(P)\" Version=\"2\"/>"
                    ))
                ),
                vec!["x 1 || 2 ?"],
            ),
            (
                items(&format!(
                    "{X}<PackageReference Update=\"*\" Version=\"2\"/>"
                )),
                vec!["x 1 || ... ?"],
            ),
            (
                items(&format!(
                    "{X}<PackageReference Update=\"*\" PrivateAssets=\"all\"/>"
                )),
                vec!["x 1"],
            ),
            (
                items("<PackageReference Include=\"X;Y\" Exclude=\"x\" Version=\"1\"/>"),
                vec!["y 1"],
            ),
            (
                items("<PackageReference Include=\"X\" Exclude=\"@(No)\" Version=\"1\"/>"),
                vec!["x 1 ?"],
            ),
            (
                items("<PackageReference Include=\"X\" Version=\"%(Other.V)\"/>"),
                vec!["x %(Other.V) ?"],
            ),
            // The other kinds of items.
            (
                items(&format!(
                    "<PackageDownload Include=\"X\" Version=\"[1]\" {TFM}/>"
                )),
                vec!["x [1] ?"],
            ),
            (
                CENTRAL.to_string()
                    + &items(
                        "<GlobalPackageReference Include=\"X\" Version=\"1\"/><GlobalPackageReference Update=\"X\" Version=\"2\"/>",
                    ),
                vec!["x 2"],
            ),
            (
                CENTRAL.to_string()
                    + &items(
                        "<GlobalPackageReference Include=\"X\" Version=\"1\"/><PackageReference Update=\"X\" Version=\"2\"/>",
                    ),
                vec!["x 1"],
            ),
            (
                items(&format!("<ProjectReference Include=\"b/B.csproj\" {TFM}/>")),
                vec!["b - ?"],
            ),
            (
                items("<ProjectReference Include=\"b/B.csproj\"/>"),
                vec!["b -"],
            ),
        ] {
            let text = format!("<Project>{body}</Project>");
            let files = [
                ("A.csproj", text.as_str()),
                ("b/B.csproj", "<Project/>"),
                ("Directory.Packages.props", "<Project/>"),
            ];
            assert_eq!(marked(&files, "A.csproj"), want, "{body}");
        }
    }

    /// A condition on the framework of a project that is built for one: read where
    /// MSBuild has given it its value, and marked where an import that is not
    /// followed can give it another one. What is wanted is what SDK 8.0 and 10.0
    /// have.
    #[test]
    fn a_condition_on_the_one_framework_of_a_project_is_read_at_its_place() {
        const EIGHT: &str = "'$(TargetFramework)' == 'net8.0'";
        const SET: &str =
            "<PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>";
        const LOST: &str = "<Import Project=\"$(Gone)/x.props\"/>";
        let item = |c: &str| {
            format!(
                "<ItemGroup><PackageReference Include=\"X\" Version=\"1\" Condition=\"{c}\"/></ItemGroup>"
            )
        };
        let by_property = |c: &str| {
            format!(
                "<PropertyGroup Condition=\"{c}\"><P>yes</P></PropertyGroup><PropertyGroup><P Condition=\"'$(P)' == ''\">no</P></PropertyGroup>{}",
                item("'$(P)' == 'yes'")
            )
        };
        let run = |above: &str, body: &str| -> String {
            let sdk = format!("<Project Sdk=\"Microsoft.NET.Sdk\">{body}</Project>");
            let above = format!("<Project>{above}</Project>");
            let out = run(&[
                file("Directory.Build.props", &above),
                file("a/A.csproj", &sdk),
            ]);
            let rows = out.dependencies.iter().filter(|d| d.coordinate.name == "x");
            let rows = rows.map(|d| if d.use_unknown { "x ?" } else { "x" });
            rows.collect::<Vec<_>>().join(" ")
        };
        let compatible = |t: &str| {
            format!("$([MSBuild]::IsTargetFrameworkCompatible('$(TargetFramework)', '{t}'))")
        };
        for (condition, want) in [
            (EIGHT.to_string(), "x"),
            ("'$(TargetFramework)' != 'net8.0'".into(), ""),
            ("'$(TargetFramework)' != 'net6.0'".into(), "x"),
            ("$(TargetFramework.StartsWith('net8'))".into(), "x"),
            ("$(TargetFramework.StartsWith('net6'))".into(), ""),
            (compatible("net6.0"), "x"),
            (compatible("netstandard2.1"), "x"),
            (compatible("net10.0"), ""),
            (format!("!{}", compatible("net472")), "x"),
            (format!("{} == 'true'", compatible("net6.0")), "x"),
            (
                compatible("net6.0").replace("'$(TargetFramework)'", "$(TargetFramework)"),
                "x",
            ),
            // Not one that is read.
            (compatible("uap10.0"), "x ?"),
            (compatible("$(Gone)"), "x ?"),
            (
                compatible("net6.0").replace("Compatible(", "Compatible('a', "),
                "x ?",
            ),
            (compatible("net6.0").replace("MSBuild", "Other"), "x ?"),
            ("'$(TargetFramework)' == '$(Gone)'".into(), "x ?"),
        ] {
            assert_eq!(
                run("", &format!("{SET}{}", item(&condition))),
                want,
                "{condition}"
            );
            let property = format!("{SET}{}", by_property(&condition));
            assert_eq!(run("", &property), want, "{condition}, by a property");
        }
        let (own, property) = (item(EIGHT), by_property(EIGHT));
        for (above, body, want) in [
            // Items are read when every property has its last value, and the
            // properties one after the other.
            ("", format!("{own}{SET}"), "x"),
            ("", format!("{property}{SET}"), ""),
            (own.as_str(), SET.to_string(), "x"),
            (property.as_str(), SET.to_string(), ""),
            (SET, own.clone(), "x"),
            (SET, property.clone(), "x"),
            (
                &by_property("'$(TargetFramework)' == ''"),
                SET.to_string(),
                "x",
            ),
            // An import that is not followed.
            ("", format!("{SET}{own}{LOST}"), "x ?"),
            ("", format!("{SET}{property}{LOST}"), "x"),
            ("", format!("{SET}{LOST}{property}"), "x ?"),
            ("", format!("{LOST}{SET}{own}"), "x"),
            ("", format!("{LOST}{property}{SET}"), "x ?"),
            (
                "",
                format!("{LOST}{}{SET}", by_property("'$(TargetFramework)' == ''")),
                "x ?",
            ),
            // One that need not be the value, or is given by nothing here.
            (
                "",
                format!(
                    "{SET}{}{own}",
                    SET.replace("k>net8.0", "k Condition=\"'$(Q)' == '1'\">net6.0")
                ),
                "x ?",
            ),
            ("", own.clone(), "x ?"),
            (
                "",
                format!("{}{own}", SET.replace("net8.0", "$(Gone)")),
                "x ?",
            ),
            // With a list it is that of each build, from the start.
            (
                property.as_str(),
                "<PropertyGroup><TargetFrameworks>net6.0;net8.0</TargetFrameworks></PropertyGroup>"
                    .into(),
                "x ?",
            ),
            (
                "",
                format!(
                    "{SET}<PropertyGroup><TargetFrameworks>net6.0;net7.0</TargetFrameworks></PropertyGroup>{own}"
                ),
                "x ?",
            ),
        ] {
            assert_eq!(run(above, &body), want, "{above} | {body}");
        }
    }

    /// A reference that no build is known to have is not taken for a use; one
    /// that a build for one of the frameworks has is one.
    #[test]
    fn a_reference_that_need_not_be_there_is_no_certain_use() {
        const X: &str = "<PackageReference Include=\"X\" Version=\"1\"/>";
        let on = |c: &str| X.replace("/>", &format!(" Condition=\"{c}\"/>"));
        let items = |i: &str| format!("<ItemGroup>{i}</ItemGroup>");
        let group = |c: &str, i: &str| format!("<ItemGroup Condition=\"{c}\">{i}</ItemGroup>");
        const OPEN: &str = "'$(Configuration)' == 'Debug'";
        const EIGHT: &str = "'$(TargetFramework)' == 'net8.0'";
        const BOTH: &str =
            "<PropertyGroup><TargetFrameworks>net6.0;net8.0</TargetFrameworks></PropertyGroup>";
        const NONE: &[&str] = &[];
        for (body, want) in [
            (items(X), vec!["x"]),
            (items(&on(OPEN)), vec!["x ?"]),
            (items(&on("'a' == 'a'")), vec!["x"]),
            (items(&on("'a' == 'b'")), NONE.to_vec()),
            (group(OPEN, X), vec!["x ?"]),
            (group("'a' == 'a'", X), vec!["x"]),
            (
                format!(
                    "<Choose><When Condition=\"{OPEN}\">{}</When></Choose>",
                    items(X)
                ),
                vec!["x ?"],
            ),
            (
                format!("<Import Project=\"o.props\" Condition=\"{OPEN}\"/>"),
                vec!["y ?"],
            ),
            ("<Import Project=\"o.props\"/>".into(), vec!["y"]),
            (
                items(&format!(
                    "{X}<PackageReference Remove=\"X\" Condition=\"{OPEN}\"/>"
                )),
                vec!["x ?"],
            ),
            (
                items(&format!("{X}<PackageReference Remove=\"X*\"/>")),
                vec!["x ?"],
            ),
            // Only which version it has is open.
            (
                items(&format!(
                    "{X}<PackageReference Update=\"X\" Version=\"2\" Condition=\"{OPEN}\"/>"
                )),
                vec!["x"],
            ),
            // One of two packages.
            (
                format!(
                    "<PropertyGroup><P>X</P><P Condition=\"{OPEN}\">Y</P></PropertyGroup>{}",
                    items("<PackageReference Include=\"$(P)\" Version=\"1\"/>")
                ),
                vec!["x ?", "y ?"],
            ),
            // A framework of the project, and one that it does not have.
            (items(&on(EIGHT)), vec!["x ?"]),
            (format!("{BOTH}{}", items(&on(EIGHT))), vec!["x"]),
            (format!("{BOTH}{}", group(EIGHT, X)), vec!["x"]),
            (
                format!("{BOTH}{}", items(&on(&EIGHT.replace("8.0", "7.0")))),
                vec!["x ?"],
            ),
            (
                format!("{BOTH}{}", group(EIGHT, &on(&EIGHT.replace("8.0", "6.0")))),
                vec!["x ?"],
            ),
            (
                format!("{BOTH}{}", items(&on(&format!("{EIGHT} And {OPEN}")))),
                vec!["x ?"],
            ),
            // Of two lists, what is in both.
            (
                format!(
                    "{BOTH}{}{}",
                    BOTH.replace("s>net6.0;net8.0", &format!("s Condition=\"{OPEN}\">net8.0")),
                    items(&on(EIGHT))
                ),
                vec!["x"],
            ),
            (
                format!(
                    "{BOTH}{}{}",
                    BOTH.replace("s>net6.0;net8.0", &format!("s Condition=\"{OPEN}\">net6.0")),
                    items(&on(EIGHT))
                ),
                vec!["x ?"],
            ),
            (
                format!(
                    "{}{}",
                    BOTH.replace("s>net", &format!("s Condition=\"{OPEN}\">net")),
                    items(&on(EIGHT))
                ),
                vec!["x ?"],
            ),
            // One for all projects, a project SDK, and an import by a path that
            // is one of two.
            (
                format!(
                    "<PropertyGroup><ManagePackageVersionsCentrally Condition=\"{OPEN}\">true</ManagePackageVersionsCentrally></PropertyGroup>{}",
                    items("<GlobalPackageReference Include=\"X\" Version=\"1\"/>")
                ),
                vec!["x ?"],
            ),
            (
                format!("<Import Sdk=\"Acme.X/1.0\" Project=\"a.props\" Condition=\"{OPEN}\"/>"),
                vec!["acme.x ?"],
            ),
            (
                "<Import Sdk=\"Acme.X/1.0\" Project=\"a.props\"/>".into(),
                vec!["acme.x"],
            ),
            (
                format!(
                    "{BOTH}<PropertyGroup><F>o.props</F><F Condition=\"{OPEN}\">no.props</F></PropertyGroup><ImportGroup Condition=\"{EIGHT}\"><Import Project=\"$(F)\"/></ImportGroup>"
                ),
                vec!["y ?"],
            ),
            // The branches of a `Choose`, an import, and one that is taken away.
            (
                format!(
                    "{BOTH}<Choose><When Condition=\"{EIGHT}\">{}</When></Choose>",
                    items(X)
                ),
                vec!["x"],
            ),
            (
                format!(
                    "{BOTH}<Choose><When Condition=\"{EIGHT}\"/><Otherwise>{}</Otherwise></Choose>",
                    items(&on(&EIGHT.replace("8.0", "6.0")))
                ),
                vec!["x"],
            ),
            (
                format!(
                    "{BOTH}<Choose><When Condition=\"{EIGHT}\"/><Otherwise>{}</Otherwise></Choose>",
                    items(&on(EIGHT))
                ),
                vec!["x ?"],
            ),
            (
                format!(
                    "{BOTH}<Choose><When Condition=\"{OPEN}\"/><Otherwise>{}</Otherwise></Choose>",
                    items(X)
                ),
                vec!["x ?"],
            ),
            (
                format!("{BOTH}<Import Project=\"o.props\" Condition=\"{EIGHT}\"/>"),
                vec!["y"],
            ),
            (
                format!(
                    "{BOTH}<ImportGroup Condition=\"{EIGHT}\"><Import Project=\"o.props\"/></ImportGroup>"
                ),
                vec!["y"],
            ),
            (
                format!(
                    "{BOTH}<ImportGroup Condition=\"{EIGHT}\"><Import Project=\"o.props\" Condition=\"{OPEN}\"/></ImportGroup>"
                ),
                vec!["y ?"],
            ),
            (
                format!(
                    "{BOTH}{}",
                    items(&format!(
                        "{X}<PackageReference Remove=\"X\" Condition=\"{EIGHT}\"/>"
                    ))
                ),
                vec!["x"],
            ),
            (
                format!(
                    "{BOTH}{}",
                    items(&format!(
                        "{}<PackageReference Remove=\"X\" Condition=\"{EIGHT}\"/>",
                        on(EIGHT)
                    ))
                ),
                vec!["x ?"],
            ),
            (
                format!(
                    "{BOTH}{}",
                    items(&format!(
                        "{X}<PackageReference Remove=\"*\" Condition=\"{OPEN}\"/>"
                    ))
                ),
                vec!["x ?"],
            ),
            // What can only add one more.
            (
                format!(
                    "{}{}",
                    BOTH.replace("net6.0;", "$(More);"),
                    items(&on(EIGHT))
                ),
                vec!["x"],
            ),
            // The other kinds.
            (
                items(&format!(
                    "<ProjectReference Include=\"b/B.csproj\" Condition=\"{OPEN}\"/>"
                )),
                vec!["b ?"],
            ),
            (
                items("<ProjectReference Include=\"b/B.csproj\"/>"),
                vec!["b"],
            ),
            (
                items(&format!(
                    "<PackageDownload Include=\"X\" Version=\"[1]\" Condition=\"{OPEN}\"/>"
                )),
                vec!["x ?"],
            ),
        ] {
            let text = format!("<Project>{body}</Project>");
            let files = [
                file("A.csproj", &text),
                file("b/B.csproj", "<Project/>"),
                file(
                    "o.props",
                    "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>",
                ),
            ];
            let out = run(&files);
            let mut all: Vec<String> = out
                .dependencies
                .iter()
                .map(|d| {
                    format!(
                        "{}{}",
                        d.coordinate.name,
                        if d.use_unknown { " ?" } else { "" }
                    )
                })
                .collect();
            all.sort();
            assert_eq!(all, want, "{body}");
        }
    }

    /// Two items on one line are two rows when their versions differ.
    #[test]
    fn two_items_on_one_line_keep_their_versions() {
        let item = |v: &str| format!("<PackageReference Include=\"X\" Version=\"{v}\"/>");
        for (items, want) in [
            (item("1") + &item("2"), vec!["x 1", "x 2"]),
            (item("1") + &item("1"), vec!["x 1"]),
        ] {
            assert_eq!(
                sdk_rows(&format!("<ItemGroup>{items}</ItemGroup>"), ""),
                want
            );
        }
    }

    /// The same for the central versions. NuGet takes the first one of an id.
    #[test]
    fn a_central_version_that_a_condition_decides_is_marked() {
        const X: &str = "<PackageVersion Include=\"X\" Version=\"1\"/>";
        let body = "<ItemGroup><PackageReference Include=\"X\"/></ItemGroup>";
        for (items, want) in [
            (X.to_string(), "x 1"),
            (
                format!("{X}<PackageVersion Include=\"X\" Version=\"2\"/>"),
                "x 1",
            ),
            (
                format!("{X}<PackageVersion Include=\"X\" Version=\"2\" {TFM}/>"),
                "x 1",
            ),
            (
                format!("<PackageVersion Include=\"X\" Version=\"2\" {TFM}/>{X}"),
                "x 2 || 1 ?",
            ),
            // The first one gives no version, if it applies.
            (format!("<PackageVersion Include=\"X\" {TFM}/>{X}"), "x 1 ?"),
            (
                format!(
                    "{X}<PackageVersion Remove=\"X\" {TFM}/><PackageVersion Include=\"X\" Version=\"2\"/>"
                ),
                "x 1 || 2 ?",
            ),
            // One that can be of any package has the first place where no
            // other is before it.
            (
                format!("{X}<PackageVersion Include=\"@(PackageReference)\" Version=\"2\"/>"),
                "x 1",
            ),
            (
                format!("<PackageVersion Include=\"@(PackageReference)\" Version=\"2\"/>{X}"),
                "x 1 || ... ?",
            ),
            (
                format!("<PackageVersion Include=\"X\" Version=\"2\" {TFM}/>"),
                "x 2 ?",
            ),
            (format!("{X}<PackageVersion Remove=\"X\" {TFM}/>"), "x 1 ?"),
            (format!("{X}<PackageVersion Remove=\"X\"/>"), "x -"),
            (format!("{X}<PackageVersion Remove=\"*\"/>"), "x -"),
            (format!("{X}<PackageVersion Remove=\"*\" {TFM}/>"), "x 1 ?"),
            (format!("{X}<PackageVersion Remove=\"Y*\"/>"), "x 1 ?"),
            (
                format!("{X}<PackageVersion Update=\"*\" Version=\"2\"/>"),
                "x 1 || ... ?",
            ),
            (
                format!("{X}<PackageVersion Update=\"X\" Other=\"2\"/>"),
                "x 1",
            ),
        ] {
            let central = format!("<ItemGroup>{items}</ItemGroup>");
            assert_eq!(sdk_rows(body, &central), [want], "{items}");
        }
    }

    /// Which assets of a package reach a user is open when a condition
    /// decides it, and the last `Update` counts.
    #[test]
    fn the_assets_of_a_package_under_a_condition_are_open() {
        let scope = |inner: &str| {
            let text = format!(
                "<Project><ItemGroup><PackageReference Include=\"X\" Version=\"1\">{inner}</ItemGroup></Project>"
            );
            let o = run(&[file("A.csproj", &text)]);
            let d = one(&o, Ecosystem::Nuget, "x", DepSource::Declared);
            let why = d.published.as_ref().and_then(|p| p.why.clone());
            (d.scope, why.unwrap_or_default())
        };
        const NONE: &str = "";
        const OPEN: &str = "computed_config";
        const NEXT: &str = "</PackageReference><PackageReference Update=\"X\"";
        for (inner, want, why) in [
            (
                "<PrivateAssets>all</PrivateAssets></PackageReference>".to_string(),
                Scope::Build,
                NONE,
            ),
            (
                format!("<PrivateAssets {TFM}>all</PrivateAssets></PackageReference>"),
                Scope::Compile,
                OPEN,
            ),
            (
                format!("{NEXT} PrivateAssets=\"all\"/>"),
                Scope::Build,
                NONE,
            ),
            (
                format!("{NEXT} PrivateAssets=\"all\" {TFM}/>"),
                Scope::Compile,
                OPEN,
            ),
            (
                format!(
                    "{NEXT} PrivateAssets=\"all\" {TFM}/><PackageReference Update=\"X\" PrivateAssets=\"all\"/>"
                ),
                Scope::Build,
                NONE,
            ),
            (
                format!("{NEXT}><PrivateAssets {TFM}>all</PrivateAssets></PackageReference>"),
                Scope::Compile,
                OPEN,
            ),
        ] {
            let (scope, got) = scope(&inner);
            assert_eq!((scope, got.as_str()), (want, why), "{inner}");
        }
    }

    /// Many items of one id and many that change it: the work grows with their
    /// number, and a list of versions that was cut says so.
    #[test]
    fn many_updates_of_one_package_take_linear_work() {
        let text = |n: usize| {
            let items = "<PackageReference Include=\"P\" Version=\"1\"/>\n".repeat(n);
            let updates: String = (0..n)
                .map(|i| {
                    format!("<PackageReference Update=\"P\" Version=\"2.{i}\" Condition=\"'$(TargetFramework)' == 'n{i}'\"/>")
                })
                .collect();
            format!("<Project><ItemGroup>{items}{updates}</ItemGroup></Project>")
        };
        let steps = |n: usize| {
            let files = [file("A.csproj", &text(n))];
            crate::work::steps_of(|| drop(run(&files)))
        };
        let (few, many) = (steps(150), steps(600));
        assert!(many < 5 * few, "{few} {many}");
        let versions = |n: usize| marked(&[("A.csproj", &text(n))], "A.csproj").remove(0);
        let up_to = |n: usize| (0..n).map(|i| format!(" || 2.{i}")).collect::<String>();
        assert_eq!(versions(15), format!("p 1{} ?", up_to(15)));
        assert_eq!(versions(16), format!("p 1{} || ... ?", up_to(15)));
        assert_eq!(versions(40), versions(16));
    }

    /// A property with more values than are followed is not known, and so is
    /// a text of several such.
    #[test]
    fn a_value_with_too_many_ways_is_not_known() {
        let set = |p: &str, n: usize| -> String {
            (0..n)
                .map(|i| match i {
                    0 => format!("<{p}>0</{p}>"),
                    i => format!("<{p} Condition=\"'$(TargetFramework)' == 'n{i}'\">{i}</{p}>"),
                })
                .collect()
        };
        let row = |props: String, v: &str| {
            let text = format!(
                "<Project><PropertyGroup>{props}</PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"{v}\"/></ItemGroup></Project>"
            );
            marked(&[("A.csproj", &text)], "A.csproj").remove(0)
        };
        assert_eq!(
            row(set("A", 8), "$(A)"),
            "x 0 || 1 || 2 || 3 || 4 || 5 || 6 || 7 ?"
        );
        assert_eq!(row(set("A", 9), "$(A)"), "x $(a) ?");
        let two = |a, b| set("A", a) + &set("B", b);
        assert_eq!(row(two(2, 4), "$(A).$(B)").matches("||").count(), 7);
        assert_eq!(row(two(3, 3), "$(A).$(B)"), "x $(A).$(B) ?");
    }

    /// The condition on a property that asks for the property itself, when
    /// that may already have a value.
    #[test]
    fn a_default_for_a_property_that_may_have_a_value_is_open() {
        for (before, want) in [
            ("", "x 2"),
            ("<Version></Version>", "x 2"),
            ("<Version>1</Version>", "x 1"),
            (&format!("<Version {TFM}>1</Version>"), "x 1 || 2 ?"),
            ("<Version>$(Gone)</Version>", "x $(Gone) || 2 ?"),
        ] {
            let text = format!(
                "<Project><PropertyGroup>{before}<Version Condition=\"'$(Version)' == ''\">2</Version></PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"$(Version)\"/></ItemGroup></Project>"
            );
            assert_eq!(
                marked(&[("A.csproj", &text)], "A.csproj"),
                [want],
                "{before}"
            );
        }
        // The version of a package that is one of several is not given.
        for (condition, want) in [("", Some("2")), (TFM, None)] {
            let text = format!(
                "<Project><PropertyGroup><Version>1</Version><Version {condition}>2</Version></PropertyGroup></Project>"
            );
            let o = run(&[file("A.csproj", &text)]);
            assert_eq!(o.publications[0].version.as_deref(), want, "{condition}");
        }
    }

    /// An assembly name that may be empty is the name of the project then.
    #[test]
    fn an_assembly_name_that_may_be_empty_has_the_default_there() {
        let app = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"$(AssemblyName).Core\" Version=\"1\"/></ItemGroup></Project>";
        // The empty value is the first one that is known, or the other one.
        for first in ["<AssemblyName></AssemblyName>", ""] {
            let above = format!(
                "<Project><PropertyGroup>{first}<AssemblyName {TFM}>Other</AssemblyName></PropertyGroup></Project>"
            );
            let files = [("A.csproj", app), ("Directory.Build.props", above.as_str())];
            assert_eq!(marked(&files, "A.csproj"), ["a.core 1 ?", "other.core 1 ?"]);
        }
    }

    /// An import by a path that may be empty, or whose condition only asks
    /// whether the path is there.
    #[test]
    fn an_import_by_a_path_that_may_be_empty() {
        const O: &str = "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>";
        const ABOVE: &str =
            "$([MSBuild]::GetPathOfFileAbove('o.props', '$(MSBuildThisFileDirectory)'))";
        let itself = format!("<Import Project=\"{ABOVE}\" Condition=\"'{ABOVE}' != ''\"/>");
        let other = format!("<Import Project=\"{ABOVE}\" Condition=\"'{ABOVE}' == ''\"/>");
        let by = |v: &str| {
            format!(
                "<PropertyGroup><F></F><F {TFM}>{v}</F></PropertyGroup><Import Project=\"$(F)\"/>"
            )
        };
        for (import, rows, noted) in [
            (itself, vec!["y 1"], false),
            (other, vec!["y 1 ?"], false),
            (by("o.props"), vec!["y 1 ?"], false),
            // The folder of the project is no file to import.
            (by("gone.props"), vec![], true),
        ] {
            let text = format!("<Project>{import}</Project>");
            let files = [("A.csproj", text.as_str()), ("o.props", O)];
            assert_eq!(marked(&files, "A.csproj"), rows, "{import}");
            let imports = |d: &Diagnostic| d.message.starts_with("import");
            let out = run(&[file("A.csproj", &text), file("o.props", O)]);
            assert_eq!(out.diagnostics.iter().any(imports), noted, "{import}");
        }
    }

    /// The shared files count perhaps when a condition may switch them off.
    #[test]
    fn a_switch_under_a_condition_leaves_the_shared_file_open() {
        let app = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\"/></ItemGroup></Project>";
        const CENTRAL: &str = "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageVersion Include=\"X\" Version=\"1\"/></ItemGroup></Project>";
        const LAST: &str = "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>";
        for (condition, want) in [
            ("Condition=\"'a' == 'b'\"", vec!["x 1", "y 1"]),
            (TFM, vec!["x 1 ?", "y 1 ?"]),
            ("", vec!["x -"]),
        ] {
            let above = format!(
                "<Project><PropertyGroup><ImportDirectoryPackagesProps {condition}>false</ImportDirectoryPackagesProps><ImportDirectoryBuildTargets {condition}>false</ImportDirectoryBuildTargets></PropertyGroup></Project>"
            );
            let files = [
                ("A.csproj", app),
                ("Directory.Build.props", above.as_str()),
                ("Directory.Packages.props", CENTRAL),
                ("Directory.Build.targets", LAST),
            ];
            assert_eq!(marked(&files, "A.csproj"), want, "{condition}");
        }
    }

    /// `[backwards_compat]` is where pbr has the `tests_require` of old.
    #[test]
    fn the_test_requirements_of_pbr_are_read() {
        let text = "[metadata]\nname = a\n[backwards_compat]\ntests_require =\n    b>=1\n    c\nzip_safe = d\n";
        let (rows, notes) = told("setup.cfg", text);
        assert_eq!(
            (rows, notes.len()),
            (vec!["b test 5".into(), "c test 6".into()], 0)
        );
    }

    /// The SDK gives `AssemblyName` its default before the project file is
    /// read, but after `Directory.Build.props`.
    #[test]
    fn an_id_from_the_assembly_name_has_the_value_of_its_place() {
        let props = |p: &str| format!("<PropertyGroup>{p}</PropertyGroup>");
        const SAME: &str = "<PackageId>$(AssemblyName)</PackageId>";
        const LEFT: &str = "<AssemblyName>Left</AssemblyName>";
        for (above, body, sdk, old) in [
            ("", format!("{SAME}{LEFT}"), "app", "left"),
            ("", format!("{LEFT}{SAME}"), "left", "left"),
            (SAME, LEFT.to_string(), "left", "left"),
            ("", SAME.to_string(), "app", "app"),
        ] {
            let above = format!("<Project>{}</Project>", props(above));
            for (root, want) in [
                ("<Project Sdk=\"Microsoft.NET.Sdk\">", sdk),
                ("<Project>", old),
            ] {
                let text = format!("{root}{}</Project>", props(&body));
                let files = [("App.csproj", &*text), ("Directory.Build.props", &*above)];
                assert_eq!(project(&files, "App.csproj").1, [want], "{above} {text}");
            }
        }
        // It is a value like another for a part of an id.
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><PackageId>Org.$(AssemblyName)</PackageId></PropertyGroup></Project>";
        assert_eq!(
            project(&[("App.csproj", text)], "App.csproj").1,
            ["org.app"]
        );
    }

    /// An import by a path that can be one of two files.
    #[test]
    fn an_import_of_one_of_two_files_reads_both() {
        let one = |v: &str| format!("<Project><PropertyGroup><V>{v}</V></PropertyGroup></Project>");
        let text = "<Project><PropertyGroup><F>a.props</F><F Condition=\"'$(Configuration)' == 'x'\">b.props</F></PropertyGroup><Import Project=\"$(F)\"/><ItemGroup><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup></Project>";
        let files = [
            ("A.csproj", text),
            ("a.props", &one("1")),
            ("b.props", &one("2")),
        ];
        assert_eq!(project(&files, "A.csproj").0, ["x 1 || 2"]);
    }

    /// What no file that was followed sets is empty, but not when an import
    /// was not followed.
    #[test]
    fn an_import_that_is_not_followed_leaves_what_it_may_set_open() {
        const GONE: &str = "<Import Project=\"$(Gone)/x.props\"/>";
        const TOOLSET: &str = "<Import Project=\"$(MSBuildToolsPath)/x.targets\"/>";
        for (import, rows) in [
            ("", vec![]),
            (TOOLSET, vec![]),
            ("<Import Project=\"gone.props\"/>", vec![]),
            (GONE, vec!["x 1"]),
            ("<Import Project=\"o.tasks\"/>", vec!["x 1"]),
            (
                "<Import Project=\"o.tasks\" Condition=\"$(C.StartsWith('a'))\"/>",
                vec!["x 1"],
            ),
            (
                "<Import Project=\"Sdk.props\" Sdk=\"Some.Sdk\"/>",
                vec!["some.sdk -", "x 1"],
            ),
        ] {
            let text = format!(
                "<Project>{import}<ItemGroup Condition=\"'$(On)' == 'yes'\"><PackageReference Include=\"X\" Version=\"1\"/></ItemGroup></Project>"
            );
            let other = "<Project><PropertyGroup><On>yes</On></PropertyGroup></Project>";
            let mut got = project(&[("A.csproj", &text), ("b/o.props", other)], "A.csproj").0;
            got.sort();
            assert_eq!(got, rows, "{import}");
        }
    }

    /// What [`marked`] gives, and whether a note says that a declaration may be
    /// missing.
    fn read(files: &[(&str, &str)], path: &str) -> (Vec<String>, bool) {
        let all: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        (marked(files, path), hides(&run(&all)))
    }

    fn hides(out: &ParseOutput) -> bool {
        const STARTS: [&str; 5] = [
            not_in_full::PREFIX,
            "import \"",
            "conditional import \"",
            "imported file ",
            "package id ",
        ];
        let mut all = out.diagnostics.iter();
        all.any(|d| STARTS.iter().any(|s| d.message.starts_with(s)))
    }

    const Y: &str =
        "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Project>";

    /// The folder of a file that is not looked at: the file that is imported
    /// says which folder it is.
    #[test]
    fn an_import_beside_a_file_that_is_not_read_is_followed_or_noted() {
        let by = |anchor: &str| {
            format!(
                "$([MSBuild]::GetDirectoryNameOfFileAbove($(MSBuildThisFileDirectory), '{anchor}'))/eng/c.props"
            )
        };
        for anchor in ["x.sln", "x.slnx", "build.proj", "global.json"] {
            let text = format!("<Project><Import Project=\"{}\"/></Project>", by(anchor));
            let app = ("a/b/A.csproj", text.as_str());
            for (files, want) in [
                (vec![app, ("eng/c.props", Y)], (vec!["y 1"], false)),
                (vec![app], (vec![], true)),
                // One of the two; which one is not known.
                (
                    vec![app, ("eng/c.props", Y), ("a/eng/c.props", Y)],
                    (vec!["y 1 ?", "y 1 ?"], true),
                ),
            ] {
                let (rows, noted) = read(&files, app.0);
                assert_eq!(
                    (rows, noted),
                    (want.0.iter().map(|r| r.to_string()).collect(), want.1),
                    "{anchor}"
                );
            }
        }
        // One that is looked at is there or is not.
        let text = format!("<Project><Import Project=\"{}\"/></Project>", by("r.props"));
        let files = [
            ("a/b/A.csproj", text.as_str()),
            ("a/r.props", "<Project/>"),
            ("eng/c.props", Y),
            ("a/eng/c.props", "<Project/>"),
        ];
        assert_eq!(read(&files, "a/b/A.csproj"), (vec![], false));
        let text =
            "<Project><Import Project=\"$([MSBuild]::GetPathOfFileAbove('x.sln'))\"/></Project>";
        assert!(read(&[("A.csproj", text)], "A.csproj").1);
    }

    /// An import can name several files, by a pattern or in a list.
    #[test]
    fn an_import_of_several_files_reads_them_all() {
        let one = |id: &str| {
            format!(
                "<Project><PropertyGroup><V>{id}</V></PropertyGroup><ItemGroup><PackageReference Include=\"{id}\" Version=\"1\"/></ItemGroup></Project>"
            )
        };
        for (path, certain, noted) in [
            ("b/*.props", vec!["w 2", "x 1", "y 1"], false),
            ("b/?1.props;b/b2.props", vec!["w 2", "x 1", "y 1"], false),
            ("b/b2.props; ;b/a1.props;", vec!["w 1", "x 1", "y 1"], false),
            ("b/a*.props", vec!["w 1", "x 1"], false),
            ("b/z*.props", vec!["w $(V) ?"], false),
            // It can name files that are not looked at.
            ("b/*", vec!["w 2", "x 1", "y 1"], true),
            ("*/a1.props", vec!["w $(V) ?"], true),
            ("b/**/*.props", vec!["w $(V) ?"], true),
        ] {
            for condition in ["", TFM] {
                let text = format!(
                    "<Project><Import Project=\"{path}\" {condition}/><ItemGroup><PackageReference Include=\"W\" Version=\"$(V)\"/></ItemGroup></Project>"
                );
                let files = [
                    ("A.csproj", text.as_str()),
                    ("b/a1.props", &one("X").replace("<V>X", "<V>1")),
                    ("b/b2.props", &one("Y").replace("<V>Y", "<V>2")),
                ];
                let (rows, hidden) = read(&files, "A.csproj");
                assert_eq!(hidden, noted, "{path} {condition}");
                if condition.is_empty() {
                    assert_eq!(rows, certain, "{path}");
                } else {
                    assert_eq!(rows.len(), certain.len(), "{path}");
                    assert!(rows.iter().all(|r| r.ends_with(" ?")), "{path} {rows:?}");
                }
            }
        }
    }

    /// `Exists` starts at the folder of the project, but for an import at that
    /// of the file.
    #[test]
    fn exists_looks_from_the_folder_that_msbuild_takes() {
        let item = |c: &str| {
            format!(
                "<ItemGroup><PackageReference Include=\"X\" Version=\"1\" Condition=\"{c}\"/></ItemGroup>"
            )
        };
        for (body, want) in [
            (item("Exists('p.props')"), vec!["x 1"]),
            // There is one beside the file, which does not count.
            (item("Exists('f.props')"), vec!["x 1 ?"]),
            (item("!Exists('p.props')"), vec![]),
            (item("Exists('')"), vec![]),
            (
                "<PropertyGroup Condition=\"Exists('p.props')\"><A>1</A></PropertyGroup>".to_string()
                    + &item("'$(A)' == '1'"),
                vec!["x 1"],
            ),
            (
                format!("<Choose><When Condition=\"Exists('p.props')\">{}</When></Choose>", item("true")),
                vec!["x 1"],
            ),
            ("<Import Project=\"f.props\" Condition=\"Exists('f.props')\"/>".into(), vec!["y 1"]),
            ("<Import Project=\"f.props\" Condition=\"Exists('p.props')\"/>".into(), vec!["y 1 ?"]),
            (
                "<ImportGroup Condition=\"Exists('f.props')\"><Import Project=\"f.props\"/></ImportGroup>".into(),
                vec!["y 1"],
            ),
        ] {
            let above = format!("<Project>{body}</Project>");
            let files = [
                ("a/A.csproj", "<Project/>"),
                ("Directory.Build.props", above.as_str()),
                ("a/p.props", "<Project/>"),
                ("f.props", Y),
            ];
            assert_eq!(marked(&files, "a/A.csproj"), want, "{body}");
        }
    }

    /// An import that may not apply does not make a later one of the same file
    /// void.
    #[test]
    fn a_file_that_was_perhaps_imported_counts_again() {
        const V: &str = "<Project><PropertyGroup><V>1</V></PropertyGroup></Project>";
        const X: &str = "<ItemGroup><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup>";
        let set = |v: &str| format!("<PropertyGroup><V>{v}</V></PropertyGroup>");
        let perhaps = format!("<Import Project=\"v.props\" {TFM}/>");
        const SURE: &str = "<Import Project=\"v.props\"/>";
        for (body, want, noted) in [
            (format!("{perhaps}{}{SURE}", set("2")), "x 2 || 1 ?", false),
            (format!("{SURE}{}{SURE}", set("2")), "x 2", false),
            (format!("{SURE}{}{perhaps}", set("2")), "x 2", false),
            // It is not read without end.
            (
                format!("{perhaps}{perhaps}{perhaps}{perhaps}"),
                "x 1 ?",
                true,
            ),
        ] {
            let text = format!("<Project>{body}{X}</Project>");
            let files = [("A.csproj", text.as_str()), ("v.props", V)];
            assert_eq!(
                read(&files, "A.csproj"),
                (vec![want.to_string()], noted),
                "{body}"
            );
        }
        // Each file imports the next one twice.
        let steps = |n: usize| {
            let twice = |i: usize| {
                let next = format!("<Import Project=\"p{}.props\" {TFM}/>", i + 1);
                format!("<Project>{next}{next}{X}</Project>")
            };
            let mut files = vec![file("A.csproj", &twice(0).replace("p1.", "p0."))];
            files.extend((0..n).map(|i| file(&format!("p{i}.props"), &twice(i))));
            crate::work::steps_of(|| drop(run(&files)))
        };
        let (few, many) = (steps(6), steps(12));
        assert!(many < 4 * few, "{few} {many}");
    }

    /// `Directory.Build.props` is read where the project imports `Sdk.props`,
    /// and the global packages where it imports `Sdk.targets`.
    #[test]
    fn the_shared_files_have_the_place_of_the_sdk() {
        let above = "<Project><PropertyGroup><V Condition=\"'$(V)' == ''\">1</V><W>1</W></PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"$(V).$(W)\"/></ItemGroup></Project>";
        const SET: &str = "<PropertyGroup><V>2</V><W>2</W></PropertyGroup>";
        const PROPS: &str = "<Import Project=\"Sdk.props\" Sdk=\"Microsoft.NET.Sdk\"/>";
        const TARGETS: &str = "<Import Project=\"Sdk.targets\" Sdk=\"Microsoft.NET.Sdk\"/>";
        const OLD: &str = "<Import Project=\"$(MSBuildExtensionsPath)\\$(MSBuildToolsVersion)\\Microsoft.Common.props\" Condition=\"Exists('$(MSBuildExtensionsPath)\\$(MSBuildToolsVersion)\\Microsoft.Common.props')\"/>";
        const OLD_TARGETS: &str =
            "<Import Project=\"$(MSBuildToolsPath)\\Microsoft.CSharp.targets\"/>";
        const OFF: &str = "<PropertyGroup><ImportDirectoryBuildProps>false</ImportDirectoryBuildProps></PropertyGroup>";
        for (body, want) in [
            (format!("{PROPS}{SET}{TARGETS}"), vec!["x 2.2"]),
            (format!("{SET}{PROPS}{TARGETS}"), vec!["x 2.1"]),
            (format!("{OFF}{PROPS}{TARGETS}"), vec![]),
            (format!("{OLD}{SET}{OLD_TARGETS}"), vec!["x 2.2"]),
            (format!("{SET}{OLD}{OLD_TARGETS}"), vec!["x 2.1"]),
            // Then `Microsoft.CSharp.targets` imports the other one.
            (format!("{SET}{OLD_TARGETS}"), vec!["x 2.1"]),
            // A `Remove` before it takes nothing away.
            (
                format!("<ItemGroup><PackageReference Remove=\"X\"/></ItemGroup>{PROPS}{TARGETS}"),
                vec!["x 1.1"],
            ),
            (
                format!("{PROPS}<ItemGroup><PackageReference Remove=\"X\"/></ItemGroup>{TARGETS}"),
                vec![],
            ),
        ] {
            let text = format!("<Project>{body}</Project>");
            let files = [
                ("A.csproj", text.as_str()),
                ("Directory.Build.props", above),
            ];
            assert_eq!(marked(&files, "A.csproj"), want, "{body}");
        }
        // Another file imports it, when the shared files were read already.
        let files = [
            (
                "A.csproj",
                "<Project><Import Project=\"s.props\"/></Project>",
            ),
            ("s.props", &format!("<Project>{PROPS}</Project>")),
        ];
        assert!(read(&files, "A.csproj").1);
    }

    /// NuGet makes package references of the global ones after the project,
    /// where the versions are central.
    #[test]
    fn a_global_reference_counts_where_the_versions_are_central() {
        const G: &str =
            "<ItemGroup><GlobalPackageReference Include=\"G\" Version=\"1\"/></ItemGroup>";
        const ON: &str = "<ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally>";
        const NOT: &str =
            "<RestoreEnableGlobalPackageReference>false</RestoreEnableGlobalPackageReference>";
        let perhaps = ON.replace("Centrally>true", &format!("Centrally {TFM}>true"));
        let remove = "<ItemGroup><PackageReference Remove=\"g\"/></ItemGroup>";
        for (props, items, project, last, want) in [
            (ON, G, "", "", vec!["g 1"]),
            ("", G, "", "", vec![]),
            (NOT, G, "", "", vec![]),
            (&*format!("{ON}{NOT}"), G, "", "", vec![]),
            (&perhaps, G, "", "", vec!["g 1 ?"]),
            (ON, G, remove, "", vec!["g 1"]),
            (ON, G, "", remove, vec![]),
            // This one comes too late.
            (ON, "", "", G, vec![]),
            (
                ON,
                G,
                "",
                "<ItemGroup><PackageVersion Update=\"G\" Version=\"3\"/></ItemGroup>",
                vec!["g 3"],
            ),
            (
                ON,
                "<ItemGroup><PackageVersion Include=\"G\" Version=\"2\"/><GlobalPackageReference Include=\"G\" Version=\"1\"/></ItemGroup>",
                "",
                "",
                vec!["g 2"],
            ),
            (
                ON,
                "<ItemGroup><GlobalPackageReference Include=\"G\" Version=\"1\" VersionOverride=\"4\"/></ItemGroup>",
                "",
                "",
                vec!["g 4"],
            ),
        ] {
            let app = format!("<Project Sdk=\"Microsoft.NET.Sdk\">{project}</Project>");
            let central =
                format!("<Project><PropertyGroup>{props}</PropertyGroup>{items}</Project>");
            let last = format!("<Project>{last}</Project>");
            let files = [
                ("A.csproj", app.as_str()),
                ("Directory.Packages.props", central.as_str()),
                ("Directory.Build.targets", last.as_str()),
            ];
            assert_eq!(
                marked(&files, "A.csproj"),
                want,
                "{props} {items} {project} {last}"
            );
        }
    }

    /// `%2E` is a dot, in an id, a version and a path.
    #[test]
    fn an_escaped_character_is_what_it_stands_for() {
        for (items, want) in [
            (
                "<PackageReference Include=\"A%2EB\" Version=\"1%2e2\"/>",
                vec!["a.b 1.2"],
            ),
            (
                "<PackageReference Include=\"A.B;C\" Version=\"1\"/><PackageReference Remove=\"A%2EB\"/>",
                vec!["c 1"],
            ),
            (
                "<PackageReference Include=\"A\" Version=\"1\"/><PackageReference Update=\"%41\" Version=\"2\"/>",
                vec!["a 2"],
            ),
            (
                "<PackageReference Include=\"A;B\" Exclude=\"%41\" Version=\"1\"/>",
                vec!["b 1"],
            ),
            (
                "<PackageReference Include=\"A\" Version=\"1%zz\"/>",
                vec!["a 1%zz"],
            ),
        ] {
            let text = format!("<Project><ItemGroup>{items}</ItemGroup></Project>");
            let out = run(&[file("A.csproj", &text)]);
            let rows: Vec<String> = out
                .dependencies
                .iter()
                .map(|d| {
                    format!(
                        "{} {}",
                        d.coordinate.name,
                        d.constraint.as_ref().unwrap().raw
                    )
                })
                .collect();
            assert_eq!(rows, want, "{items}");
        }
        let text = "<Project><Import Project=\"b%2Fy.props\"/></Project>";
        assert_eq!(
            marked(&[("A.csproj", text), ("b/y.props", Y)], "A.csproj"),
            ["y 1"]
        );
    }

    /// What the SDK, the engine or the command line can set is not known from
    /// the files of the repository.
    #[test]
    fn a_property_that_others_set_is_not_known() {
        for (set, condition, want) in [
            // The SDK gives it a value when the project does not.
            ("", "'$(PlatformName)' == ''", "x 1 ?"),
            // It replaces the one of the project.
            (
                "<GenerateDependencyFile>a</GenerateDependencyFile>",
                "'$(GenerateDependencyFile)' == 'a'",
                "x 1 ?",
            ),
            // Another build has another one.
            (
                "<Configuration>Debug</Configuration>",
                "'$(Configuration)' == 'Debug'",
                "x 1 ?",
            ),
            (
                "<A>$(Configuration)</A><Configuration>Debug</Configuration>",
                "'$(A)' == ''",
                "x 1 ?",
            ),
            ("<CI>false</CI>", "'$(CI)' == 'false'", "x 1 ?"),
            // The elements in a property are its value.
            ("<A><B/></A>", "'$(A)' == ''", "x 1 ?"),
            ("<A>1</A>", "'$(A)' == '1'", "x 1"),
        ] {
            let other =
                "<Project><PropertyGroup><PlatformName>a</PlatformName></PropertyGroup></Project>";
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>{set}</PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"1\" Condition=\"{condition}\"/></ItemGroup></Project>"
            );
            let files = [("A.csproj", text.as_str()), ("b/o.props", other)];
            assert_eq!(marked(&files, "A.csproj"), [want], "{set} {condition}");
        }
        let text = "<Project><PropertyGroup><Configuration>Debug</Configuration></PropertyGroup><ItemGroup><PackageReference Include=\"X.$(Configuration)\" Version=\"1\"/></ItemGroup></Project>";
        assert_eq!(read(&[("A.csproj", text)], "A.csproj"), (vec![], true));
        let names: Vec<&str> = SDK_PROPERTIES.lines().collect();
        assert!(names.is_sorted());
        assert!(names.iter().all(|n| *n == n.to_ascii_lowercase()));
    }

    /// The files that the SDK imports because a property names them.
    #[test]
    fn a_file_that_the_sdk_imports_by_a_property_is_noted() {
        for (body, noted) in [
            (
                "<PropertyGroup><CustomAfterMicrosoftCommonTargets>eng/x.targets</CustomAfterMicrosoftCommonTargets></PropertyGroup>",
                true,
            ),
            (
                "<PropertyGroup><CustomAfterMicrosoftCommonTargets></CustomAfterMicrosoftCommonTargets></PropertyGroup>",
                false,
            ),
            (
                "<PropertyGroup><LanguageTargets>$(MSBuildToolsPath)\\Microsoft.CSharp.targets</LanguageTargets></PropertyGroup>",
                false,
            ),
        ] {
            let text = format!("<Project>{body}</Project>");
            assert_eq!(hides(&run(&[file("A.csproj", &text)])), noted, "{body}");
        }
    }

    /// An `ItemDefinitionGroup` can give the version.
    #[test]
    fn a_version_from_an_item_definition_is_not_known() {
        for (of, want) in [
            (
                "<PackageReference><Version>9</Version></PackageReference>",
                "x ... ?",
            ),
            ("<PackageReference Version=\"9\"/>", "x ... ?"),
            (
                "<PackageReference><PrivateAssets>all</PrivateAssets></PackageReference>",
                "x -",
            ),
        ] {
            let body = format!(
                "<ItemDefinitionGroup>{of}</ItemDefinitionGroup><ItemGroup><PackageReference Include=\"X\"/>\n<PackageReference Include=\"Z\" Version=\"1\"/></ItemGroup>"
            );
            assert_eq!(sdk_rows(&body, ""), [want, "z 1"], "{of}");
        }
    }

    /// What a target makes: also as the result of a task, or by an `Update`.
    #[test]
    fn a_version_or_a_package_from_a_target_is_noted() {
        for (body, want) in [
            (
                "<ItemGroup><PackageReference Update=\"X\" Version=\"2\"/></ItemGroup>",
                true,
            ),
            (
                "<ItemGroup><PackageVersion Update=\"X\" Version=\"2\"/></ItemGroup>",
                true,
            ),
            (
                "<ItemGroup><PackageReference Update=\"X\" Other=\"2\"/></ItemGroup>",
                false,
            ),
            (
                "<CreateItem Include=\"X\"><Output TaskParameter=\"Include\" ItemName=\"PackageReference\"/></CreateItem>",
                true,
            ),
            (
                "<CreateItem Include=\"X\"><Output TaskParameter=\"Include\" ItemName=\"Compile\"/></CreateItem>",
                false,
            ),
        ] {
            let text = format!("<Project><Target Name=\"T\">{body}</Target></Project>");
            assert_eq!(!told("a.csproj", &text).1.is_empty(), want, "{body}");
        }
    }

    /// A reference to a project is one path in all its spellings; one by a
    /// pattern stands for projects that are not listed.
    #[test]
    fn a_reference_to_projects_by_a_pattern_is_noted() {
        for (items, want, noted) in [
            (
                "<ProjectReference Include=\"../b/B.csproj\"/>",
                vec!["b -"],
                false,
            ),
            (
                "<ProjectReference Include=\"../*/B.csproj\"/>",
                vec![],
                true,
            ),
            ("<ProjectReference Include=\"@(Others)\"/>", vec![], true),
            (
                "<ProjectReference Include=\"../b/$(N).csproj\"/>",
                vec!["$(n) -"],
                true,
            ),
            // The name of the project is known.
            (
                "<ProjectReference Include=\"$(Dir)/b/B.csproj\"/>",
                vec!["b -"],
                false,
            ),
            (
                "<ProjectReference Include=\"../b/B.csproj\"/><ProjectReference Remove=\"..\\.\\b\\B.csproj\"/>",
                vec![],
                false,
            ),
            (
                "<ProjectReference Include=\"../b/B.csproj;../c/C.csproj\" Exclude=\"$(MSBuildThisFileDirectory)../b/B.csproj\"/>",
                vec!["c -"],
                false,
            ),
            // The pattern is of the files in the folder of the project.
            (
                "<ProjectReference Include=\"../b/B.csproj\"/><ProjectReference Remove=\"*\"/>",
                vec!["b -"],
                false,
            ),
            (
                "<PackageReference Include=\"X*\" Version=\"1\"/>",
                vec![],
                true,
            ),
        ] {
            let text = format!("<Project><ItemGroup>{items}</ItemGroup></Project>");
            let files = [
                ("a/A.csproj", text.as_str()),
                ("b/B.csproj", "<Project/>"),
                ("c/C.csproj", "<Project/>"),
            ];
            let all: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
            let out = run(&all);
            let of_a = out.dependencies.iter().filter(|d| d.module == ModuleIdx(0));
            let rows: Vec<String> = of_a.map(|d| format!("{} -", d.coordinate.name)).collect();
            assert_eq!(
                (rows, hides(&out)),
                (want.iter().map(|r| r.to_string()).collect(), noted),
                "{items}"
            );
        }
        // Two projects of one name on one line are two references.
        let same =
            "<Project><PropertyGroup><AssemblyName>S</AssemblyName></PropertyGroup></Project>";
        let text = "<Project><ItemGroup><ProjectReference Include=\"b/B.csproj;c/C.csproj\"/></ItemGroup></Project>";
        let out = run(&[
            file("A.csproj", text),
            file("b/B.csproj", same),
            file("c/C.csproj", same),
        ]);
        assert_eq!(out.dependencies.len(), 2);
    }

    /// A file behind a link, in a submodule, or with a name in other letters.
    #[test]
    fn a_shared_file_that_is_elsewhere_is_noted() {
        let snapshot = snap();
        let with = |text: &str, link: &str, module: &str| {
            let files = [file("a/A.csproj", text), file("Directory.Build.props", Y)];
            let gitlinks = [crate::parser::Gitlink {
                path: module.into(),
                is_text: true,
                commit: "c".repeat(40),
            }];
            hides(&PythonDotnetParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &[],
                gitlinks: &gitlinks,
                symlinks: &[link.to_string()],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            }))
        };
        const IMPORT: &str = "<Project><Import Project=\"../ext/x.props\" Condition=\"Exists('../ext/x.props')\"/></Project>";
        assert!(!with(IMPORT, "other", "more"));
        assert!(with(IMPORT, "ext", "more"));
        assert!(with(IMPORT, "other", "ext"));
        assert!(!with("<Project/>", "other", "more"));
        assert!(with("<Project/>", "a/Directory.Build.props", "more"));
        // Not every system finds it.
        for name in ["directory.build.props", "Directory.Build.props"] {
            let sure = name.starts_with('D');
            let want = if sure { "y 1" } else { "y 1 ?" };
            assert_eq!(
                marked(&[("a/A.csproj", "<Project/>"), (name, Y)], "a/A.csproj"),
                [want]
            );
            let text = format!(
                "<Project><Import Project=\"{}\"/></Project>",
                "../Directory.Build.props"
            );
            let files = [
                ("a/A.csproj", text.as_str()),
                (name, Y),
                ("a/Directory.Build.props", "<Project/>"),
            ];
            assert_eq!(marked(&files, "a/A.csproj"), [want]);
        }
    }

    /// Several items that change one reference, in order.
    #[test]
    fn repeated_updates_count_in_their_order() {
        let up = |rest: &str| format!("<PackageReference Update=\"X\" {rest}/>");
        const X: &str = "<PackageReference Include=\"X\" Version=\"1\"/>";
        for (updates, want) in [
            (up("Version=\"2\"") + &up("Version=\"3\""), "x 3"),
            (
                up("Version=\"2\"") + &up(&format!("Version=\"3\" {TFM}")),
                "x 2 || 3 ?",
            ),
            (
                up(&format!("Version=\"2\" {TFM}")) + &up("Version=\"3\""),
                "x 3",
            ),
            (up("Version=\"2\"") + &up("PrivateAssets=\"all\""), "x 2"),
            (
                up("Version=\"2\"") + "<PackageReference Update=\"*\" PrivateAssets=\"all\"/>",
                "x 2",
            ),
            (
                up("Version=\"2\"") + "<PackageReference Update=\"*\" Version=\"3\"/>",
                "x 2 || ... ?",
            ),
        ] {
            assert_eq!(
                sdk_rows(&format!("<ItemGroup>{X}{updates}</ItemGroup>"), ""),
                [want],
                "{updates}"
            );
        }
        // Before the item they change nothing.
        let body = format!("<ItemGroup>{}{X}</ItemGroup>", up("Version=\"2\""));
        assert_eq!(sdk_rows(&body, ""), ["x 1"]);
        // Which of the assets are used: the last one that is given.
        let scope = |updates: &str| {
            let text = format!("<Project><ItemGroup>{X}{updates}</ItemGroup></Project>");
            run(&[file("A.csproj", &text)]).dependencies[0].scope
        };
        let (all, none) = (up("PrivateAssets=\"all\""), up("PrivateAssets=\"none\""));
        assert_eq!(scope(&format!("{none}{all}")), Scope::Build);
        assert_eq!(scope(&format!("{all}{none}")), Scope::Compile);
        // One for all packages leaves open what a user of the package gets.
        let published = |updates: &str| {
            let text = format!("<Project><ItemGroup>{X}{updates}</ItemGroup></Project>");
            let mut out = run(&[file("A.csproj", &text)]);
            out.dependencies.remove(0).published
        };
        let blanket = all.replace("\"X\"", "\"*\"");
        assert_ne!(published(&blanket), published(""));
        assert_eq!(
            published("<PackageReference Update=\"*\" Other=\"1\"/>"),
            published("")
        );
    }

    /// Whether the versions are central hangs on a file that was read, and on
    /// no import that was not followed.
    #[test]
    fn the_central_versions_are_used_as_far_as_that_is_known() {
        const ON: &str = "<PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>";
        const X: &str = "<ItemGroup><PackageVersion Include=\"X\" Version=\"2\"/></ItemGroup>";
        let gone = "<Import Project=\"$(Gone)/x.props\"/>";
        let file_of = |p: &str| format!("<Project>{p}</Project>");
        for (props, central, version, want) in [
            (ON, Some(X), "", "x 2"),
            (ON, None, "Version=\"1\"", "x 1"),
            // The file switches itself off, but was read.
            (
                "",
                Some(&*format!(
                    "{ON}<PropertyGroup><ImportDirectoryPackagesProps>false</ImportDirectoryPackagesProps></PropertyGroup>{X}"
                )),
                "Version=\"1\"",
                "x 1",
            ),
            (
                "",
                Some(&*format!(
                    "{ON}<PropertyGroup><ImportDirectoryPackagesProps>false</ImportDirectoryPackagesProps></PropertyGroup>{X}"
                )),
                "",
                "x 2 ?",
            ),
            // Without the file NuGet does not look at it.
            (&*format!("{ON}{X}"), None, "", "x 2 ?"),
            (&*format!("{ON}{X}"), None, "Version=\"1\"", "x 1"),
            (X, Some(""), "", "x 2 ?"),
            (gone, Some(X), "", "x 2 ?"),
            (gone, Some(X), "Version=\"1\"", "x 1 ?"),
            ("", Some(X), "Version=\"1\"", "x 1"),
            (gone, Some(&*format!("{ON}{X}")), "", "x 2"),
            // Only a file that was not followed can have set the default.
            (
                &*format!(
                    "{gone}<PropertyGroup><V Condition=\"'$(V)' == ''\">1</V></PropertyGroup>"
                ),
                None,
                "Version=\"$(V)\"",
                "x 1 ?",
            ),
        ] {
            let app = file_of(&format!(
                "<ItemGroup><PackageReference Include=\"X\" {version}/></ItemGroup>"
            ));
            let props = file_of(props);
            let central = central.map(file_of);
            let mut files = vec![
                ("A.csproj", app.as_str()),
                ("Directory.Build.props", props.as_str()),
            ];
            files.extend(central.as_deref().map(|c| ("Directory.Packages.props", c)));
            assert_eq!(marked(&files, "A.csproj"), [want], "{props} {central:?}");
        }
    }

    /// The parent folder of a path that is known, and the path of a file above,
    /// as the value of a property.
    #[test]
    fn a_folder_or_a_file_above_is_a_value() {
        for (value, rest) in [
            (
                "$([System.IO.Directory]::GetParent($(MSBuildThisFileDirectory)).Parent.FullName)",
                "/eng/y.props",
            ),
            (
                "$([System.IO.Directory]::GetParent('$(MSBuildThisFileDirectory)').FullName)",
                "/../eng/y.props",
            ),
            (
                "$([MSBuild]::GetPathOfFileAbove('y2.props', '$(MSBuildThisFileDirectory)'))",
                "",
            ),
        ] {
            let text = format!(
                "<Project><PropertyGroup><P>{value}</P></PropertyGroup><Import Project=\"$(P){rest}\" Condition=\"'$(P)' != ''\"/></Project>"
            );
            let files = [
                ("a/A.csproj", text.as_str()),
                ("eng/y.props", Y),
                ("y2.props", Y),
            ];
            assert_eq!(
                read(&files, "a/A.csproj"),
                (vec!["y 1".to_string()], false),
                "{value}"
            );
        }
        let text = "<Project><PropertyGroup><P>$([MSBuild]::GetPathOfFileAbove('no.props'))</P></PropertyGroup><Import Project=\"$(P)\" Condition=\"'$(P)' != ''\"/></Project>";
        assert_eq!(read(&[("a/A.csproj", text)], "a/A.csproj"), (vec![], false));
    }

    /// The rows of F# projects, as MSBuild (SDK 10.0.116) gives them with
    /// `-t:CollectPackageReferences`. The version is that of the SDK unless
    /// the project says another.
    #[test]
    fn the_sdk_adds_the_core_library_of_fsharp() {
        let sdk = |body: &str| format!("<Project Sdk=\"Microsoft.NET.Sdk\">{body}</Project>");
        let refs = |r: &str| sdk(&format!("<ItemGroup>{r}</ItemGroup>"));
        let set = |n: &str, v: &str| format!("<PropertyGroup><{n}>{v}</{n}></PropertyGroup>");
        let off = "DisableImplicitFSharpCoreReference";
        let update = "<PackageReference Update=\"FSharp.Core\" Version=\"6.0.1\"/>";
        let in_files = |body: &str| format!("<Project><ItemGroup>{body}</ItemGroup></Project>");
        let central = set("ManagePackageVersionsCentrally", "true");
        let packages = format!(
            "<Project>{central}<ItemGroup><PackageVersion Include=\"FSharp.Core\" Version=\"7.0.0\"/></ItemGroup></Project>"
        );
        let none = String::new();
        // The project, and what stands in the props, targets and packages.
        for (project, props, targets, packages, want) in [
            (sdk(""), &none, &none, &none, &["fsharp.core -"][..]),
            (refs(update), &none, &none, &none, &["fsharp.core 6.0.1"]),
            (
                sdk(""),
                &none,
                &in_files(update),
                &none,
                &["fsharp.core 6.0.1"],
            ),
            // It stands before the packages of the SDK.
            (sdk(""), &in_files(update), &none, &none, &["fsharp.core -"]),
            (
                refs(
                    "<PackageReference Update=\"FSharp.Core\" Version=\"6.0.1\" Condition=\"'$(TargetFramework)' == 'net10.0'\"/>",
                ),
                &none,
                &none,
                &none,
                &["fsharp.core 6.0.1 ?"],
            ),
            (
                sdk(&set("FSharpCoreImplicitPackageVersion", "5.0.0")),
                &none,
                &none,
                &none,
                &["fsharp.core 5.0.0"],
            ),
            (sdk(&set(off, "true")), &none, &none, &none, &[]),
            (
                sdk(""),
                &format!("<Project>{}</Project>", set(off, "True")),
                &none,
                &none,
                &[],
            ),
            (
                refs(
                    "<PackageReference Remove=\"FSharp.Core\"/><PackageReference Include=\"FSharp.Core\" Version=\"6.0.0\"/>",
                ),
                &none,
                &none,
                &none,
                &["fsharp.core 6.0.0"],
            ),
            // With central versions it is off, unless the project says so.
            (sdk(""), &none, &none, &packages, &[]),
            (
                refs("<PackageReference Include=\"FSharp.Core\"/>"),
                &none,
                &none,
                &packages,
                &["fsharp.core 7.0.0"],
            ),
            (
                sdk(&set(off, "false")),
                &none,
                &none,
                &packages,
                &["fsharp.core -"],
            ),
            (sdk(&central), &none, &none, &none, &["fsharp.core -"]),
            // One without an SDK has none of it.
            ("<Project/>".to_string(), &none, &none, &none, &[]),
        ] {
            let mut files = vec![("App.fsproj", project.as_str())];
            for (name, text) in [
                ("Directory.Build.props", props),
                ("Directory.Build.targets", targets),
                ("Directory.Packages.props", packages),
            ] {
                if !text.is_empty() {
                    files.push((name, text));
                }
            }
            let (rows, hides) = read(&files, "App.fsproj");
            assert_eq!(rows, want, "{files:?}");
            assert!(!hides, "{files:?}");
        }
        assert_eq!(marked(&[("App.csproj", &sdk(""))], "App.csproj"), [""; 0]);
        // A framework without tuples.
        for (tfm, tuple) in [
            ("net461", true),
            ("net47", true),
            ("net471", false),
            ("net472", false),
            ("net8.0;netstandard1.6", true),
        ] {
            let text = sdk(&set("TargetFrameworks", tfm));
            let rows = project(&[("App.fsproj", &text)], "App.fsproj").0;
            assert_eq!(
                rows.contains(&"system.valuetuple -".to_string()),
                tuple,
                "{tfm}"
            );
        }
    }

    /// A note on a file in a folder that an answer leaves out is also one on
    /// the project that imports the file.
    #[test]
    fn a_note_on_an_imported_file_reaches_the_project() {
        let notes = |files: &[(&str, &str)]| -> Vec<String> {
            let all: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
            let out = run(&all);
            let of = |d: &&Diagnostic| d.message.starts_with(not_in_full::PREFIX);
            let mut at: Vec<String> = out
                .diagnostics
                .iter()
                .filter(of)
                .map(|d| d.provenance.path.clone())
                .collect();
            at.dedup();
            at
        };
        let odd = "<Project><ItemGroup><PackageReference Include=\"$([System.String]::Copy('Y'))\" Version=\"1\"/></ItemGroup></Project>";
        let target = "<Project><Target Name=\"T\"><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup></Target></Project>";
        for dir in [".build", ".nuget", "vendor", "tests", "docs", "samples"] {
            let path = format!("{dir}/c.props");
            for text in [odd, target] {
                let project =
                    |from: &str| format!("<Project><Import Project=\"{from}\"/></Project>");
                let direct = project(&format!("../{path}"));
                let at = notes(&[("src/App.csproj", &direct), (&path, text)]);
                assert!(at.contains(&"src/App.csproj".to_string()), "{path}: {at:?}");
                // Over another file, and each of two projects.
                let at = notes(&[
                    ("src/A.csproj", "<Project/>"),
                    ("src/B.csproj", "<Project/>"),
                    ("Directory.Build.props", &project(&path)),
                    (&path, text),
                ]);
                for p in ["src/A.csproj", "src/B.csproj"] {
                    assert!(at.contains(&p.to_string()), "{path}: {at:?}");
                }
            }
            // Nothing is hidden: no note.
            let whole = format!("<Project><Import Project=\"../{path}\"/></Project>");
            assert!(!read(&[("src/App.csproj", &whole), (&path, Y)], "src/App.csproj").1);
        }
    }

    /// Files are read whatever the case of their names is, and one that is
    /// named in another case is there only perhaps.
    #[test]
    fn the_case_of_a_name_hides_nothing() {
        for (project, import, other, want) in [
            ("App.CSPROJ", "a.props", "a.props", "y 1"),
            ("App.csproj", "A.PROPS", "A.PROPS", "y 1"),
            ("App.csproj", "a.Targets", "a.Targets", "y 1"),
            ("App.csproj", "eng/*.props", "eng/A.PROPS", "y 1 ?"),
            ("App.csproj", "eng/*.PROPS", "eng/a.props", "y 1 ?"),
            ("App.csproj", "Eng/*.props", "eng/a.props", "y 1 ?"),
            ("App.csproj", "A.props", "a.PROPS", "y 1 ?"),
        ] {
            let text = format!(
                "<Project><Import Project=\"{import}\" Condition=\"Exists('{import}')\"/><Import Project=\"{import}\"/></Project>"
            );
            let (rows, hides) = read(&[(project, &text), (other, Y)], project);
            assert_eq!(rows, [want], "{project} {import} {other}");
            assert!(!hides, "{project} {import} {other}");
        }
        let config = "<packages><package id=\"Y\" version=\"1.0.0\"/></packages>";
        let out = run(&[file("Packages.Config", config)]);
        assert_eq!(out.dependencies.len(), 1);
        let lock = r#"{"version": 1, "dependencies": {"net8.0": {"Y": {"type": "Direct", "resolved": "1.0.0"}}}}"#;
        let out = run(&[file("Packages.Lock.json", lock)]);
        assert_eq!(out.dependencies.len(), 1);
    }

    /// The toolset imports `App.csproj.user`, before `Directory.Build.targets`,
    /// and what stands in `obj` by the name of the project.
    #[test]
    fn the_files_beside_a_project_are_read() {
        let project = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup></Project>";
        let set = |v: &str| format!("<Project><PropertyGroup><V>{v}</V></PropertyGroup></Project>");
        let rows = |files: &[(&str, &str)]| {
            let mut all = vec![("App.csproj", project)];
            all.extend(files);
            read(&all, "App.csproj")
        };
        let (two, three) = (set("2"), set("3"));
        assert_eq!(
            rows(&[("App.csproj.user", &two)]),
            (vec!["x 2".into()], false)
        );
        assert_eq!(
            rows(&[
                ("App.csproj.user", &two),
                ("Directory.Build.targets", &three)
            ])
            .0,
            ["x 3"]
        );
        assert_eq!(
            rows(&[("App.csproj.user", Y), ("V.props", &two)]).0,
            ["x $(V) ?", "y 1"]
        );
        // That of another project is not its own.
        assert_eq!(rows(&[("Other.csproj.user", Y)]).0, ["x $(V) ?"]);
        assert!(
            rows(&[(
                "App.csproj.user",
                "<Project><Import Project=\"$(Z)\"/></Project>"
            )])
            .1
        );
        // A restore leaves these out, and writes those of NuGet again.
        assert_eq!(
            rows(&[("obj/App.csproj.x.props", Y)]).0,
            ["x $(V) ?", "y 1 ?"]
        );
        assert_eq!(
            rows(&[("obj/App.csproj.x.targets", Y)]).0,
            ["x $(V) ?", "y 1 ?"]
        );
        assert_eq!(
            rows(&[("obj/App.csproj.nuget.g.props", Y)]),
            (vec!["x $(V) ?".into()], false)
        );
    }

    /// A file that is there and could not be read is not one that is missing.
    #[test]
    fn a_file_that_does_not_parse_is_not_taken_for_nothing() {
        let broken =
            "<Project><ItemGroup><PackageReference Include=\"Y\" Version=\"1\"/></ItemGroup>";
        let read = |files: &[(&str, &[u8])]| {
            let source = |(p, b): &(&str, &[u8])| SourceFile {
                bytes: b.to_vec(),
                ..file(p, "")
            };
            let out = run(&files.iter().map(source).collect::<Vec<_>>());
            let mut all = out.diagnostics.iter();
            let noted = all.any(|d| {
                d.provenance.path == "src/App.csproj" && d.message == not_in_full::IMPORTED
            });
            (noted, out.dependencies.len())
        };
        let guarded = b"<Project><Import Project=\"../.b/a.props\" Condition=\"Exists('../.b/a.props')\"/></Project>";
        let wide: Vec<u8> = Y.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for text in [broken.as_bytes(), &wide] {
            assert!(read(&[("src/App.csproj", guarded), (".b/a.props", text)]).0);
            // The one above it does not count in its place.
            let files: [(&str, &[u8]); 3] = [
                ("src/App.csproj", b"<Project Sdk=\"Microsoft.NET.Sdk\"/>"),
                ("src/Directory.Build.props", text),
                ("Directory.Build.props", Y.as_bytes()),
            ];
            assert_eq!(read(&files).1, 0);
        }
        assert!(!read(&[("src/App.csproj", guarded)]).0);
    }

    /// `MatchOnMetadata` takes away what has the same metadata, and not all.
    #[test]
    fn a_remove_by_metadata_leaves_the_items() {
        let refs = |r: &str| {
            format!("<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup>{r}</ItemGroup></Project>")
        };
        let x = "<PackageReference Include=\"X\" Version=\"1\"/>";
        let all = "<PackageReference Remove=\"@(PackageReference)\"";
        let by = refs(&format!("{x}{all} MatchOnMetadata=\"Nope\"/>"));
        assert_eq!(marked(&[("App.csproj", &by)], "App.csproj"), ["x 1 ?"]);
        let plain = refs(&format!("{x}{all}/>"));
        assert_eq!(marked(&[("App.csproj", &plain)], "App.csproj"), [""; 0]);
    }

    /// A package that the SDK adds for some frameworks has a row where the
    /// project gives it a version.
    #[test]
    fn an_update_of_a_package_of_the_sdk_is_a_row() {
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Update=\"NETStandard.Library\" Version=\"2.0.1\"/><PackageReference Update=\"Other\" Version=\"1\"/></ItemGroup></Project>";
        assert_eq!(
            marked(&[("App.csproj", text)], "App.csproj"),
            ["netstandard.library 2.0.1 ?"]
        );
    }

    /// A value that uses itself does not grow without an end.
    #[test]
    fn a_value_that_doubles_is_not_known() {
        let twice = "<A>$(A)$(A)</A>".repeat(24);
        let text = format!(
            "<Project><PropertyGroup><A>ab</A>{twice}</PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"$(A)\"/><PackageReference Include=\"$(A)\" Version=\"1\"/></ItemGroup></Project>"
        );
        let out = run(&[file("App.csproj", &text)]);
        let version = |d: &Dependency| d.constraint.as_ref().map_or(0, |c| c.raw.len());
        assert_eq!(out.dependencies.len(), 1);
        assert!(version(&out.dependencies[0]) <= MAX_ID);
        assert!(hides(&out));
        // Nor do calls in calls go deeper than the stack.
        let n = 8_000;
        let deep = format!(
            "{}'a'{}",
            "$([System.IO.Path]::Combine(".repeat(n),
            "))".repeat(n)
        );
        let text = format!("<Project><Import Project=\"{deep}\"/></Project>");
        assert!(hides(&run(&[file("App.csproj", &text)])));
    }

    /// There is an end to the work of one snapshot, and every project that
    /// was not evaluated to the end says so.
    #[test]
    fn projects_over_the_most_work_are_noted() {
        let shared: String = (0..200).map(|i| format!("<P{i}>{i}</P{i}>")).collect();
        let shared = format!("<Project><PropertyGroup>{shared}</PropertyGroup></Project>");
        let project = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\" Version=\"1\"/></ItemGroup></Project>";
        let mut files = vec![file("Directory.Build.props", &shared)];
        files.extend((0..60).map(|i| file(&format!("p{i}/P{i}.csproj"), project)));
        let limits = |max_steps| Limits {
            max_steps,
            ..Limits::DEFAULT
        };
        let cut = |max: usize| {
            let mut out = None;
            let steps = crate::work::steps_of(|| out = Some(run_with(&files, &limits(max))));
            let out = out.unwrap();
            let is = |d: &&Diagnostic| d.message == not_in_full::WORK;
            let noted = out.diagnostics.iter().filter(is).count();
            // A row that is there may be another one in the build.
            let rows = out
                .dependencies
                .iter()
                .filter(|d| d.constraint.as_ref().is_some_and(|c| c.parsed))
                .count();
            assert_eq!(rows + noted, 60, "{max}");
            assert_eq!(out.modules.len(), 60);
            (noted, steps)
        };
        assert_eq!(cut(Limits::DEFAULT.max_steps).0, 0);
        let (noted, steps) = cut(5_000);
        assert!(noted > 30, "{noted}");
        assert!(steps < 12_000, "{steps}");
    }

    /// The packages that `dotnet restore` (SDK 8.0.428, 9.0.321, 10.0.116,
    /// 10.0.405 and 11.0.101) puts in the `project.assets.json` of a project
    /// with these properties: those that the SDK references, and those it
    /// downloads other than its own reference assemblies and hosts. `!` stands
    /// for a note on the project, and `?` for a row that is not certain: the
    /// SDK decides, or what is not known here.
    #[test]
    fn the_packages_that_the_sdk_adds_have_a_row_or_a_note() {
        const WEB: &str = "Microsoft.NET.Sdk.Web";
        const WASM: &str = "Microsoft.NET.Sdk.BlazorWebAssembly";
        const SDK: &str = "Microsoft.NET.Sdk";
        let ten = "<TargetFramework>net10.0</TargetFramework>";
        let exe = "<OutputType>Exe</OutputType>";
        let on = |name: &str| format!("{ten}<{name}>true</{name}>");
        let on_exe = |name: &str| format!("{exe}{}", on(name));
        let one = |tfm: &str| format!("<TargetFramework>{tfm}</TargetFramework>");
        let several = |all: &str| format!("<TargetFrameworks>{all}</TargetFrameworks>");
        const TRIM: &str = "microsoft.net.illink.tasks -";
        const TRIM_OLD: [&str; 2] = [
            "microsoft.net.illink.analyzers - ?",
            "microsoft.net.illink.tasks - ?",
        ];
        const REFS: &str = "microsoft.netframework.referenceassemblies - ?";
        let baseline = "<PackageId>Me</PackageId><EnablePackageValidation>true</EnablePackageValidation><PackageValidationBaselineVersion>1.2.0</PackageValidationBaselineVersion>";
        for (sdk, body, want) in [
            // Plain projects have nothing.
            (SDK, ten.to_string(), &[][..]),
            (SDK, format!("{ten}{exe}"), &[]),
            (SDK, one("net8.0"), &[]),
            (SDK, one("net8.0-windows"), &[]),
            (SDK, several("net8.0;net9.0;netstandard2.1"), &[]),
            (WEB, ten.into(), &[]),
            ("Microsoft.NET.Sdk.Worker", ten.into(), &[]),
            (SDK, on("PackAsTool"), &[]),
            (SDK, on("EnablePackageValidation"), &[]),
            // The framework itself.
            (SDK, one("netstandard2.0"), &["netstandard.library -"]),
            (SDK, one("NetStandard1.3"), &["netstandard.library -"]),
            (SDK, one("netcoreapp2.1"), &["microsoft.netcore.app -"]),
            (SDK, one("netcoreapp3.1"), &[]),
            (
                SDK,
                format!("{}<RuntimeFrameworkVersion>2.1.30</RuntimeFrameworkVersion>", one("netcoreapp2.1")),
                &["microsoft.netcore.app 2.1.30"],
            ),
            (
                SDK,
                format!("{}<NETStandardImplicitPackageVersion>2.0.1</NETStandardImplicitPackageVersion>", one("netstandard2.0")),
                &["netstandard.library 2.0.1"],
            ),
            (
                SDK,
                "<TargetFrameworkIdentifier>.NETStandard</TargetFrameworkIdentifier><TargetFrameworkVersion>v2.0</TargetFrameworkVersion>".into(),
                &["netstandard.library -"],
            ),
            (
                SDK,
                format!("{}<DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>", one("netstandard2.0")),
                &[],
            ),
            (SDK, one("net472"), &[REFS]),
            (
                SDK,
                format!("{}<AutomaticallyUseReferenceAssemblyPackages>false</AutomaticallyUseReferenceAssemblyPackages>", one("net48")),
                &[],
            ),
            (
                SDK,
                several("net8.0;netstandard2.0"),
                &["netstandard.library - ?"],
            ),
            // Trimming and native code.
            (SDK, on("IsTrimmable"), &[TRIM]),
            (SDK, on("IsAotCompatible"), &[TRIM]),
            (SDK, on("EnableTrimAnalyzer"), &[TRIM]),
            (SDK, on("EnableAotAnalyzer"), &[TRIM]),
            (SDK, on("EnableSingleFileAnalyzer"), &[TRIM]),
            (SDK, on_exe("PublishTrimmed"), &["!", TRIM]),
            (SDK, on_exe("PublishSingleFile"), &["!", TRIM]),
            (
                SDK,
                format!("{}<EnableSingleFileAnalyzer>false</EnableSingleFileAnalyzer>", on("PublishSingleFile")),
                &[],
            ),
            (SDK, format!("{ten}<IsTrimmable>false</IsTrimmable>"), &[]),
            (
                SDK,
                format!("{}<IsTrimmable>true</IsTrimmable>", one("netstandard2.0")),
                &["netstandard.library -"],
            ),
            (
                SDK,
                format!("{}<IsTrimmable>true</IsTrimmable>", one("net6.0")),
                &TRIM_OLD,
            ),
            (
                SDK,
                on_exe("PublishAot"),
                &["!", "microsoft.dotnet.ilcompiler -", TRIM],
            ),
            // Packages for one platform.
            (SDK, on_exe("PublishReadyToRun"), &["!"]),
            (SDK, on_exe("SelfContained"), &["!"]),
            (SDK, on("SelfContained"), &[]),
            (
                SDK,
                format!("{ten}{exe}<RuntimeIdentifier>win-x64</RuntimeIdentifier>"),
                &["!"],
            ),
            (
                SDK,
                format!("{ten}<RuntimeIdentifier>win-x64</RuntimeIdentifier>"),
                &[],
            ),
            (
                SDK,
                format!("{ten}<RuntimeIdentifiers>win-x64;osx-x64</RuntimeIdentifiers>"),
                &["!"],
            ),
            (
                SDK,
                format!("{}<RuntimeIdentifiers>win-x64</RuntimeIdentifiers>", one("netstandard2.0")),
                &["netstandard.library -"],
            ),
            (
                SDK,
                format!("{ten}<PackAsToolShimRuntimeIdentifiers>win-x64</PackAsToolShimRuntimeIdentifiers>"),
                &["!"],
            ),
            (
                SDK,
                one("net8.0-windows10.0.19041.0"),
                &["microsoft.windows.sdk.net.ref -"],
            ),
            (SDK, one("net9.0-android"), &["!"]),
            (SDK, one("net10.0-browser"), &[]),
            (
                SDK,
                format!("{ten}<PublishProfile>Server</PublishProfile>"),
                &["!"],
            ),
            (
                SDK,
                format!("{ten}<PublishProfile>DefaultContainer</PublishProfile>"),
                &[],
            ),
            (SDK, on("UseMaui"), &["!"]),
            // Programs for the browser.
            (
                WASM,
                one("net8.0"),
                &[
                    TRIM,
                    "microsoft.net.sdk.webassembly.pack -",
                    "microsoft.netcore.app.runtime.mono.browser-wasm -",
                ],
            ),
            (
                WASM,
                ten.into(),
                &[
                    "microsoft.dotnet.hotreload.webassembly.browser - ?",
                    TRIM,
                    "microsoft.net.sdk.webassembly.pack -",
                    "microsoft.netcore.app.runtime.mono.browser-wasm -",
                ],
            ),
            // The older package of the project.
            (SDK, format!("{ten}{baseline}"), &["me [1.2.0]"]),
            (
                SDK,
                format!("{ten}{baseline}<PackageValidationBaselineName>Old</PackageValidationBaselineName>"),
                &["old [1.2.0]"],
            ),
            (
                SDK,
                format!("{ten}{baseline}<IsPackable>false</IsPackable>"),
                &["me [1.2.0] ?"],
            ),
            (
                SDK,
                format!("{ten}{baseline}<IsTestProject>true</IsTestProject>"),
                &["me [1.2.0] ?"],
            ),
            (
                SDK,
                format!("{ten}{baseline}<PackAsTool>true</PackAsTool>"),
                &["me [1.2.0] ?"],
            ),
            (
                SDK,
                format!("{ten}{baseline}<DisablePackageBaselineValidation>true</DisablePackageBaselineValidation>"),
                &[],
            ),
            (
                SDK,
                format!("{ten}<PackageValidationBaselineVersion>1.2.0</PackageValidationBaselineVersion>"),
                &[],
            ),
            (WEB, format!("{ten}{baseline}"), &["me [1.2.0] ?"]),
            (
                "Microsoft.NET.Sdk.Worker",
                format!("{ten}{baseline}"),
                &["me [1.2.0] ?"],
            ),
            (
                "Microsoft.NET.Sdk.Worker",
                format!("{ten}{baseline}<IsPackable>true</IsPackable>"),
                &["me [1.2.0]"],
            ),
            (
                SDK,
                format!("{ten}<PackageId>Me</PackageId><EnablePackageValidation>true</EnablePackageValidation><PackageValidationBaselineVersion Condition=\"'$(Configuration)' == 'A'\">1.2.0</PackageValidationBaselineVersion>"),
                &["me [1.2.0] ?"],
            ),
            (
                SDK,
                format!("{ten}{baseline}<PackageValidationBaselineVersion Condition=\"'$(Configuration)' == 'A'\">1.3.0</PackageValidationBaselineVersion>"),
                &["me [1.2.0] || [1.3.0] ?"],
            ),
            (
                WASM,
                format!("{}{baseline}", one("net8.0")),
                &[
                    "me [1.2.0] ?",
                    TRIM,
                    "microsoft.net.sdk.webassembly.pack -",
                    "microsoft.netcore.app.runtime.mono.browser-wasm -",
                ],
            ),
            // What only the command line sets is not there.
            (
                SDK,
                format!("{ten}<TargetFramework Condition=\"'$(Leg)' != ''\">net$(Leg).0</TargetFramework><PublishAot>$(Aot)</PublishAot>"),
                &[],
            ),
            (
                SDK,
                format!("{ten}<TargetFrameworks Condition=\"'$(Leg)' != ''\">$(TargetFramework)</TargetFrameworks>"),
                &[],
            ),
            // What is not known can be any of them.
            (SDK, one("$(Unknown)"), &["!"]),
            (
                "MSTest.Sdk/3.8.3",
                one("net9.0"),
                &[
                    "!",
                    "mstest.sdk 3.8.3",
                    "mstest.testadapter 3.8.3 ?",
                    "mstest.testframework 3.8.3",
                ],
            ),
            ("Left/1.0.0", ten.into(), &["!", "left 1.0.0"]),
            (
                SDK,
                format!("{}<NETStandardImplicitPackageVersion>$(Nope)</NETStandardImplicitPackageVersion>", one("netstandard2.0")),
                &["netstandard.library -"],
            ),
            // SDK 8 takes the compiler all the same, and later ones do not.
            (
                SDK,
                format!("{}<PublishAot>true</PublishAot><EnableRuntimePackDownload>false</EnableRuntimePackDownload>", one("net8.0")),
                &["!", "microsoft.dotnet.ilcompiler - ?", "microsoft.net.illink.tasks - ?"],
            ),
            (
                "Microsoft.Build.NoTargets/3.7.134",
                ten.into(),
                &["microsoft.build.notargets 3.7.134"],
            ),
            // It takes in the .NET SDK.
            (
                "Microsoft.Build.NoTargets/3.7.134",
                one("netstandard2.0"),
                &["microsoft.build.notargets 3.7.134", "netstandard.library - ?"],
            ),
            (
                "Microsoft.Build.Traversal/4.1.82",
                one("netstandard2.0"),
                &["microsoft.build.traversal 4.1.82"],
            ),
        ] {
            let text = format!("<Project Sdk=\"{sdk}\"><PropertyGroup>{body}</PropertyGroup></Project>");
            let (mut rows, hides) = read(&[("App.csproj", &text)], "App.csproj");
            if hides {
                rows.insert(0, "!".into());
            }
            assert_eq!(rows, want, "{sdk} {body}");
        }
        // Without an SDK there is none of them.
        let old = format!(
            "<Project><PropertyGroup>{}</PropertyGroup></Project>",
            one("netstandard2.0")
        );
        assert_eq!(read(&[("App.csproj", &old)], "App.csproj"), (vec![], false));
    }

    /// What [`read`] gives for one project of `sdk`: a `!` first for a note.
    fn of_sdk_with(sdk: &str, body: &str, others: &[(&str, &str)]) -> Vec<String> {
        let text =
            format!("<Project Sdk=\"{sdk}\"><PropertyGroup>{body}</PropertyGroup></Project>");
        let mut files = vec![("App.csproj", text.as_str())];
        files.extend(others);
        let (mut rows, hides) = read(&files, "App.csproj");
        if hides {
            rows.insert(0, "!".into());
        }
        rows
    }

    /// `A=b;C=d e` as elements. `|` in a value stands for `;`.
    fn elements(all: &str) -> String {
        let all = all.split(';').filter_map(|p| p.split_once('='));
        all.map(|(k, v)| format!("<{k}>{}</{k}>", v.replace('|', ";")))
            .collect()
    }

    /// A project that has both properties is evaluated twice, and what the first
    /// time said is taken back. The second time it is said again.
    #[test]
    fn a_note_that_is_taken_back_can_be_made_again() {
        for tfm in [
            "<TargetFramework>net8.0</TargetFramework>",
            "<TargetFrameworks>net8.0;net9.0</TargetFrameworks><TargetFramework/>",
        ] {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n<PropertyGroup>{tfm}</PropertyGroup>\n<Import Project=\"$(Nope)/a.props\"/>\n</Project>"
            );
            let out = run(&[file("App.csproj", &text)]);
            let on_import = out
                .diagnostics
                .iter()
                .filter(|d| d.provenance.line == Some(3));
            assert_eq!(on_import.count(), 1, "{tfm} {:?}", out.diagnostics);
        }
    }

    /// A target framework is read as NuGet does: without a dot each digit is
    /// a number, so `net10` is not .NET 10.
    #[test]
    fn a_target_framework_is_read_as_nuget_does() {
        const STD: &[&str] = &["netstandard.library -"];
        const APP: &[&str] = &["microsoft.netcore.app -"];
        const TRIM: &[&str] = &["microsoft.net.illink.tasks -"];
        const OLD: &[&str] = &[
            "microsoft.net.illink.analyzers - ?",
            "microsoft.net.illink.tasks - ?",
        ];
        const REFS: &[&str] = &["microsoft.netframework.referenceassemblies - ?"];
        const NOTE: &[&str] = &["!"];
        for (all, want) in [
            (
                "netstandard20 netstandard2.0 netstandard2 netstandard1.6",
                STD,
            ),
            (
                "netstandard16 netstandard13 NetStandard20 netstandard2.0.0",
                STD,
            ),
            ("netstandard21 netstandard2.1", &[][..]),
            ("netcoreapp21 netcoreapp2.1 netcoreapp20 netcoreapp11", APP),
            (
                "netcoreapp31 netcoreapp3.1 netcoreapp30 net50 net5 net5.0 net60 net6.0",
                OLD,
            ),
            (
                "net80 net8 net8.0 net90 net9 net9.0 net10.0 net11.0 net8.0-windows",
                TRIM,
            ),
            (
                "net10 net11 net100 net48 net4.8 net472 net35 net45 net403 net4",
                REFS,
            ),
            // An SDK in a package gives these a meaning.
            (
                "uap10.0 monoandroid90 tizen40 net netstandard net8.x net472123",
                NOTE,
            ),
        ] {
            for tfm in all.split(' ') {
                let body = elements(&format!("TargetFramework={tfm};IsTrimmable=true"));
                assert_eq!(of_sdk_with("Microsoft.NET.Sdk", &body, &[]), want, "{tfm}");
            }
        }
        // By its long name. Beside a short one it is not known which counts.
        for (body, want) in [
            (
                "TargetFrameworkIdentifier=.NETStandard;TargetFrameworkVersion=v2.0",
                STD,
            ),
            (
                "TargetFrameworkIdentifier=.NETCoreApp;TargetFrameworkVersion=v2.1",
                APP,
            ),
            (
                "TargetFrameworkIdentifier=.NETCoreApp;TargetFrameworkVersion=v10.0",
                TRIM,
            ),
            (
                "TargetFrameworkIdentifier=.NETFramework;TargetFrameworkVersion=v4.8",
                REFS,
            ),
            ("TargetFrameworkIdentifier=.NETStandard", NOTE),
            (
                "TargetFrameworkIdentifier=MonoAndroid;TargetFrameworkVersion=v9.0",
                NOTE,
            ),
            // A part of a framework is that framework.
            ("TargetFramework=net40-client", REFS),
            ("TargetFramework=net48;TargetFrameworkProfile=Full", REFS),
            ("TargetFramework=net8.0;TargetFrameworkProfile=Full", TRIM),
        ] {
            let body = elements(&format!("{body};IsTrimmable=true"));
            assert_eq!(of_sdk_with("Microsoft.NET.Sdk", &body, &[]), want, "{body}");
        }
        let both = elements(
            "TargetFramework=net8.0;TargetFrameworkIdentifier=.NETStandard;TargetFrameworkVersion=v2.0",
        );
        assert!(of_sdk_with("Microsoft.NET.Sdk", &both, &[]).contains(&"!".to_string()));
    }

    /// The SDK adds `Microsoft.NET.ILLink.Tasks` for a single file only with
    /// the analyzer for it, which has a default in C# and Visual Basic from
    /// analysis level 5 on.
    #[test]
    fn the_analyzer_for_a_single_file_has_its_default_in_some_languages() {
        const ROW: Option<bool> = Some(true);
        const NO: Option<bool> = Some(false);
        const IF: &str = "Condition=\"'$(Configuration)' == 'A'\"";
        let row = |file: &str, body: &str, items: &str| {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>{body}</PropertyGroup>{items}</Project>"
            );
            let (rows, hides) = read(&[(file, &text)], file);
            assert!(!hides, "{file} {text}");
            let name = "microsoft.net.illink.tasks -";
            match rows.iter().find_map(|r| r.strip_prefix(name)) {
                None => NO,
                Some("") => ROW,
                Some(_) => None,
            }
        };
        for (file, body, want) in [
            ("A.csproj", "PublishSingleFile=true", ROW),
            ("A.vbproj", "PublishSingleFile=true", ROW),
            ("A.fsproj", "PublishSingleFile=true", NO),
            ("A.fsproj", "EnableSingleFileAnalyzer=true", ROW),
            ("A.fsproj", "PublishTrimmed=true", ROW),
            ("A.fsproj", "IsTrimmable=true", ROW),
            ("A.fsproj", "IsAotCompatible=true", ROW),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=none", NO),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevel=None-all",
                NO,
            ),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=4.0", NO),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=4", NO),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=5", ROW),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=10.0", ROW),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevel=5-minimum",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevel=latest",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevel=Preview-all",
                ROW,
            ),
            ("A.csproj", "PublishSingleFile=true;AnalysisLevel=x", None),
            // A property that nobody sets is no value.
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevel=$(Nope)",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EnableSingleFileAnalyzer=$(Nope)",
                ROW,
            ),
            (
                "A.csproj",
                "IsTrimmable=true;EnableRuntimePackDownload=$(Nope)",
                ROW,
            ),
            ("A.csproj", "IsTrimmable=$(Nope)", NO),
            // The level that comes of it can be set too. `latest` and `none`
            // go before it. Without an `AnalysisLevel` the SDK for the
            // framework takes `latest`, and the newer ones the framework.
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4.0",
                None,
            ),
            (
                "A.vbproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4.0",
                None,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=5.0",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4.0;AnalysisLevel=8.0",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4;AnalysisLevel=8-all",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=8.0;AnalysisLevel=4.0",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=8.0;AnalysisLevel=none",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4.0;AnalysisLevel=latest",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=4.0;AnalysisLevel=preview-all",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=latest",
                None,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=$(Nope)",
                ROW,
            ),
            (
                "A.csproj",
                "IsTrimmable=true;EffectiveAnalysisLevel=4.0",
                ROW,
            ),
            (
                "A.fsproj",
                "PublishSingleFile=true;EffectiveAnalysisLevel=8.0",
                NO,
            ),
            // So can the prefix, which goes before a level without a word or a
            // `-` of its own, and after `EffectiveAnalysisLevel`.
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=4.0",
                None,
            ),
            (
                "A.vbproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=None",
                None,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=8.0",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=latest",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=$(Nope)",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=4.0;AnalysisLevel=8.0",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=none;AnalysisLevel=8.0",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=8.0;AnalysisLevel=4.0",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=4.0;AnalysisLevel=8.0-all",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=8.0;AnalysisLevel=4.0-all",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=none;AnalysisLevel=latest",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=preview;AnalysisLevel=none",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=8.0;AnalysisLevel=none",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=4.0;EffectiveAnalysisLevel=8.0",
                ROW,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=none;EffectiveAnalysisLevel=8.0;AnalysisLevel=8.0",
                NO,
            ),
            (
                "A.csproj",
                "PublishSingleFile=true;AnalysisLevelPrefix=x;AnalysisLevel=8.0",
                None,
            ),
            ("A.csproj", "IsTrimmable=true;AnalysisLevelPrefix=none", ROW),
            ("A.csproj", "IsTrimmable=true;AnalysisLevel=none", ROW),
            ("A.csproj", "AnalysisLevel=latest", NO),
            // Each other cause, and the switch over all of them.
            ("A.csproj", "_RequiresILLinkPack=true", ROW),
            ("A.csproj", "_RequiresILLinkPack=false;IsTrimmable=true", NO),
            // SDK 8 takes it all the same.
            (
                "A.csproj",
                "IsTrimmable=true;EnableRuntimePackDownload=false",
                None,
            ),
            (
                "A.csproj",
                "IsTrimmable=true;EnableRuntimePackDownload=true",
                ROW,
            ),
            (
                "A.csproj",
                "IsTrimmable=true;DisableImplicitFrameworkReferences=true",
                ROW,
            ),
        ] {
            let body = elements(&format!("TargetFramework=net8.0;{body}"));
            assert_eq!(row(file, &body, ""), want, "{file} {body}");
        }
        // No SDK that is looked at has .NET 7 for its latest.
        for (tfm, want) in [("net7.0", NO), ("net9.0", None), ("net7.0;net8.0", None)] {
            for level in ["EffectiveAnalysisLevel=4.0", "AnalysisLevelPrefix=none"] {
                let body = elements(&format!("PublishSingleFile=true;{level}"));
                let body = format!("<TargetFrameworks>{tfm}</TargetFrameworks>{body}");
                assert_eq!(row("A.csproj", &body, ""), want, "{body}");
            }
        }
        // Without its value the switch has the default, not `false`.
        for (body, want) in [
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><EnableSingleFileAnalyzer {IF}>false</EnableSingleFileAnalyzer>"
                ),
                None,
            ),
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><EnableSingleFileAnalyzer {IF}>true</EnableSingleFileAnalyzer>"
                ),
                ROW,
            ),
            (
                format!("<EnableSingleFileAnalyzer {IF}>false</EnableSingleFileAnalyzer>"),
                NO,
            ),
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><AnalysisLevel {IF}>none</AnalysisLevel>"
                ),
                None,
            ),
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><AnalysisLevel {IF}>latest</AnalysisLevel>"
                ),
                ROW,
            ),
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><AnalysisLevel>8.0</AnalysisLevel><EffectiveAnalysisLevel {IF}>4.0</EffectiveAnalysisLevel>"
                ),
                None,
            ),
            (
                format!(
                    "<PublishSingleFile>true</PublishSingleFile><AnalysisLevel>8.0</AnalysisLevel><AnalysisLevelPrefix {IF}>4.0</AnalysisLevelPrefix>"
                ),
                None,
            ),
        ] {
            let body = format!("<TargetFramework>net8.0</TargetFramework>{body}");
            assert_eq!(row("A.csproj", &body, ""), want, "{body}");
        }
        // The list by which the SDK finds the package.
        let of_target =
            |item: &str| format!("<Target Name=\"T\"><ItemGroup>{item}</ItemGroup></Target>");
        let own =
            "<KnownILLinkPack Include=\"@(KnownILLinkPack)\" TargetFramework=\"netstandard2.1\"/>";
        let less = "<KnownILLinkPack Remove=\"Microsoft.NET.ILLink.Tasks\"/>";
        let update = "<KnownILLinkPack Update=\"@(KnownILLinkPack)\" ILLinkPackVersion=\"8.0.5\"/>";
        let group = |item: &str| format!("<ItemGroup>{item}</ItemGroup>");
        for (tfm, trim, items, want) in [
            ("netstandard2.1", "true", String::new(), NO),
            ("netstandard2.1", "true", group(own), None),
            ("netstandard2.1", "true", of_target(own), None),
            ("netstandard2.1", "false", group(own), NO),
            ("netstandard2.1", "true", group(less), NO),
            ("netstandard2.1", "true", group(update), NO),
            ("net8.0", "true", group(own), ROW),
            ("net8.0;netstandard2.1", "true", of_target(own), None),
            ("net8.0", "true", group(less), None),
            ("net8.0", "true", of_target(less), None),
            ("net8.0", "true", group(update), ROW),
        ] {
            let body = format!(
                "<TargetFrameworks>{tfm}</TargetFrameworks><IsTrimmable>{trim}</IsTrimmable>"
            );
            assert_eq!(row("A.csproj", &body, &items), want, "{body} {items}");
        }
    }

    /// The other lists by which the SDK finds its packages.
    #[test]
    fn an_entry_that_the_repository_takes_from_a_list_of_the_sdk_leaves_a_row_open() {
        const WASM: &str = "Microsoft.NET.Sdk.BlazorWebAssembly";
        const ILC: &str = "microsoft.dotnet.ilcompiler -";
        const PACK: &str = "microsoft.net.sdk.webassembly.pack -";
        const RUN: &str = "microsoft.netcore.app.runtime.mono.browser-wasm -";
        const WIN: &str = "microsoft.windows.sdk.net.ref -";
        for (sdk, body, list, row) in [
            (
                "Microsoft.NET.Sdk",
                "net8.0;PublishAot=true",
                "KnownILCompilerPack",
                ILC,
            ),
            (WASM, "net8.0", "KnownWebAssemblySdkPack", PACK),
            (WASM, "net8.0", "KnownRuntimePack", RUN),
            (WASM, "net8.0", "KnownFrameworkReference", RUN),
            (
                "Microsoft.NET.Sdk",
                "net8.0-windows10.0.19041.0",
                "KnownFrameworkReference",
                WIN,
            ),
            (
                "Microsoft.NET.Sdk",
                "net8.0-windows10.0.19041.0",
                "WindowsSdkSupportedTargetPlatformVersion",
                WIN,
            ),
        ] {
            for (item, open) in [(list, true), ("KnownCrossgen2Pack", false)] {
                let body = elements(&format!("TargetFramework={body}"));
                let text = format!(
                    "<Project Sdk=\"{sdk}\"><PropertyGroup>{body}</PropertyGroup><ItemGroup><{item} Remove=\"X\"/></ItemGroup></Project>"
                );
                let rows = read(&[("App.csproj", &text)], "App.csproj").0;
                let want = if open {
                    format!("{row} ?")
                } else {
                    row.to_string()
                };
                assert!(rows.contains(&want), "{text} {rows:?}");
            }
        }
        // A framework of the repository is in a package that it names.
        for (item, want) in [
            (
                "<KnownFrameworkReference Include=\"My\" TargetingPackName=\"My.Ref\"/>",
                true,
            ),
            ("<KnownFrameworkReference Include=\"My\"/>", false),
            (
                "<KnownFrameworkReference Include=\"Microsoft.NETCore.App\" TargetingPackName=\"Microsoft.NETCore.App.Ref\"/>",
                false,
            ),
            (
                "<KnownFrameworkReference Update=\"My\" TargetingPackName=\"My.Ref\"/>",
                false,
            ),
            (
                "<KnownFrameworkReference Include=\"My\" TargetingPackName=\"My.App.Ref\"/>",
                true,
            ),
            // Restore looks for this one too: it is none of the SDK.
            (
                "<KnownFrameworkReference Include=\"My\" TargetingPackName=\"Microsoft.My.App.Ref\"/>",
                true,
            ),
            (
                "<KnownFrameworkReference Include=\"My\" TargetingPackName=\"Microsoft.WindowsDesktop.App.Ref\"/>",
                false,
            ),
            (
                "<KnownFrameworkReference Include=\"My\" TargetingPackName=\"microsoft.aspnetcore.app.ref\"/>",
                false,
            ),
        ] {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup><ItemGroup>{item}</ItemGroup></Project>"
            );
            assert_eq!(
                read(&[("App.csproj", &text)], "App.csproj").1,
                want,
                "{item}"
            );
        }
    }

    /// An entry of the repository in the list of compilers to native code gives
    /// one to a framework for which the SDK has none.
    #[test]
    fn an_own_compiler_to_native_code_is_for_an_older_framework_too() {
        const OPEN: [&str; 4] = [
            "!",
            "microsoft.dotnet.ilcompiler - ?",
            "microsoft.net.illink.analyzers - ?",
            "microsoft.net.illink.tasks - ?",
        ];
        let own = "Include=\"Microsoft.DotNet.ILCompiler\" TargetFramework=\"net6.0\" ILCompilerPackVersion=\"7.0.20\"";
        for (tfm, aot, item, want) in [
            ("net6.0", "true", own, &OPEN[..]),
            ("net5.0", "true", own, &OPEN),
            ("netcoreapp3.0", "true", own, &OPEN),
            ("net6.0;net8.0", "true", own, &OPEN),
            // Restore fails for these, also with an entry for them.
            ("netcoreapp2.1", "true", own, &["microsoft.netcore.app -"]),
            ("netstandard2.0", "true", own, &["netstandard.library -"]),
            ("net6.0", "false", own, &[]),
            // Without an entry of its own restore fails.
            ("net6.0", "true", "Update=\"X\"", &OPEN[2..]),
        ] {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFrameworks>{tfm}</TargetFrameworks><PublishAot>{aot}</PublishAot></PropertyGroup><ItemGroup><KnownILCompilerPack {item}/></ItemGroup></Project>"
            );
            let (mut rows, hides) = read(&[("App.csproj", &text)], "App.csproj");
            if hides {
                rows.insert(0, "!".into());
            }
            assert_eq!(rows, want, "{text}");
        }
    }

    /// The same for the tools of a program for the browser, which .NET 6 is the
    /// first to have in the list.
    #[test]
    fn an_own_package_of_tools_for_the_browser_is_for_an_older_framework_too() {
        const PACK: &str = "microsoft.net.sdk.webassembly.pack - ?";
        const RUN: &str = "microsoft.netcore.app.runtime.mono.browser-wasm - ?";
        const FIVE: &str = "microsoft.netcore.app.runtime.browser-wasm - ?";
        const WASM: &str = "Microsoft.NET.Sdk.BlazorWebAssembly";
        for (sdk, tfm, own, want) in [
            (WASM, "net5.0", "Include", &[PACK, FIVE][..]),
            (
                "Microsoft.NET.Sdk.WebAssembly",
                "net5.0",
                "Include",
                &[PACK, FIVE],
            ),
            (WASM, "netcoreapp3.1", "Include", &[PACK]),
            (WASM, "netcoreapp3.0", "Include", &[PACK]),
            (WASM, "netstandard2.1", "Include", &[PACK]),
            // One row for all of them.
            (WASM, "net5.0;net8.0", "Include", &[PACK, FIVE, RUN]),
            // Restore takes it for none of these.
            (
                WASM,
                "netstandard2.0",
                "Include",
                &["netstandard.library -"],
            ),
            (
                WASM,
                "netcoreapp2.1",
                "Include",
                &["microsoft.netcore.app -"],
            ),
            (
                WASM,
                "net472",
                "Include",
                &["microsoft.netframework.referenceassemblies - ?"],
            ),
            ("Microsoft.NET.Sdk", "net5.0", "Include", &[]),
            ("Microsoft.NET.Sdk.Web", "net5.0", "Include", &[]),
            (WASM, "net5.0", "Update", &[FIVE]),
        ] {
            let text = format!(
                "<Project Sdk=\"{sdk}\"><PropertyGroup><TargetFrameworks>{tfm}</TargetFrameworks><PublishTrimmed>false</PublishTrimmed></PropertyGroup><ItemGroup><KnownWebAssemblySdkPack {own}=\"Microsoft.NET.Sdk.WebAssembly.Pack\" TargetFramework=\"net5.0\" WebAssemblySdkPackVersion=\"8.0.0\"/></ItemGroup></Project>"
            );
            let (mut rows, hides) = read(&[("App.csproj", &text)], "App.csproj");
            rows.sort();
            let mut want = want.to_vec();
            want.sort_unstable();
            assert_eq!(
                (rows, hides),
                (want.iter().map(|r| r.to_string()).collect(), false),
                "{text}"
            );
        }
    }

    /// A web project is a program for the browser in the build for it.
    #[test]
    fn a_web_project_that_is_also_built_for_the_browser_has_its_packages() {
        const WEB: &str = "Microsoft.NET.Sdk.Web";
        const TRIM: &str = "microsoft.net.illink.tasks - ?";
        const PACK: &str = "microsoft.net.sdk.webassembly.pack - ?";
        const RUN: &str = "microsoft.netcore.app.runtime.mono.browser-wasm - ?";
        const RELOAD: &str = "microsoft.dotnet.hotreload.webassembly.browser - ?";
        const FIVE: &str = "microsoft.netcore.app.runtime.browser-wasm - ?";
        const OLD: [&str; 2] = ["microsoft.net.illink.analyzers - ?", TRIM];
        for (sdk, body, want) in [
            (WEB, "net9.0|net9.0-browser", &[TRIM, PACK, RUN][..]),
            (WEB, "net8.0|net8.0-browser", &[TRIM, PACK, RUN]),
            (WEB, "net9.0|net10.0-browser", &[RELOAD, TRIM, PACK, RUN]),
            (WEB, "net10.0|net9.0-browser", &[TRIM, PACK, RUN]),
            (
                WEB,
                "net9.0|net9.0-browser;PublishTrimmed=false",
                &[PACK, RUN],
            ),
            (
                WEB,
                "net9.0|net9.0-browser;_RequiresILLinkPack=false",
                &[PACK, RUN],
            ),
            (
                WEB,
                "net9.0|net9.0-browser;UseMonoRuntime=false",
                &["!", TRIM, PACK, RUN],
            ),
            // The platform can have a version.
            (WEB, "net8.0|net8.0-browser1.0", &[TRIM, PACK, RUN]),
            (WEB, "net9.0-browser1.0|net9.0", &[TRIM, PACK, RUN]),
            // Also where it is built for nothing else it is left open.
            (WEB, "net8.0-browser", &[TRIM, PACK, RUN]),
            (WEB, "net8.0-browser|net9.0-browser", &[TRIM, PACK, RUN]),
            // What is built for the server has none of them. (Restore does not
            // take .NET 5 for the browser in a web project.)
            (WEB, "net6.0|net5.0-browser", &[OLD[0], OLD[1], FIVE]),
            (WEB, "net5.0|net6.0-browser", &[OLD[0], OLD[1], PACK, RUN]),
            (WEB, "net9.0|net8.0", &[]),
            ("Microsoft.NET.Sdk", "net9.0|net9.0-browser", &[]),
            ("Microsoft.NET.Sdk.Razor", "net9.0|net9.0-browser", &[]),
        ] {
            let body = elements(&format!("TargetFrameworks={body}"));
            assert_eq!(of_sdk_with(sdk, &body, &[]), want, "{sdk} {body}");
        }
    }

    /// Whether the packages for one platform are restored rests on the SDK
    /// for a program that is only published for one.
    #[test]
    fn a_project_that_may_need_packages_for_a_platform_is_noted() {
        const SDK: &str = "Microsoft.NET.Sdk";
        const WEB: &str = "Microsoft.NET.Sdk.Web";
        const WORKER: &str = "Microsoft.NET.Sdk.Worker";
        const RID: &str = "RuntimeIdentifier=linux-x64";
        for (sdk, kind, body, want) in [
            (SDK, "Exe", "PublishSingleFile=true", true),
            (SDK, "Exe", "PublishTrimmed=true", true),
            (SDK, "Exe", "PublishSelfContained=true", true),
            (SDK, "exe", "PublishSelfContained=true", true),
            (SDK, "WinExe", "PublishSingleFile=true", true),
            (SDK, "$(Configuration)", "PublishSingleFile=true", true),
            (WEB, "", "PublishSingleFile=true", true),
            (WEB, "", "PublishTrimmed=true", true),
            (WEB, "", "PublishSelfContained=true", true),
            (WEB, "", "SelfContained=true", true),
            (WORKER, "", "PublishSingleFile=true", true),
            (WORKER, "", "SelfContained=true", true),
            (WORKER, "", RID, true),
            (WEB, "Library", "PublishSingleFile=true", false),
            (WORKER, "Library", "SelfContained=true", false),
            (SDK, "Exe", "PublishSingleFile=false", false),
            (SDK, "Exe", "PublishTrimmed=false", false),
            (SDK, "Exe", "SelfContained=false", false),
            (SDK, "Exe", "IsTrimmable=true", false),
            (SDK, "Exe", "UseCurrentRuntimeIdentifier=true", true),
            (SDK, "Library", "PublishSingleFile=true", false),
            (SDK, "Library", "PublishTrimmed=true", false),
            (SDK, "Library", "SelfContained=true", false),
            // With a platform a library has them too.
            (SDK, "Library", RID, false),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;SelfContained=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;PublishSingleFile=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;PublishTrimmed=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;EnableTrimAnalyzer=true",
                true,
            ),
            (SDK, "Library", "PublishRuntimeIdentifier=linux-x64", true),
            // The host is a program, whatever uses it.
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;EnableComHosting=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;UseIJWHost=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;UseAppHost=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;HasRuntimeOutput=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;_IsExecutable=true",
                true,
            ),
            (
                SDK,
                "Library",
                "RuntimeIdentifier=linux-x64;EnableComHosting=false",
                false,
            ),
            (SDK, "Library", "EnableComHosting=true", false),
            (
                SDK,
                "Library",
                "_IsExecutable=true;SelfContained=true",
                true,
            ),
            (SDK, "Library", "AppHostRuntimeIdentifier=win-x64", true),
            (
                SDK,
                "Library",
                "DefaultAppHostRuntimeIdentifier=win-x64",
                false,
            ),
            (SDK, "Exe", "DefaultAppHostRuntimeIdentifier=win-x64", true),
            (
                SDK,
                "Library",
                "UseAppHost=true;DefaultAppHostRuntimeIdentifier=win-x64",
                true,
            ),
            (
                SDK,
                "Library",
                "UseDefaultPublishRuntimeIdentifier=true",
                true,
            ),
        ] {
            for tfm in ["netcoreapp3.1", "net8.0", "net10.0", "net11.0"] {
                let kind = match kind {
                    "" => String::new(),
                    kind => format!("OutputType={kind};"),
                };
                let body = elements(&format!("TargetFramework={tfm};{kind}{body}"));
                let rows = of_sdk_with(sdk, &body, &[]);
                let noted = rows.first().is_some_and(|r| r == "!");
                assert_eq!(noted, want, "{sdk} {body} {rows:?}");
            }
        }
        // An output type under a condition is that of the SDK without it.
        const IF: &str = "Condition=\"'$(Configuration)' == 'A'\"";
        for (sdk, rest, want) in [
            (WEB, RID, true),
            (WORKER, RID, true),
            (WEB, "PublishTrimmed=true", true),
            (SDK, RID, false),
        ] {
            let body = elements(&format!("TargetFramework=net8.0;{rest}"));
            let body = format!("{body}<OutputType {IF}>Library</OutputType>");
            let rows = of_sdk_with(sdk, &body, &[]);
            assert_eq!(rows.contains(&"!".to_string()), want, "{sdk} {rest}");
        }
        // Only .NET Core has them.
        let body = elements("TargetFramework=net48;OutputType=Exe;PublishSingleFile=true");
        assert!(!of_sdk_with(SDK, &body, &[]).contains(&"!".to_string()));
    }

    /// The SDK decides by some properties before it reads a
    /// `Directory.Build.targets`, and does the rest after it. So one that is
    /// set there leaves it open what comes of it.
    #[test]
    fn a_property_that_comes_too_late_for_the_sdk_is_noted() {
        const TARGETS: &str = "Directory.Build.targets";
        const PROPS: &str = "Directory.Build.props";
        for (own, path, shared, want) in [
            (
                "OutputType=Exe;PublishSingleFile=true",
                TARGETS,
                "PublishSingleFile=false",
                true,
            ),
            (
                "PublishSingleFile=true",
                TARGETS,
                "OutputType=Library",
                true,
            ),
            ("IsTrimmable=true", TARGETS, "TargetFramework=net8.0", true),
            (
                "IsTrimmable=true",
                TARGETS,
                "TargetPlatformVersion=10.0.19041.0",
                true,
            ),
            (
                "IsTrimmable=true",
                "App.csproj.user",
                "SelfContained=true",
                true,
            ),
            (
                "OutputType=Exe;PublishReadyToRun=true",
                TARGETS,
                "PublishReadyToRun=false",
                true,
            ),
            (
                "IsTrimmable=true;UseCurrentRuntimeIdentifier=true",
                TARGETS,
                "UseCurrentRuntimeIdentifier=false",
                true,
            ),
            // Nothing of these is read before it.
            ("OutputType=Exe", TARGETS, "IsTestProject=true", false),
            ("OutputType=Exe", TARGETS, "IsAotCompatible=true", false),
            ("OutputType=Exe", TARGETS, "AnalysisLevel=none", false),
            // In time.
            (
                "IsTrimmable=true",
                PROPS,
                "PublishSelfContained=true",
                false,
            ),
            ("", TARGETS, "IsTrimmable=true;Version=2", false),
        ] {
            let body = elements(&format!("TargetFramework=netstandard2.0;{own}"));
            let shared = elements(shared);
            let text = format!("<Project><PropertyGroup>{shared}</PropertyGroup></Project>");
            let rows = of_sdk_with("Microsoft.NET.Sdk", &body, &[(path, &text)]);
            let noted = rows.first().is_some_and(|r| r == "!");
            assert_eq!(noted, want, "{own} {path} {shared} {rows:?}");
            // And no row is certain.
            let open = rows.iter().skip(1).all(|r| r.ends_with(" ?"));
            assert!(!want || open, "{own} {path} {shared} {rows:?}");
        }
        // The place counts, also in one file.
        for (first, last, want) in [(true, false, false), (false, true, true)] {
            let set = |on: bool| match on {
                true => "<PropertyGroup><OutputType>Exe</OutputType></PropertyGroup>",
                false => "",
            };
            let text = format!(
                "<Project><Import Project=\"Sdk.props\" Sdk=\"Microsoft.NET.Sdk\"/><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>{}<Import Project=\"Sdk.targets\" Sdk=\"Microsoft.NET.Sdk\"/>{}</Project>",
                set(first),
                set(last)
            );
            assert_eq!(
                read(&[("App.csproj", &text)], "App.csproj").1,
                want,
                "{text}"
            );
        }
    }

    /// The Windows SDK is that of the target framework.
    #[test]
    fn the_windows_sdk_is_named_by_the_target_framework() {
        const SURE: &[&str] = &["microsoft.windows.sdk.net.ref -"];
        const OPEN: &[&str] = &["microsoft.windows.sdk.net.ref - ?"];
        for (body, want) in [
            ("TargetFramework=net8.0-windows10.0.19041.0", SURE),
            ("TargetFramework=net80-windows10.0.19041.0", SURE),
            ("TargetFramework=net10.0-Windows10.0.22621", SURE),
            ("TargetFramework=net6.0-windows10.0.17763.0", SURE),
            // Without that it is that of Windows 7, whatever else is set.
            ("TargetFramework=net8.0-windows", &[]),
            ("TargetFramework=net8.0-windows7.0", &[]),
            (
                "TargetFramework=net8.0-windows;TargetPlatformVersion=10",
                &[],
            ),
            (
                "TargetFramework=net8.0-windows;TargetPlatformVersion=10.0.19041.0",
                &[],
            ),
            (
                "TargetFramework=net8.0;TargetPlatformVersion=10.0.19041.0",
                &[],
            ),
            (
                "TargetFramework=netstandard2.1;TargetPlatformIdentifier=Windows",
                &[],
            ),
            ("TargetFramework=net8.0-windows8.0", &[]),
            // Before .NET 5 a target framework has no platform.
            ("TargetFramework=netcoreapp3.1-windows10.0.19041.0", &[]),
            // Which .NET has a version of Windows, and in every SDK for it.
            ("TargetFramework=net5.0-windows10.0.17763.0", SURE),
            ("TargetFramework=net5.0-windows10.0.18362.0", SURE),
            ("TargetFramework=net5.0-windows10.0.20348.0", SURE),
            ("TargetFramework=net5.0-windows10.0.22000.0", SURE),
            ("TargetFramework=net5.0-windows10.0.22621.0", OPEN),
            ("TargetFramework=net5.0-windows10.0.26100.0", OPEN),
            ("TargetFramework=net6.0-windows10.0.22621.0", SURE),
            ("TargetFramework=net6.0-windows10.0.26100.0", OPEN),
            ("TargetFramework=net8.0-windows10.0.26100.0", OPEN),
            ("TargetFramework=net9.0-windows10.0.26100.0", SURE),
            ("TargetFramework=net10.0-windows10.0.26100.1", SURE),
            ("TargetFramework=net9.0-windows10.0.22621.1", OPEN),
            ("TargetFramework=net10.0-windows10.0.22621.2", OPEN),
            (
                "TargetFrameworks=net8.0-windows10.0.26100.0|net9.0-windows10.0.26100.0",
                OPEN,
            ),
            // Any version will do.
            (
                "TargetFramework=net5.0-windows10.0.22621.0;UseWindowsSDKPreview=true",
                SURE,
            ),
            (
                "TargetFramework=net8.0-windows;UseWindowsSDKPreview=true",
                SURE,
            ),
            (
                "TargetFramework=net8.0-windows;UseWindowsSDKPreview=$(Configuration)",
                OPEN,
            ),
            ("TargetFramework=net8.0;UseWindowsSDKPreview=true", &[]),
            (
                "TargetFramework=net5.0-windows10.0.22621.0;WindowsSdkPackageVersion=10.0.22621.31",
                &["microsoft.windows.sdk.net.ref 10.0.22621.31"],
            ),
            // No SDK knows this version, and the package is named.
            (
                "TargetFramework=net8.0-windows10.0.99999.0;WindowsSdkPackageVersion=10.0.19041.31",
                &["microsoft.windows.sdk.net.ref 10.0.19041.31"],
            ),
            // A property that nobody sets gives no version.
            (
                "TargetFramework=net8.0-windows10.0.19041.0;WindowsSdkPackageVersion=$(Nope)",
                SURE,
            ),
            (
                "TargetFramework=net8.0-windows10.0.99999.0;WindowsSdkPackageVersion=$(Nope)",
                OPEN,
            ),
            (
                "TargetFramework=net5.0;TargetPlatformIdentifier=Windows;TargetPlatformVersion=10.0.19041.0",
                OPEN,
            ),
            (
                "TargetFramework=netcoreapp3.1;TargetPlatformIdentifier=Windows;TargetPlatformVersion=10.0.19041.0",
                &[],
            ),
            // Only a target framework for Windows can have it by this.
            (
                "TargetFramework=net8.0;IncludeWindowsSDKRefFrameworkReferences=true",
                &[],
            ),
            // Not every SDK knows the version.
            ("TargetFramework=net8.0-windows10.0", OPEN),
            ("TargetFramework=net8.0-windows10.0.26100.1", OPEN),
            ("TargetFramework=net8.0-windows10.0.99999.0", OPEN),
            (
                "TargetFramework=net8.0-windows10.0.19041.0;DisableImplicitFrameworkReferences=true",
                OPEN,
            ),
            (
                "TargetFramework=net8.0-windows10.0.19041.0;IncludeWindowsSDKRefFrameworkReferences=false",
                OPEN,
            ),
            (
                "TargetFramework=net8.0;TargetPlatformIdentifier=Windows;TargetPlatformVersion=10.0.19041.0",
                OPEN,
            ),
            (
                "TargetFramework=net8.0-windows;WindowsSdkPackageVersion=10.0.19041.31",
                &["microsoft.windows.sdk.net.ref 10.0.19041.31 ?"],
            ),
            (
                "TargetFramework=net8.0-windows10.0.19041.0;WindowsSdkPackageVersion=10.0.19041.31",
                &["microsoft.windows.sdk.net.ref 10.0.19041.31"],
            ),
        ] {
            let body = elements(body);
            assert_eq!(of_sdk_with("Microsoft.NET.Sdk", &body, &[]), want, "{body}");
        }
    }

    /// A version of the package that only one configuration gives: without it
    /// restore takes none for a version of Windows that the SDK does not know.
    #[test]
    fn a_version_of_the_windows_sdk_under_a_condition_leaves_it_open() {
        const IF: &str = "Condition=\"'$(Configuration)' == 'Release'\"";
        for (tfm, want) in [
            (
                "net8.0-windows10.0.99999.0",
                "microsoft.windows.sdk.net.ref 10.0.19041.31 ?",
            ),
            (
                "net5.0-windows10.0.22621.0",
                "microsoft.windows.sdk.net.ref 10.0.19041.31 ?",
            ),
        ] {
            let body = format!(
                "<TargetFramework>{tfm}</TargetFramework><WindowsSdkPackageVersion {IF}>10.0.19041.31</WindowsSdkPackageVersion>"
            );
            assert_eq!(
                of_sdk_with("Microsoft.NET.Sdk", &body, &[]),
                [want],
                "{body}"
            );
        }
    }

    /// A program for the browser is trimmed unless it says otherwise, and has
    /// another runtime with some properties.
    #[test]
    fn the_packages_of_a_program_for_the_browser() {
        const TRIM: &str = "microsoft.net.illink.tasks -";
        const PACK: &str = "microsoft.net.sdk.webassembly.pack -";
        const RUN: &str = "microsoft.netcore.app.runtime.mono.browser-wasm -";
        const PACK_OPEN: &str = "microsoft.net.sdk.webassembly.pack - ?";
        const RUN_OPEN: &str = "microsoft.netcore.app.runtime.mono.browser-wasm - ?";
        const RELOAD: &str = "microsoft.dotnet.hotreload.webassembly.browser - ?";
        const FIVE: &str = "microsoft.netcore.app.runtime.browser-wasm - ?";
        const OLD: [&str; 2] = [
            "microsoft.net.illink.analyzers - ?",
            "microsoft.net.illink.tasks - ?",
        ];
        for (body, want) in [
            ("net8.0", &[TRIM, PACK, RUN][..]),
            ("net8.0;PublishTrimmed=true", &[TRIM, PACK, RUN]),
            ("net8.0;PublishTrimmed=false", &[PACK, RUN]),
            (
                "net8.0;PublishTrimmed=false;IsTrimmable=true",
                &[TRIM, PACK, RUN],
            ),
            ("net8.0;WasmEnableThreads=false", &[TRIM, PACK, RUN]),
            (
                "net8.0;WasmEnableThreads=true",
                &["!", TRIM, PACK_OPEN, RUN_OPEN],
            ),
            (
                "net9.0;UseMonoRuntime=false",
                &["!", TRIM, PACK_OPEN, RUN_OPEN],
            ),
            (
                "net9.0;RuntimeIdentifier=linux-x64",
                &["!", TRIM, PACK_OPEN, RUN_OPEN],
            ),
            (
                "net8.0;WasmEnableHotReload=true",
                &[RELOAD, TRIM, PACK, RUN],
            ),
            ("net10.0", &[RELOAD, TRIM, PACK, RUN]),
            ("net10.0;WasmEnableHotReload=false", &[TRIM, PACK, RUN]),
            (
                "net8.0;DisableImplicitFrameworkReferences=true",
                &[TRIM, PACK, RUN_OPEN],
            ),
            ("net6.0", &[OLD[0], OLD[1], PACK_OPEN, RUN_OPEN]),
            // One runtime for all, and no package of the tools.
            ("net5.0", &[OLD[0], OLD[1], FIVE]),
            ("net5.0;PublishTrimmed=false", &[FIVE]),
        ] {
            let body = elements(&format!("TargetFramework={body}"));
            for sdk in [
                "Microsoft.NET.Sdk.BlazorWebAssembly",
                "Microsoft.NET.Sdk.WebAssembly",
            ] {
                assert_eq!(of_sdk_with(sdk, &body, &[]), want, "{sdk} {body}");
            }
        }
    }

    /// A list, a switch or a project SDK that is not known in full leaves the
    /// packages of the SDK open.
    #[test]
    fn a_package_of_the_sdk_is_certain_only_where_all_is_known() {
        const SDK: &str = "Microsoft.NET.Sdk";
        const REFS: &str = "microsoft.netframework.referenceassemblies - ?";
        const STD: &str = "netstandard.library -";
        const STD_OPEN: &str = "netstandard.library - ?";
        const IF: &str = "Condition=\"'$(Configuration)' == 'Release'\"";
        for (sdk, body, want) in [
            // A list of frameworks, or a part of it, under a condition.
            (
                SDK,
                format!(
                    "<TargetFrameworks>netstandard2.0</TargetFrameworks><TargetFrameworks {IF}>netstandard1.6</TargetFrameworks>"
                ),
                &[STD_OPEN][..],
            ),
            (
                SDK,
                format!(
                    "<TargetFramework>netstandard2.0</TargetFramework><TargetFramework {IF}>net8.0</TargetFramework>"
                ),
                &[STD_OPEN],
            ),
            (
                SDK,
                format!(
                    "<TargetFramework>net8.0</TargetFramework><TargetFrameworks {IF}>net8.0;net48</TargetFrameworks>"
                ),
                &[REFS],
            ),
            (
                SDK,
                "<TargetFrameworks>netstandard2.0;$(More)</TargetFrameworks>".to_string(),
                &[STD],
            ),
            (
                SDK,
                "<TargetFrameworks>netstandard2.0;$(More)x</TargetFrameworks>".into(),
                &[STD_OPEN],
            ),
            (
                SDK,
                "<TargetFrameworks>netstandard2.0;$(RuntimeIdentifier)</TargetFrameworks>".into(),
                &["!", STD_OPEN],
            ),
            // The framework is taken away for certain, or not.
            (
                SDK,
                format!(
                    "{}<DisableImplicitFrameworkReferences {IF}>true</DisableImplicitFrameworkReferences>",
                    elements("TargetFramework=netstandard2.0")
                ),
                &[STD_OPEN],
            ),
            (
                SDK,
                format!(
                    "{}<DisableImplicitFrameworkReferences {IF}>true</DisableImplicitFrameworkReferences>",
                    elements("TargetFramework=net8.0;IsTrimmable=true")
                ),
                &["microsoft.net.illink.tasks -"],
            ),
            // Which compiler it uses.
            (
                SDK,
                elements("TargetFramework=net8.0;RoslynCompilerType=$(Configuration)"),
                &["microsoft.net.sdk.compilers.toolset - ?"],
            ),
            (
                SDK,
                elements("TargetFramework=net8.0;RoslynCompilerType=Core"),
                &[],
            ),
            // Kits that add packages of their own.
            (SDK, elements("TargetFramework=net8.0;UseMaui=true"), &["!"]),
            (
                SDK,
                elements("TargetFramework=net8.0;UseMauiCore=true"),
                &["!"],
            ),
            (
                SDK,
                elements("TargetFramework=net8.0;UseMauiEssentials=true"),
                &["!"],
            ),
            (
                SDK,
                elements("TargetFramework=net8.0;IsAspireHost=true"),
                &["!"],
            ),
            (
                SDK,
                elements("TargetFramework=net8.0;UseMauiEssentials=false"),
                &[],
            ),
            (
                SDK,
                elements("TargetFramework=net8.0;PublishProfileFullPath=eng/a.pubxml"),
                &["!"],
            ),
            // Project SDKs that add packages, and some that do not.
            (
                "Microsoft.DotNet.Arcade.Sdk/1.0.0",
                elements("TargetFramework=net8.0"),
                &["!", "microsoft.dotnet.arcade.sdk 1.0.0"],
            ),
            (
                "Aspire.AppHost.Sdk/9.0.0",
                elements("TargetFramework=net8.0"),
                &["!", "aspire.apphost.sdk 9.0.0"],
            ),
            (
                "Microsoft.Build.CentralPackageVersions/2.1.3",
                elements("TargetFramework=net8.0"),
                &["!", "microsoft.build.centralpackageversions 2.1.3"],
            ),
            (
                "Microsoft.Build.Traversal/4.1.82",
                String::new(),
                &["microsoft.build.traversal 4.1.82"],
            ),
        ] {
            assert_eq!(of_sdk_with(sdk, &body, &[]), want, "{sdk} {body}");
        }
        // A shared file switches the framework off, and the project gives the
        // property no value.
        let shared = "<Project><PropertyGroup><DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences></PropertyGroup></Project>";
        let shared = [("Directory.Build.props", shared)];
        for (own, want) in [
            ("", &[][..]),
            ("<DisableImplicitFrameworkReferences/>", &[STD]),
            (
                "<DisableImplicitFrameworkReferences>false</DisableImplicitFrameworkReferences>",
                &[STD],
            ),
        ] {
            let body = format!("{}{own}", elements("TargetFramework=netstandard2.0"));
            assert_eq!(of_sdk_with(SDK, &body, &shared), want, "{body}");
        }
    }

    /// `Microsoft.Build.CentralPackageVersions` takes packages from a
    /// `Packages.props`: the project says that it does.
    #[test]
    fn the_packages_of_central_package_versions_are_noted() {
        let all = "<Project><ItemGroup><GlobalPackageReference Include=\"Tool\" Version=\"1\"/></ItemGroup></Project>";
        let project = |more: &str| {
            format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>{more}</Project>"
            )
        };
        let element = "<Sdk Name=\"Microsoft.Build.CentralPackageVersions\" Version=\"2.1.3\"/>";
        let own = project(element);
        assert!(
            read(
                &[("Packages.props", all), ("App.csproj", &own)],
                "App.csproj"
            )
            .1
        );
        // By a file for all projects of a folder.
        let shared = format!("<Project>{element}</Project>");
        let files = [
            ("Packages.props", all),
            ("Directory.Build.targets", shared.as_str()),
            ("App.csproj", &project("")),
        ];
        assert!(read(&files, "App.csproj").1);
    }

    /// A `Directory.Build.rsp` gives every project below it properties, if it
    /// has any.
    #[test]
    fn a_file_of_options_that_sets_a_property_is_noted() {
        let project = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>netstandard2.0</TargetFramework></PropertyGroup></Project>";
        for (path, text, want) in [
            ("Directory.Build.rsp", "-p:IsTrimmable=true", true),
            ("a/Directory.Build.rsp", "/nologo\n/P:X=1\n", true),
            ("directory.build.RSP", "--property:X=1", true),
            ("Directory.Build.rsp", "-m \"-property:X=1\"", true),
            ("Directory.Build.rsp", "@other.rsp", true),
            ("Directory.Build.rsp", "", false),
            (
                "Directory.Build.rsp",
                "# -p:X=1\n-m\n-nr:false\n-v:m",
                false,
            ),
            ("Directory.Build.rsp", "-warnaserror:p", false),
            ("b/Directory.Build.rsp", "-p:X=1", false),
            ("other.rsp", "-p:X=1", false),
        ] {
            let files = [(path, text), ("a/App.csproj", project)];
            let files: Vec<(&str, &str)> = files
                .into_iter()
                .filter(|(p, _)| *p != "other.rsp")
                .collect();
            let (rows, hides) = read(&files, "a/App.csproj");
            assert_eq!(hides, want, "{path} {text}");
            let row = if want {
                "netstandard.library - ?"
            } else {
                "netstandard.library -"
            };
            assert_eq!(rows, [row], "{path} {text}");
        }
        // The nearest one counts.
        let files = [
            ("Directory.Build.rsp", "-p:X=1"),
            ("a/Directory.Build.rsp", "-m"),
            ("a/App.csproj", project),
        ];
        assert!(!read(&files, "a/App.csproj").1);
        // One that is not text can have any.
        let mut odd = file("Directory.Build.rsp", "");
        odd.bytes = vec![b'-', b'm', 0xff];
        assert!(hides(&run(&[odd, file("a/App.csproj", project)])));
        // So can one that is not read.
        let out = with_unread(&[("a/App.csproj", project)], &["Directory.Build.rsp"], &[]);
        assert!(hides(&out));
        let out = with_unread(
            &[("a/App.csproj", project)],
            &["b/Directory.Build.rsp"],
            &[],
        );
        assert!(!hides(&out));
    }

    /// `files`, beside those that are there and not given to the reader and
    /// the symbolic links.
    fn with_unread(files: &[(&str, &str)], unread: &[&str], links: &[&str]) -> ParseOutput {
        let snapshot = snap();
        let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        let [unread, symlinks] =
            [unread, links].map(|all| all.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        PythonDotnetParser.parse(&ParseInput {
            snapshot: &snapshot,
            files: &files,
            unread: &unread,
            gitlinks: &[],
            symlinks: &symlinks,
            superproject_url: "",
            limits: &Limits::DEFAULT,
        })
    }

    /// An imported file that is a link: what it leads to is not read.
    #[test]
    fn an_import_of_a_link_is_noted() {
        for import in ["eng/a.props", "ENG/A.props"] {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><Import Project=\"{import}\"/></Project>"
            );
            let files = [("App.csproj", text.as_str())];
            // The file is a link, or its folder is, which hides the file.
            for link in ["eng/a.props", "eng"] {
                if link == "eng" && import != "eng/a.props" {
                    continue;
                }
                let unread = [link].into_iter().filter(|l| *l != "eng");
                let out = with_unread(&files, &unread.collect::<Vec<_>>(), &[link]);
                let own = out
                    .diagnostics
                    .iter()
                    .any(|d| d.provenance.path == "App.csproj" && !d.message.contains("SDK"));
                assert!(own && hides(&out), "{import} {link} {:?}", out.diagnostics);
            }
        }
    }

    /// A project can take away or change a package of its framework, and one of
    /// its own goes before any that the SDK adds.
    #[test]
    fn a_project_changes_the_packages_of_the_sdk() {
        let rows = |tfm: &str, items: &str| {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>{tfm}</TargetFramework><IsTrimmable>true</IsTrimmable></PropertyGroup><ItemGroup>{items}</ItemGroup></Project>"
            );
            marked(&[("App.csproj", &text)], "App.csproj")
        };
        let own = |id: &str| format!("<PackageReference Include=\"{id}\" Version=\"1\"/>");
        let gone = |id: &str| format!("<PackageReference Remove=\"{id}\"/>");
        let changed = |id: &str| format!("<PackageReference Update=\"{id}\" Version=\"1\"/>");
        let (std, trim) = ("NETStandard.Library", "Microsoft.NET.ILLink.Tasks");
        for (tfm, items, want) in [
            ("netstandard2.0", gone(std), &[][..]),
            ("netstandard2.0", changed(std), &["netstandard.library 1"]),
            ("netstandard2.0", own(std), &["netstandard.library 1"]),
            // That one is added when all items are there.
            ("net10.0", gone(trim), &["microsoft.net.illink.tasks -"]),
            ("net10.0", own(trim), &["microsoft.net.illink.tasks 1"]),
            // Nothing to change.
            (
                "net5.0-x",
                changed(std),
                &[
                    "microsoft.net.illink.analyzers - ?",
                    "microsoft.net.illink.tasks - ?",
                ],
            ),
        ] {
            assert_eq!(rows(tfm, &items), want, "{tfm} {items}");
        }
        // One that may be there leaves both open.
        let maybe = "<PackageReference Include=\"NETStandard.Library\" Version=\"1\" Condition=\"'$(X)' == ''\"/>";
        assert_eq!(
            rows("netstandard2.0", maybe),
            ["netstandard.library - ?", "netstandard.library 1 ?"]
        );
    }

    /// The SDK adds a package to a web project that has a component: one of its
    /// folder that no rule leaves out, or one that an item names.
    #[test]
    fn a_component_of_aspnet_brings_its_package() {
        const WEB: &str = "Microsoft.NET.Sdk.Web";
        const BLAZOR: &str = "Microsoft.NET.Sdk.BlazorWebAssembly";
        const YES: Option<bool> = Some(true);
        const NO: Option<bool> = Some(false);
        let content = |what: &str| format!("<ItemGroup><Content {what}/></ItemGroup>");
        let linked = content("Include=\"../S/X.razor\"");
        let set = |all: &str| format!("<PropertyGroup>{}</PropertyGroup>", elements(all));
        for (sdk, tfm, at, razor, more, want) in [
            (WEB, "net10.0", "a/", "a/C/X.razor", "", YES),
            (WEB, "net11.0", "", "a/C/X.RAZOR", "", YES),
            (WEB, "net9.0", "a/", "a/C/X.razor", "", NO),
            (WEB, "net9.0;net10.0", "a/", "a/C/X.razor", "", None),
            (WEB, "net10.0", "a/", "ab/X.razor", "", NO),
            (WEB, "net10.0", "a/", "X.razor", "", NO),
            (BLAZOR, "net10.0", "a/", "a/C/X.razor", "", YES),
            ("Microsoft.NET.Sdk.Razor", "net10.0", "", "X.razor", "", NO),
            ("Microsoft.NET.Sdk.Worker", "net10.0", "", "X.razor", "", NO),
            // A folder with a dot is left out, a file is not.
            (WEB, "net10.0", "a/", "a/.b/X.razor", "", NO),
            (WEB, "net10.0", "a/", "a/C/.b/D/X.razor", "", NO),
            (WEB, "net10.0", "a/", "a/C/.X.razor", "", YES),
            (WEB, "net10.0", ".a/", ".a/C/X.razor", "", YES),
            (WEB, "net10.0", "a/", "a/bin/X.razor", "", None),
            (WEB, "net10.0", "a/", "a/Obj/X.razor", "", None),
            (WEB, "net10.0", "a/", "a/C/node_modules/b/X.razor", "", None),
            (WEB, "net10.0", "a/", "a/bower_components/X.razor", "", None),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("ArtifactsPath=out"),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                "<ItemGroup><KnownAspNetCorePack Remove=\"X\"/></ItemGroup>",
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("EnableRuntimePackDownload=false"),
                None,
            ),
            // Items and properties choose among them.
            (WEB, "net10.0", "a/", "S/X.razor", &linked, None),
            (WEB, "net9.0", "a/", "S/X.razor", &linked, NO),
            (
                WEB,
                "net10.0",
                "a/",
                "S/X.razor",
                &content("Include=\"..\\S\\**\""),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "S/X.razor",
                &content("Include=\"$(S)\""),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "S/X.razor",
                &content("Include=\"../S/*.json\""),
                NO,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &content("Include=\"../S/x.json\""),
                YES,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &content("Remove=\"X.razor\""),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &content("Remove=\"a.json;**\""),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &content("Update=\"X.razor\""),
                YES,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("EnableDefaultItems=false"),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("EnableDefaultContentItems=false"),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("DefaultItemExcludes=**"),
                None,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "a/X.razor",
                &set("RequiresAspNetWebAssets=false"),
                NO,
            ),
            (
                WEB,
                "net10.0",
                "a/",
                "b/X.razor",
                &set("RequiresAspNetWebAssets=true"),
                YES,
            ),
            (
                "Microsoft.NET.Sdk",
                "net10.0",
                "a/",
                "b/X.razor",
                &set("RequiresAspNetWebAssets=true"),
                YES,
            ),
            // Then it rests on the frameworks that the project names itself.
            (
                WEB,
                "net10.0",
                "a/",
                "b/X.razor",
                &set("RequiresAspNetWebAssets=true;DisableImplicitFrameworkReferences=true"),
                None,
            ),
        ] {
            let project = format!("{at}A.csproj");
            let text = format!(
                "<Project Sdk=\"{sdk}\"><PropertyGroup><TargetFrameworks>{tfm}</TargetFrameworks></PropertyGroup>{more}</Project>"
            );
            let out = with_unread(&[(&project, &text)], &[razor], &[]);
            let mut rows = out.dependencies.iter();
            let name = "microsoft.aspnetcore.app.internal.assets";
            let row = rows.find(|d| d.coordinate.name == name);
            let open = |d: &Dependency| {
                d.constraint.as_ref().is_some_and(|c| !c.parsed)
                    || out.diagnostics.iter().any(|n| {
                        n.message.contains(&d.raw_name) && n.message.contains("needs evaluation")
                    })
            };
            let got = match row {
                None => NO,
                Some(d) if open(d) => None,
                Some(_) => YES,
            };
            assert_eq!(got, want, "{sdk} {tfm} {project} {razor} {more}");
            assert!(!hides(&out), "{razor} {more}");
        }
        // A folder that is a link can have one.
        let text = "<Project Sdk=\"Microsoft.NET.Sdk.Web\"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>";
        for (link, rows) in [
            ("a/C", 1),
            ("a/X.razor", 1),
            ("a/C/X.razor", 1),
            ("b", 0),
            ("a/.b/C", 0),
        ] {
            let out = with_unread(&[("a/A.csproj", text)], &[], &[link]);
            assert_eq!(out.dependencies.len(), rows, "{link}");
        }
    }

    /// Many components that are left out are looked at for the cost of each.
    #[test]
    fn many_components_that_are_left_out_are_counted() {
        let text = "<Project Sdk=\"Microsoft.NET.Sdk.Web\"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>";
        let razor: Vec<String> = (0..3_000).map(|i| format!("obj/X{i}.razor")).collect();
        let mut files = vec![file("A.csproj", text)];
        files.extend((0..200).map(|i| file(&format!("B{i}.csproj"), text)));
        let snapshot = snap();
        let limits = Limits {
            max_steps: 200_000,
            ..Limits::DEFAULT
        };
        let mut out = None;
        let steps = crate::work::steps_of(|| {
            out = Some(PythonDotnetParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &razor,
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &limits,
            }));
        });
        assert!(steps < 300_000, "{steps}");
        // Each has the row that is not certain, or the note on the work.
        let out = out.unwrap();
        let noted = out.diagnostics.iter();
        let noted = noted.filter(|d| d.message == not_in_full::WORK).count();
        assert!(noted > 0 && out.dependencies.len() + noted >= 201);
    }

    /// With `TargetFrameworks`, a build has one of them as `TargetFramework`,
    /// whatever a file gives that.
    #[test]
    fn a_target_framework_beside_several_is_not_known() {
        for one in [
            "<TargetFramework/>",
            "<TargetFramework>net6.0</TargetFramework>",
        ] {
            for (all, noted) in [("net8.0;net9.0", true), ("", false)] {
                for (first, second) in [(true, false), (false, true)] {
                    let all = format!("<TargetFrameworks>{all}</TargetFrameworks>");
                    let [a, b] = match (first, second) {
                        (true, _) => [all.as_str(), one],
                        _ => [one, all.as_str()],
                    };
                    let project = |items: &str| {
                        format!(
                            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>{a}{b}<Copy>$(TargetFramework)</Copy></PropertyGroup>{items}</Project>"
                        )
                    };
                    for items in [
                        "<ItemGroup><PackageReference Include=\"P.$(TargetFramework)\" Version=\"1\"/></ItemGroup>",
                        "<ItemGroup><PackageReference Include=\"P.$(Copy)\" Version=\"1\"/></ItemGroup>",
                        "<Import Project=\"$(TargetFramework).props\" Condition=\"Exists('$(TargetFramework).props')\"/>",
                        "<Import Project=\"$(Copy).props\" Condition=\"Exists('$(Copy).props')\"/>",
                    ] {
                        let text = project(items);
                        let (rows, hides) = read(&[("App.csproj", &text)], "App.csproj");
                        assert_eq!(hides, noted, "{text}");
                        assert!(!noted || rows.is_empty(), "{text} {rows:?}");
                    }
                }
            }
        }
        // What the file says of it is not said beside that.
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFrameworks>net8.0;net9.0</TargetFrameworks><TargetFramework>net6.0</TargetFramework></PropertyGroup><Import Project=\"$(TargetFramework)/x.proj\"/></Project>";
        let out = run(&[file("App.csproj", text)]);
        let notes: Vec<&str> = out.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            notes,
            ["import \"$(TargetFramework)/x.proj\" needs evaluation"]
        );
        // Nothing depends on it: no note.
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFrameworks>net8.0;net9.0</TargetFrameworks><TargetFramework/></PropertyGroup><ItemGroup><PackageReference Include=\"X\" Version=\"1\"/></ItemGroup></Project>";
        assert_eq!(
            read(&[("App.csproj", text)], "App.csproj"),
            (vec!["x 1".into()], false)
        );
    }

    /// An imported file that is there and not given to the reader is noted on
    /// the project, however the import names it.
    #[test]
    fn an_import_of_a_file_that_is_not_given_is_noted() {
        let snapshot = snap();
        let noted = |import: &str, unread: &[&str], links: &[&str], over: &[&str]| {
            let text = format!("<Project>{import}</Project>");
            let small = Limits {
                max_manifest_bytes: 300,
                ..Limits::DEFAULT
            };
            let mut files = vec![file("src/App.csproj", &text)];
            files.extend(
                over.iter()
                    .map(|p| file(p, &format!("{Y}{}", " ".repeat(300)))),
            );
            let owned = |all: &[&str]| all.iter().map(|p| p.to_string()).collect::<Vec<_>>();
            let out = PythonDotnetParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &owned(unread),
                gitlinks: &[],
                symlinks: &owned(links),
                superproject_url: "",
                limits: &small,
            });
            let of = |d: &Diagnostic| d.provenance.path == "src/App.csproj";
            let mut all = out.diagnostics.iter();
            let says = ["imported file ", not_in_full::PREFIX];
            all.any(|d| of(d) && says.iter().any(|s| d.message.starts_with(s)))
        };
        let guarded = |p: &str| format!("<Import Project=\"{p}\" Condition=\"Exists('{p}')\"/>");
        let plain = |p: &str| format!("<Import Project=\"{p}\"/>");
        for path in ["docs/c.props", ".build/c.props", "docs/C.PROPS"] {
            let dir = dirname(path);
            for import in [
                guarded(&format!("../{path}")),
                plain(&format!("../{path}")),
                plain(&format!("../{dir}/*.props")),
                plain(&format!("../{dir}/c.*")),
            ] {
                assert!(noted(&import, &[path], &[], &[]), "{import}");
                assert!(noted(&import, &[], &[], &[path]), "{import}");
                assert!(noted(&import, &[path], &[path], &[]), "{import}");
            }
        }
        let user = "src/App.csproj.user";
        assert!(noted("", &[user], &[], &[]));
        assert!(noted("", &[], &[], &[user]));
        // One in another folder has a note that counts for the project.
        assert!(!noted(
            &guarded("../eng/c.props"),
            &["eng/c.props"],
            &[],
            &[]
        ));
        let other = guarded("../docs/other.props");
        assert!(!noted(&other, &["docs/c.props"], &[], &["docs/d.props"]));
        assert!(!noted("", &["docs/c.props"], &[], &[]));
    }

    /// A property without a value is no entry of a list.
    #[test]
    fn an_empty_entry_of_a_list_is_not_noted() {
        for (props, include, want) in [
            ("", "$(A);X", (vec!["X"], false)),
            ("", " $(A) ; X;$(B)", (vec!["X"], false)),
            ("<A>$(A);X</A>", "$(A)", (vec!["X"], false)),
            // Somebody has to set these.
            ("", "$(A)", (vec![], true)),
            ("", "$(A);$(B)", (vec![], true)),
            ("", "P.$(A);X", (vec!["X"], true)),
            ("", "$(Path);X", (vec!["X"], true)),
            ("", "$(MSBuildX);X", (vec!["X"], true)),
            ("", "$(A.Trim());X", (vec!["X"], true)),
            ("<A>Y</A>", "$(A);X", (vec!["Y", "X"], false)),
        ] {
            let text = format!(
                "<Project><PropertyGroup>{props}</PropertyGroup><ItemGroup><PackageReference Include=\"{include}\" Version=\"1\"/></ItemGroup></Project>"
            );
            let out = run(&[file("App.csproj", &text)]);
            let rows = out.dependencies.iter().map(|d| d.raw_name.as_str());
            assert_eq!((rows.collect(), hides(&out)), want, "{props} {include}");
        }
        let import = "<Project><Import Project=\"$(A);x.props\"/></Project>";
        let files = [("App.csproj", import), ("x.props", Y)];
        assert_eq!(read(&files, "App.csproj"), (vec!["y 1".into()], false));
        // A file that was not read may set it.
        let blind = "<Project><Import Project=\"ext/x.proj\"/><ItemGroup><PackageReference Include=\"$(A);X\" Version=\"1\"/></ItemGroup></Project>";
        let out = run(&[file("App.csproj", blind)]);
        let id = |d: &Diagnostic| d.message.starts_with("package id ");
        assert!(out.diagnostics.iter().any(id));
    }

    /// Every old project uses the `packages.config` beside it.
    #[test]
    fn two_projects_share_a_packages_config() {
        let config = "<packages><package id=\"X\" version=\"1\"/><package id=\"Y\" version=\"1\"/></packages>";
        let old = "<Project ToolsVersion=\"14.0\"/>";
        let new = "<Project Sdk=\"Microsoft.NET.Sdk\"/>";
        let rows = |a: &str, b: &str| {
            let files = [
                ("a/A.csproj", a),
                ("a/B.csproj", b),
                ("a/packages.config", config),
            ];
            ["a/A.csproj", "a/B.csproj"].map(|p| marked(&files, p).len())
        };
        assert_eq!(rows(old, old), [2, 2]);
        // One with an SDK does not use it.
        assert_eq!(rows(new, old), [0, 2]);
        assert_eq!(rows(old, new), [2, 0]);
        // With more facts than are kept, a note says so: on the file, and in a
        // folder that an answer leaves out on each project.
        for (dir, want) in [("a", 0), ("docs", 15)] {
            let mut files: Vec<SourceFile> = (0..20)
                .map(|i| file(&format!("{dir}/P{i}.csproj"), old))
                .collect();
            files.push(file(&format!("{dir}/packages.config"), config));
            let limits = Limits {
                max_facts_per_file: 10,
                ..Limits::DEFAULT
            };
            let out = run_with(&files, &limits);
            assert_eq!(out.dependencies.len(), 10);
            let over = |d: &&Diagnostic| d.code == DiagCode::CountCap;
            assert_eq!(out.diagnostics.iter().filter(over).count(), 1);
            let told = |d: &&Diagnostic| d.message == not_in_full::IMPORTED;
            assert_eq!(out.diagnostics.iter().filter(told).count(), want, "{dir}");
        }
    }

    /// However far the work goes, a project is evaluated to the end or none of
    /// its rows is certain.
    #[test]
    fn a_project_that_is_cut_has_no_certain_row() {
        let shared: String = (0..40).map(|i| format!("<P{i}>{i}</P{i}>")).collect();
        let text = format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"A\" Version=\"1\"/><PackageDownload Include=\"B\" Version=\"[1]\"/><DotNetCliToolReference Include=\"C\" Version=\"1\"/><ProjectReference Include=\"D.csproj\"/></ItemGroup><PropertyGroup>{shared}</PropertyGroup></Project>"
        );
        let files = [file("App.csproj", &text), file("D.csproj", "<Project/>")];
        let (mut cuts, mut whole) = (0, 0);
        for max_steps in 1..700 {
            let limits = Limits {
                max_steps,
                ..Limits::DEFAULT
            };
            let out = run_with(&files, &limits);
            let of = |d: &&Diagnostic| d.provenance.path == "App.csproj";
            let of: Vec<&Diagnostic> = out.diagnostics.iter().filter(of).collect();
            let open = of
                .iter()
                .filter(|d| d.message.starts_with("whether "))
                .count();
            if of.iter().any(|d| d.message == not_in_full::WORK) {
                cuts += 1;
                assert_eq!(open, out.dependencies.len(), "{max_steps}");
            } else {
                whole += 1;
                assert_eq!((open, out.dependencies.len()), (0, 4), "{max_steps}");
            }
        }
        assert!(cuts > 50 && whole > 50, "{cuts} {whole}");
    }

    /// Where something decides whether a file or a package is there and it is
    /// not known, the row says so.
    #[test]
    fn a_row_is_only_certain_when_all_before_it_is() {
        let sdk = |body: &str| format!("<Project Sdk=\"Microsoft.NET.Sdk\">{body}</Project>");
        let off = "DisableImplicitFSharpCoreReference";
        let fs = |text: &str| marked(&[("App.fsproj", text)], "App.fsproj");
        assert_eq!(fs(&sdk("")), ["fsharp.core -"]);
        for text in [
            // The SDK itself is there perhaps.
            "<Project><Import Project=\"Sdk.props\" Sdk=\"Microsoft.NET.Sdk\" Condition=\"'$(X)' == ''\"/><Import Project=\"Sdk.targets\" Sdk=\"Microsoft.NET.Sdk\"/></Project>".to_string(),
            // A file that is not followed can switch it off.
            sdk("<Import Project=\"$(Z)\"/>"),
            // It may be switched off.
            sdk(&format!("<PropertyGroup><{off} Condition=\"'$(X)' == ''\">true</{off}></PropertyGroup>")),
        ] {
            assert_eq!(fs(&text), ["fsharp.core - ?"], "{text}");
        }

        // The user file in another case.
        for (name, want) in [("App.csproj.user", "y 1"), ("App.csproj.USER", "y 1 ?")] {
            let files = [("App.csproj", "<Project/>"), (name, Y)];
            assert_eq!(marked(&files, "App.csproj"), [want], "{name}");
        }
        // And one that is looked for in the folders above.
        let above =
            "<Project><Import Project=\"$([MSBuild]::GetPathOfFileAbove('x.props'))\"/></Project>";
        for (name, want) in [("x.props", "y 1"), ("X.Props", "y 1 ?")] {
            let files = [("a/App.csproj", above), (name, Y)];
            assert_eq!(marked(&files, "a/App.csproj"), [want], "{name}");
        }
        // A file that is not followed may make the versions central.
        let global = "<ItemGroup><GlobalPackageReference Include=\"G\" Version=\"1\"/></ItemGroup>";
        for (import, want) in [("", vec![]), ("<Import Project=\"$(Z)\"/>", vec!["g 1 ?"])] {
            let text = sdk(&format!("{import}{global}"));
            assert_eq!(marked(&[("App.csproj", &text)], "App.csproj"), want);
        }
    }

    /// What is wrong with an imported file reaches the project: facts over the
    /// cap, text that is not UTF-8 or does not parse, and a user file.
    #[test]
    fn what_is_wrong_with_an_imported_file_reaches_the_project() {
        let told = |files: &[SourceFile], limits: &Limits, path: &str| {
            let out = run_with(files, limits);
            let mut all = out.diagnostics.iter();
            all.any(|d| d.provenance.path == path && d.message == not_in_full::IMPORTED)
        };
        let import = |p: &str| {
            file(
                "src/App.csproj",
                &format!("<Project><Import Project=\"{p}\"/></Project>"),
            )
        };
        let many: String = (0..9)
            .map(|i| format!("<PackageReference Include=\"P{i}\" Version=\"1\"/>"))
            .collect();
        let many = file(
            ".b/a.props",
            &format!("<Project><ItemGroup>{many}</ItemGroup></Project>"),
        );
        for (max_facts_per_file, want) in [(8, true), (9, false)] {
            let limits = Limits {
                max_facts_per_file,
                ..Limits::DEFAULT
            };
            let files = [many.clone(), import("../.b/a.props")];
            assert_eq!(told(&files, &limits, "src/App.csproj"), want);
            // Also the project that comes when the file is over the cap.
            let mut second = import("../.b/a.props");
            second.path = "src/Next.csproj".into();
            let files = [many.clone(), import("../.b/a.props"), second];
            assert!(told(&files, &limits, "src/Next.csproj"));
        }
        let limits = Limits::DEFAULT;
        for bytes in [b"<Project>\xff</Project>".to_vec(), b"<Project>".to_vec()] {
            for path in ["docs/a.props", ".build/a.props"] {
                let odd = SourceFile {
                    bytes: bytes.clone(),
                    ..file(path, "")
                };
                // It is there, though nobody can read it.
                let text = format!(
                    "<Project><ItemGroup><PackageReference Include=\"X\" Version=\"1\" Condition=\"!Exists('../{path}')\"/></ItemGroup></Project>"
                );
                let out = run(&[odd.clone(), file("src/App.csproj", &text)]);
                assert!(out.dependencies.is_empty(), "{path}");
                let dir = dirname(path);
                for p in [format!("../{path}"), format!("../{dir}/*.props")] {
                    let files = [odd.clone(), import(&p)];
                    assert!(told(&files, &limits, "src/App.csproj"), "{p}");
                }
            }
        }
        // A user file belongs to its own project.
        let computed = "<Project><ItemGroup><PackageReference Include=\"$([System.String]::Copy('Y'))\" Version=\"1\"/></ItemGroup></Project>";
        let files = [
            file("src/App.csproj", "<Project/>"),
            file("src/App.csproj.user", computed),
            file("src/Other.csproj", "<Project/>"),
        ];
        assert!(told(&files, &limits, "src/App.csproj"));
        assert!(!told(&files, &limits, "src/Other.csproj"));
        for (path, is) in [
            ("a/App.csproj.user", true),
            ("App.FSPROJ.User", true),
            ("App.vbproj.user", true),
            ("App.csproj", false),
            ("App.user", false),
            ("App.csproj.user.props", false),
        ] {
            assert_eq!(is_user_file(path), is, "{path}");
        }
    }

    /// A long list of target frameworks that many projects share costs each of
    /// them, so the work of one snapshot has an end.
    #[test]
    fn many_target_frameworks_are_counted() {
        let all: String = (0..2_000).map(|i| format!("net8.0-a{i};")).collect();
        let shared = format!(
            "<Project><PropertyGroup><TargetFrameworks>{all}</TargetFrameworks></PropertyGroup></Project>"
        );
        let mut files = vec![file("Directory.Build.props", &shared)];
        files.extend((0..50).map(|i| {
            let path = format!("p{i}/P{i}.csproj");
            file(&path, "<Project Sdk=\"Microsoft.NET.Sdk\"/>")
        }));
        let limits = Limits {
            max_steps: 200_000,
            ..Limits::DEFAULT
        };
        let mut out = None;
        let steps = crate::work::steps_of(|| out = Some(run_with(&files, &limits)));
        assert!(steps < 250_000, "{steps}");
        // None of the projects is taken for one without a package.
        let hidden = |d: &&Diagnostic| {
            [not_in_full::OF_SDK, not_in_full::WORK].contains(&d.message.as_str())
        };
        let out = out.unwrap();
        let of: HashSet<&str> = out
            .diagnostics
            .iter()
            .filter(hidden)
            .map(|d| d.provenance.path.as_str())
            .collect();
        assert_eq!(of.len(), 50);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message == not_in_full::WORK)
        );
    }
}
