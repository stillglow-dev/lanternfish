//! Go modules (`go.mod`, `go.work`) and Cargo (`Cargo.toml`, `Cargo.lock`).
//!
//! `go.sum` is a hash ledger, not a dependency source (design §4.5), and is
//! not requested. Go files under a `vendor/` directory are not requested
//! either: they are incidental copies, never modules of the repo (survey).
//!
//! Everything here is static and bounded: go.mod/go.work are tokenized line
//! by line, and the Cargo files are read with a small TOML reader
//! ([`toml`]) that enforces [`Limits::max_nesting`]. Nothing panics on
//! hostile input; whatever is skipped becomes a [`Diagnostic`].
//!
//! What each construct becomes:
//!
//! - **go.mod** `module` -> a [`Module`] plus an exact [`Publication`]
//!   (`/vN` and `gopkg.in/x.vN` suffixes are part of the coordinate).
//!   `require` -> a declared compile dependency whose constraint is the
//!   version. `replace old => ./dir` makes that require internal when
//!   `./dir` holds a go.mod of the snapshot; a local target outside the repo
//!   leaves it pending (phase 2 matches the replaced path), and a module
//!   replacement adds a second declared row on the replacement coordinate.
//!   `exclude` and `retract` produce no edges.
//! - **go.work** -> a name-less [`Module`] that is the `parent` of every
//!   `use`d module; its `replace`s apply to every member, and a member's
//!   require on another member is internal.
//! - **Cargo.toml** `[package]` -> a [`Module`] plus an exact publication
//!   (unless `publish = false`). A virtual `[workspace]` -> a name-less
//!   module. Members get the nearest ancestor workspace as `parent`.
//!   `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]` and their
//!   `[target.<cfg>.*]` forms become declared rows; `workspace = true`
//!   inherits from `[workspace.dependencies]`; `path` deps are internal (or
//!   unresolved when nothing is there); `package = "..."` renames are
//!   followed, so the coordinate is the real crate name.
//! - **Cargo.lock** -> one locked row per direct dependency of each
//!   workspace member the lockfile covers.

use std::collections::{HashMap, HashSet};

use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, Dependency, DiagCode, Diagnostic,
    Ecosystem, Module, ModuleIdx, Provenance, Publication, Published, Resolution, Scope, Severity,
    published_why as why,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, ParseInput, ParseOutput, ParserGroup, SourceFile,
    basename, classify_role, detect_by_basename, dirname,
};

/// Go + Cargo extractor.
#[derive(Debug, Default, Clone, Copy)]
pub struct GoCargoParser;

impl EcosystemParser for GoCargoParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::GoCargo
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::Go, Ecosystem::Cargo]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        let mut reqs = detect_by_basename(paths, |b| match b {
            "go.mod" | "go.work" | "Cargo.toml" => Some(FileKind::Manifest),
            "Cargo.lock" => Some(FileKind::Lockfile),
            _ => None,
        });
        // Cargo's own configuration can hold a `[patch]`.
        let configs = paths.iter().filter(|p| is_cargo_config(p));
        reqs.extend(configs.map(|p| FileRequest {
            path: (*p).to_string(),
            kind: FileKind::Manifest,
        }));
        reqs.retain(|r| {
            !(matches!(basename(&r.path), "go.mod" | "go.work")
                && r.path.split('/').any(|s| s == "vendor"))
        });
        reqs
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let mut cx = Cx::new(input);
        let mut go_files = Vec::new();
        let mut cargo_tomls = Vec::new();
        let mut cargo_locks = Vec::new();
        for f in input.files {
            // It has no rows and no notes: [`cargo`] reads it for the join.
            if is_cargo_config(&f.path) {
                continue;
            }
            let Some(text) = cx.text(f) else { continue };
            match basename(&f.path) {
                "go.mod" | "go.work" => go_files.push((f, gomod::parse(text))),
                name @ ("Cargo.toml" | "Cargo.lock") => {
                    match toml::parse(text, input.limits.max_nesting) {
                        Ok(t) if name == "Cargo.toml" => cargo_tomls.push((f, t)),
                        Ok(t) => cargo_locks.push((f, t)),
                        Err(e) => {
                            let code = if e.depth {
                                DiagCode::DepthCap
                            } else {
                                DiagCode::ParseError
                            };
                            cx.diag(f, Some(e.line), Severity::Warn, code, e.msg);
                        }
                    }
                }
                _ => {}
            }
        }
        go::assemble(&mut cx, &go_files);
        cargo::assemble(&mut cx, &cargo_tomls, &cargo_locks, input);
        let mut out = cx.finish();
        crate::published::annotate(input, &mut out);
        out
    }
}

/// Whether the configuration of Cargo can `include` a file with this name. On a
/// file system that knows no case it finds one that is written otherwise too.
pub(crate) fn can_be_included(path: &str) -> bool {
    let end = path.len().checked_sub(".toml".len());
    let end = end.and_then(|at| path.as_bytes().get(at..));
    end.is_some_and(|end| end.eq_ignore_ascii_case(b".toml"))
}

/// The folders on the way to a file that stand where Cargo looks for its
/// configuration, or for a file that this can include if there is one. Cargo
/// fails then. Of each of the two the first one on the way.
pub(crate) fn folders_for_config(path: &str, can_include: bool) -> impl Iterator<Item = &str> {
    let above = path.match_indices('/').map(|(at, _)| &path[..at]);
    let config = above.clone().find(|folder| is_cargo_config(folder));
    let mut above = above.filter(move |_| can_include);
    let included = above.find(|folder| can_be_included(folder));
    config
        .into_iter()
        .chain(included.filter(move |i| Some(*i) != config))
}

/// Whether this is a file in which Cargo looks for its configuration.
pub(crate) fn is_cargo_config(path: &str) -> bool {
    matches!(basename(path), "config.toml" | "config") && basename(dirname(path)) == ".cargo"
}

// ---------------------------------------------------------------------------
// Shared emission context
// ---------------------------------------------------------------------------

/// Accumulates one snapshot's output and enforces the per-file fact cap.
#[derive(Debug)]
struct Cx<'a> {
    limits: &'a crate::parser::Limits,
    out: ParseOutput,
    facts: HashMap<String, usize>,
    capped: HashSet<String>,
    /// Every file that was handed in, and every symbolic link.
    files: HashSet<&'a str>,
    symlinks: &'a [String],
    /// The path of every submodule.
    submodules: Vec<String>,
}

impl<'a> Cx<'a> {
    fn new(input: &'a ParseInput<'a>) -> Self {
        Cx {
            limits: input.limits,
            out: ParseOutput::default(),
            facts: HashMap::new(),
            capped: HashSet::new(),
            files: input.files.iter().map(|f| f.path.as_str()).collect(),
            symlinks: input.symlinks,
            submodules: input.gitlinks.iter().map(|g| g.path.clone()).collect(),
        }
    }

    /// The file as UTF-8 text (BOM stripped), or a diagnostic.
    fn text<'f>(&mut self, f: &'f SourceFile) -> Option<&'f str> {
        match std::str::from_utf8(&f.bytes) {
            Ok(s) => Some(s.strip_prefix('\u{feff}').unwrap_or(s)),
            Err(e) => {
                self.diag(
                    f,
                    None,
                    Severity::Warn,
                    DiagCode::NotUtf8,
                    format!("not UTF-8 at byte {}", e.valid_up_to()),
                );
                None
            }
        }
    }

    fn diag(
        &mut self,
        f: &SourceFile,
        line: Option<u32>,
        severity: Severity,
        code: DiagCode,
        message: impl Into<String>,
    ) {
        self.out.diagnostics.push(Diagnostic {
            provenance: f.at(line),
            severity,
            code,
            message: message.into(),
        });
    }

    /// Count one fact against its file; `false` once the cap is reached.
    fn admit(&mut self, prov: &Provenance) -> bool {
        let n = self.facts.entry(prov.path.clone()).or_default();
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

    /// A diagnostic that counts against the file's fact cap, for messages a
    /// hostile file could repeat without bound. `false` once capped.
    fn counted_diag(
        &mut self,
        f: &SourceFile,
        line: Option<u32>,
        code: DiagCode,
        message: impl Into<String>,
    ) -> bool {
        if !self.admit(&f.at(line)) {
            return false;
        }
        self.diag(f, line, Severity::Info, code, message);
        true
    }

    /// Whether `path` has hit its fact cap.
    fn is_capped(&self, path: &str) -> bool {
        self.capped.contains(path)
    }

    fn add_module(&mut self, m: Module) -> Option<ModuleIdx> {
        if !self.admit(&m.provenance) {
            return None;
        }
        let idx = ModuleIdx(u32::try_from(self.out.modules.len()).ok()?);
        self.out.modules.push(m);
        Some(idx)
    }

    fn set_parent(&mut self, m: ModuleIdx, parent: ModuleIdx) {
        if m != parent {
            if let Some(module) = self.out.modules.get_mut(m.0 as usize) {
                module.parent = Some(parent);
            }
        }
    }

    fn add_publication(&mut self, p: Publication) {
        if self.admit(&p.provenance) {
            self.out.publications.push(p);
        }
    }

    fn add_dependency(&mut self, d: Dependency) {
        if self.admit(&d.provenance) {
            self.out.dependencies.push(d);
        }
    }

    /// Fold exact duplicates (same module, coordinate, source, constraint and
    /// locked version — e.g. one crate in both `[dependencies]` and
    /// `[dev-dependencies]`, or per-target copies) into the row with the
    /// strongest scope.
    fn finish(mut self) -> ParseOutput {
        type Key = (ModuleIdx, Coordinate, u8, Option<String>, Option<String>);
        let key = |d: &Dependency| -> Key {
            (
                d.module,
                d.coordinate.clone(),
                source_rank(d.source),
                d.constraint.as_ref().map(|c| c.raw.clone()),
                d.locked_version.clone(),
            )
        };
        let mut seen: HashMap<Key, usize> = HashMap::new();
        let mut kept: Vec<Dependency> = Vec::with_capacity(self.out.dependencies.len());
        for d in std::mem::take(&mut self.out.dependencies) {
            match seen.get(&key(&d)) {
                Some(&i) => {
                    if scope_rank(d.scope) < scope_rank(kept[i].scope) {
                        kept[i] = d;
                    }
                }
                None => {
                    seen.insert(key(&d), kept.len());
                    kept.push(d);
                }
            }
        }
        self.out.dependencies = kept;
        self.out
    }
}

fn source_rank(s: DepSource) -> u8 {
    match s {
        DepSource::Declared => 0,
        DepSource::Locked => 1,
        DepSource::VersionCatalog => 2,
        DepSource::BomManaged => 3,
        DepSource::CentralPackage => 4,
        DepSource::WorkspaceInherited => 5,
        DepSource::Indirect => 6,
        DepSource::Gitlink => 7,
        DepSource::Sdk => 8,
        DepSource::SdkBaseline => 9,
    }
}

/// Lower is stronger: the scope that matters most to `impact()` wins a merge.
fn scope_rank(s: Scope) -> u8 {
    match s {
        Scope::Compile => 0,
        Scope::Runtime => 1,
        Scope::Provided => 2,
        Scope::Optional => 3,
        Scope::Build => 4,
        Scope::Peer => 5,
        Scope::Import => 6,
        Scope::Test => 7,
        Scope::Dev => 8,
        Scope::BuildPlugin => 9,
        Scope::Other => 10,
    }
}

/// Join a relative path onto a repo directory and normalize it. `None` when
/// it is absolute or climbs above the repo root.
fn join_rel(base_dir: &str, rel: &str) -> Option<String> {
    let rel = rel.trim();
    if rel.starts_with('/') || rel.starts_with('\\') || rel.get(1..2) == Some(":") {
        return None;
    }
    let mut out = String::with_capacity(base_dir.len() + rel.len() + 1);
    out.push_str(base_dir);
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." if out.is_empty() => return None,
            ".." => out.truncate(out.rfind('/').unwrap_or(0)),
            s => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(s);
            }
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------

/// A line-oriented reader for `go.mod` and `go.work`.
pub mod gomod {
    use std::collections::HashMap;

    /// The directives that matter for the graph, from one file.
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct GoFile {
        /// `module <path>` and its line.
        pub module: Option<(String, u32)>,
        /// `require` lines.
        pub requires: Vec<Require>,
        /// `replace` lines.
        pub replaces: Vec<Replace>,
        /// `exclude` lines: `(path, version, line)`.
        pub excludes: Vec<(String, String, u32)>,
        /// `use` lines (go.work): `(dir, line)`.
        pub uses: Vec<(String, u32)>,
        /// `tool` lines: the package paths.
        pub tools: Vec<String>,
        /// Malformed lines: `(line, message)`.
        pub errors: Vec<(u32, String)>,
    }

    /// One `require`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Require {
        /// Module path.
        pub path: String,
        /// Version.
        pub version: String,
        /// Marked `// indirect`.
        pub indirect: bool,
        /// 1-based line.
        pub line: u32,
    }

    /// One `replace old [v] => new [v]`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Replace {
        /// Replaced module path.
        pub old: String,
        /// Only this version is replaced, when given.
        pub old_version: Option<String>,
        /// Replacement module path or local directory.
        pub new: String,
        /// Replacement version (absent for a local directory).
        pub new_version: Option<String>,
        /// 1-based line.
        pub line: u32,
    }

    impl Replace {
        /// Whether the replacement is a local directory (`./x`, `../x`, `/x`).
        pub fn is_local(&self) -> bool {
            is_local_path(&self.new)
        }
    }

    /// Go's rule for a filesystem path on the right of `=>`.
    pub fn is_local_path(p: &str) -> bool {
        p == "."
            || p == ".."
            || p.starts_with("./")
            || p.starts_with("../")
            || p.starts_with('/')
            || p.starts_with(".\\")
            || p.starts_with("..\\")
    }

    /// Parse a go.mod or go.work. Never fails: bad lines go to `errors`.
    pub fn parse(text: &str) -> GoFile {
        let mut out = GoFile::default();
        let mut block: Option<String> = None;
        for (n, raw) in text.split('\n').enumerate() {
            let line = u32::try_from(n + 1).unwrap_or(u32::MAX);
            let (tokens, comment) = match lex(raw) {
                Ok(t) => t,
                Err(e) => {
                    out.errors.push((line, e));
                    continue;
                }
            };
            if tokens.is_empty() {
                continue;
            }
            if let Some(verb) = &block {
                if tokens == [")"] {
                    block = None;
                } else {
                    directive(&mut out, verb, &tokens, comment, line);
                }
                continue;
            }
            let verb = tokens[0].as_str();
            let rest = &tokens[1..];
            if rest == ["("] {
                block = Some(verb.to_string());
            } else if rest.len() >= 2 && rest[0] == "(" && rest[rest.len() - 1] == ")" {
                directive(&mut out, verb, &rest[1..rest.len() - 1], comment, line);
            } else {
                directive(&mut out, verb, rest, comment, line);
            }
        }
        if block.is_some() {
            let last = u32::try_from(text.split('\n').count()).unwrap_or(u32::MAX);
            out.errors.push((last, "unterminated ( block".into()));
        }
        declare_tools(&mut out);
        out
    }

    /// `go get -tool` marks the module of a tool `// indirect` although the
    /// `tool` line declares it: such a requirement is a direct one. The
    /// module of a package is the longest required path that it starts with.
    fn declare_tools(out: &mut GoFile) {
        if out.tools.is_empty() {
            return;
        }
        // The required paths as a tree of their segments: a tool is looked
        // up segment by segment, and no part of a path is read twice.
        let mut next: HashMap<(usize, &str), usize> = HashMap::new();
        let mut at: Vec<Option<usize>> = vec![None];
        for (i, r) in out.requires.iter().enumerate() {
            let mut node = 0usize;
            for s in r.path.split('/') {
                crate::work::step(s.len() + 1);
                node = *next.entry((node, s)).or_insert_with(|| {
                    at.push(None);
                    at.len() - 1
                });
            }
            if let Some(a) = at.get_mut(node) {
                *a = Some(i);
            }
        }
        let own = out.module.as_ref().map(|(m, _)| m.as_str());
        let module_of = |tool: &str| -> Option<usize> {
            // A package of the module itself needs no other one, unless a
            // required module is nested in it.
            let inside = |m: &&str| {
                let rest = tool.strip_prefix(*m);
                rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
            };
            let above = own.filter(inside).map_or(0, str::len);
            let (mut node, mut len, mut found) = (0usize, 0usize, None);
            for s in tool.split('/') {
                crate::work::step(s.len() + 1);
                let Some(&n) = next.get(&(node, s)) else {
                    break;
                };
                node = n;
                len += s.len() + 1;
                if len - 1 > above {
                    found = at.get(n).copied().flatten().or(found);
                }
            }
            found
        };
        let found: Vec<usize> = out.tools.iter().filter_map(|t| module_of(t)).collect();
        for i in found {
            if let Some(r) = out.requires.get_mut(i) {
                r.indirect = false;
            }
        }
    }

    fn directive(out: &mut GoFile, verb: &str, args: &[String], comment: Option<&str>, line: u32) {
        let bad = |out: &mut GoFile| {
            out.errors.push((
                line,
                format!("malformed {verb} directive: {}", args.join(" ")),
            ));
        };
        match verb {
            "module" => match args {
                [p] => out.module = Some((p.clone(), line)),
                _ => bad(out),
            },
            "require" => match args {
                [p, v] => out.requires.push(Require {
                    path: p.clone(),
                    version: v.clone(),
                    indirect: comment.is_some_and(is_indirect),
                    line,
                }),
                _ => bad(out),
            },
            "exclude" => match args {
                [p, v] => out.excludes.push((p.clone(), v.clone(), line)),
                _ => bad(out),
            },
            "use" => match args {
                [d] => out.uses.push((d.clone(), line)),
                _ => bad(out),
            },
            "replace" => {
                let Some(k) = args.iter().position(|a| a == "=>") else {
                    return bad(out);
                };
                let (left, right) = (&args[..k], &args[k + 1..]);
                let (old, old_version) = match left {
                    [p] => (p.clone(), None),
                    [p, v] => (p.clone(), Some(v.clone())),
                    _ => return bad(out),
                };
                let (new, new_version) = match right {
                    [p] => (p.clone(), None),
                    [p, v] => (p.clone(), Some(v.clone())),
                    _ => return bad(out),
                };
                out.replaces.push(Replace {
                    old,
                    old_version,
                    new,
                    new_version,
                    line,
                });
            }
            "tool" => match args {
                [p] => out.tools.push(p.clone()),
                _ => bad(out),
            },
            // go, toolchain, godebug, retract, ignore, and anything newer.
            _ => {}
        }
    }

    /// `// indirect` exactly, or `// indirect; other notes`.
    fn is_indirect(comment: &str) -> bool {
        let c = comment.trim();
        c == "indirect" || c.starts_with("indirect;")
    }

    /// Split one line into tokens and the text of a trailing `//` comment.
    fn lex(line: &str) -> Result<(Vec<String>, Option<&str>), String> {
        let b = line.as_bytes();
        let mut toks = Vec::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b' ' | b'\t' | b'\r' => i += 1,
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    return Ok((toks, Some(&line[i + 2..])));
                }
                b'(' | b')' => {
                    toks.push(line[i..i + 1].to_string());
                    i += 1;
                }
                b'=' if b.get(i + 1) == Some(&b'>') => {
                    toks.push("=>".into());
                    i += 2;
                }
                b'"' => {
                    let mut s = String::new();
                    i += 1;
                    let mut run = i;
                    loop {
                        match b.get(i) {
                            None => return Err("unterminated quoted string".into()),
                            Some(b'"') => {
                                s.push_str(&line[run..i]);
                                i += 1;
                                break;
                            }
                            Some(b'\\') => {
                                s.push_str(&line[run..i]);
                                // Keep the escaped byte if ASCII; otherwise the
                                // next char starts the following run.
                                match b.get(i + 1) {
                                    Some(c) if c.is_ascii() => {
                                        s.push(char::from(*c));
                                        i += 2;
                                    }
                                    _ => i += 1,
                                }
                                run = i;
                            }
                            Some(_) => i += 1,
                        }
                    }
                    toks.push(s);
                }
                b'`' => {
                    let start = i + 1;
                    let Some(end) = line[start..].find('`') else {
                        return Err("unterminated raw string".into());
                    };
                    toks.push(line[start..start + end].to_string());
                    i = start + end + 1;
                }
                _ => {
                    let start = i;
                    while i < b.len() {
                        let c = b[i];
                        if matches!(c, b' ' | b'\t' | b'\r' | b'(' | b')' | b'"' | b'`')
                            || (c == b'/' && b.get(i + 1) == Some(&b'/'))
                            || (c == b'=' && b.get(i + 1) == Some(&b'>'))
                        {
                            break;
                        }
                        i += 1;
                    }
                    toks.push(line[start..i].to_string());
                }
            }
        }
        Ok((toks, None))
    }

    /// Whether another module could fetch `path`: its first element must
    /// contain a dot (`github.com/...`, `golang.org/...`). Dotless paths are
    /// reserved for the standard library and local-only modules.
    pub fn fetchable(path: &str) -> bool {
        path.split('/')
            .next()
            .is_some_and(|first| first.contains('.'))
    }

    /// The major version a module path requires: `Some(n)` for `/vN` (N >= 2)
    /// and `gopkg.in/x.vN`, `None` when the path carries no suffix.
    pub fn path_major(path: &str) -> Option<u64> {
        let digits = |s: &str| -> Option<u64> {
            if s.is_empty()
                || !s.bytes().all(|c| c.is_ascii_digit())
                || s.starts_with('0') && s != "0"
            {
                return None;
            }
            s.parse().ok()
        };
        if path.starts_with("gopkg.in/") {
            let last = path.rsplit('/').next().unwrap_or(path);
            let (_, v) = last.rsplit_once(".v")?;
            return digits(v);
        }
        let (_, last) = path.rsplit_once('/')?;
        let n = digits(last.strip_prefix('v')?)?;
        (n >= 2).then_some(n)
    }

    /// The major version of a Go semantic version (`v1.2.3`, pseudo-versions,
    /// `-pre`, `+build`, `+incompatible`), or `None` when it is not one.
    pub fn version_major(v: &str) -> Option<u64> {
        let rest = v.strip_prefix('v')?;
        let (rest, build) = match rest.split_once('+') {
            Some((r, b)) => (r, Some(b)),
            None => (rest, None),
        };
        let (core, pre) = match rest.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (rest, None),
        };
        let ident_ok = |s: &str| {
            s.split('.').all(|id| {
                !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        };
        if !pre.is_none_or(ident_ok) || !build.is_none_or(ident_ok) {
            return None;
        }
        let mut parts = core.split('.');
        let mut nums = [0u64; 3];
        for n in &mut nums {
            let p = parts.next()?;
            if p.is_empty()
                || !p.bytes().all(|c| c.is_ascii_digit())
                || (p.len() > 1 && p.starts_with('0'))
            {
                return None;
            }
            *n = p.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(nums[0])
    }

    /// Whether `version` is a valid Go module version for `path`, including
    /// the major-version-suffix rule (`/v2` needs `v2.x.y`; no suffix needs
    /// v0/v1 or `+incompatible`).
    pub fn version_ok(path: &str, version: &str) -> bool {
        let Some(major) = version_major(version) else {
            return false;
        };
        match path_major(path) {
            Some(want) if path.starts_with("gopkg.in/") => {
                major == want || (want <= 1 && major <= 1)
            }
            Some(want) => major == want,
            None => major <= 1 || version.ends_with("+incompatible"),
        }
    }
}

mod go {
    use super::gomod::{GoFile, Replace};
    use super::*;

    #[derive(Debug)]
    struct Man<'f> {
        file: &'f SourceFile,
        parsed: &'f GoFile,
        dir: &'f str,
        is_work: bool,
        module: Option<ModuleIdx>,
        /// Index (into the manifest list) of the go.work that `use`s it.
        work: Option<usize>,
    }

    pub(super) fn assemble(cx: &mut Cx<'_>, files: &[(&SourceFile, GoFile)]) {
        let mut mans: Vec<Man<'_>> = Vec::with_capacity(files.len());
        for (f, parsed) in files {
            for (line, msg) in &parsed.errors {
                cx.diag(
                    f,
                    Some(*line),
                    Severity::Warn,
                    DiagCode::ParseError,
                    msg.clone(),
                );
            }
            let is_work = basename(&f.path) == "go.work";
            let name = if is_work {
                None
            } else {
                parsed.module.as_ref().map(|(p, _)| p.clone())
            };
            if !is_work && name.is_none() {
                cx.diag(
                    f,
                    None,
                    // An empty one only keeps a folder out of the module
                    // around it.
                    match *parsed == GoFile::default() {
                        true => Severity::Info,
                        false => Severity::Warn,
                    },
                    DiagCode::ParseError,
                    "go.mod has no module directive",
                );
            }
            let line = if is_work {
                None
            } else {
                parsed.module.as_ref().map(|(_, l)| *l)
            };
            let module = cx.add_module(Module {
                ecosystem: Ecosystem::Go,
                build_system: BuildSystem::Go,
                path: dirname(&f.path).to_string(),
                manifest_path: f.path.clone(),
                name,
                role: classify_role(&f.path),
                parent: None,
                provenance: f.at(line),
            });
            mans.push(Man {
                file: f,
                parsed,
                dir: dirname(&f.path),
                is_work,
                module,
                work: None,
            });
        }

        let by_dir: HashMap<&str, usize> = mans
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.is_work && m.module.is_some())
            .map(|(i, m)| (m.dir, i))
            .collect();

        // go.work `use` -> parent links.
        for w in 0..mans.len() {
            if !mans[w].is_work {
                continue;
            }
            let (wf, wdir, wmod, wparsed) =
                (mans[w].file, mans[w].dir, mans[w].module, mans[w].parsed);
            for (dir, line) in &wparsed.uses {
                let Some(d) = join_rel(wdir, dir) else {
                    cx.diag(
                        wf,
                        Some(*line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!("use {dir}: outside the repo"),
                    );
                    continue;
                };
                let Some(&m) = by_dir.get(d.as_str()) else {
                    cx.diag(
                        wf,
                        Some(*line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!("use {dir}: no go.mod at {d:?} in this snapshot"),
                    );
                    continue;
                };
                if mans[m].work.is_none() {
                    mans[m].work = Some(w);
                    if let (Some(child), Some(parent)) = (mans[m].module, wmod) {
                        cx.set_parent(child, parent);
                    }
                }
            }
        }

        for (i, man) in mans.iter().enumerate() {
            let Some(midx) = man.module else { continue };
            if man.is_work {
                continue;
            }
            let primary = cx.out.modules[midx.0 as usize].role == crate::model::ModuleRole::Primary;
            if let (true, Some((path, line))) = (primary, &man.parsed.module) {
                if gomod::fetchable(path) {
                    cx.add_publication(Publication {
                        module: midx,
                        coordinate: Coordinate::new(Ecosystem::Go, path),
                        version: None,
                        confidence: Confidence::Exact,
                        provenance: man.file.at(Some(*line)),
                    });
                } else {
                    // `module compliance`: no other repo can require this,
                    // and publishing it would collide across repos.
                    cx.diag(
                        man.file,
                        Some(*line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!(
                            "module path {path:?} has no dot in its first element; not published"
                        ),
                    );
                }
            }

            // Workspace siblings: module path -> module.
            let siblings: HashMap<&str, ModuleIdx> = match man.work {
                Some(w) => mans
                    .iter()
                    .enumerate()
                    .filter(|(j, m)| *j != i && m.work == Some(w))
                    .filter_map(|(_, m)| Some((m.parsed.module.as_ref()?.0.as_str(), m.module?)))
                    .collect(),
                None => HashMap::new(),
            };
            // go.work replaces win over the module's own.
            let work_reps = match man.work {
                Some(w) => replace_index(&mans[w]),
                None => HashMap::new(),
            };
            let own_reps = replace_index(man);

            for req in &man.parsed.requires {
                let parsed = gomod::version_ok(&req.path, &req.version);
                if !parsed {
                    cx.diag(
                        man.file,
                        Some(req.line),
                        Severity::Info,
                        DiagCode::ParseError,
                        format!("{} is not a valid version for {}", req.version, req.path),
                    );
                }
                let rep = find_replace(&work_reps, req).or_else(|| find_replace(&own_reps, req));
                let mut extra = None;
                let target = match rep {
                    Some((r, owner)) if r.is_local() => match join_rel(owner.dir, &r.new) {
                        Some(d) => match by_dir.get(d.as_str()).and_then(|&j| mans[j].module) {
                            Some(t) => Resolution::InternalResolved { module: t },
                            None => Resolution::Unresolved {
                                reason: format!(
                                    "replace => {}: no go.mod at {d:?} in this snapshot",
                                    r.new
                                ),
                            },
                        },
                        None => {
                            cx.diag(
                                owner.file,
                                Some(r.line),
                                Severity::Info,
                                DiagCode::UnevaluatedExpression,
                                format!(
                                    "replace {} => {}: local directory outside the repo; \
                                     resolved by the replaced module path",
                                    r.old, r.new
                                ),
                            );
                            Resolution::Pending
                        }
                    },
                    Some((r, owner)) => {
                        extra = Some((r, owner));
                        Resolution::Pending
                    }
                    None => match siblings.get(req.path.as_str()) {
                        Some(&t) => Resolution::InternalResolved { module: t },
                        None => Resolution::Pending,
                    },
                };
                // `// indirect`: a transitive requirement, flagged so phase 2
                // marks it lock_only (no direct edge for impact()).
                cx.add_dependency(Dependency {
                    use_unknown: false,
                    published: None,
                    module: midx,
                    coordinate: Coordinate::new(Ecosystem::Go, &req.path),
                    raw_name: req.path.clone(),
                    constraint: Some(Constraint {
                        raw: req.version.clone(),
                        parsed,
                    }),
                    locked_version: None,
                    scope: Scope::Compile,
                    source: if req.indirect {
                        DepSource::Indirect
                    } else {
                        DepSource::Declared
                    },
                    target,
                    provenance: man.file.at(Some(req.line)),
                });
                if let Some((r, owner)) = extra {
                    // Go honours `replace` only in the main module (and
                    // go.work is never published): a consumer of this module
                    // resolves the original path, never the replacement.
                    cx.add_dependency(Dependency {
                        use_unknown: false,
                        published: Some(Published::unchecked(why::NOT_PUBLISHED, Vec::new())),
                        module: midx,
                        coordinate: Coordinate::new(Ecosystem::Go, &r.new),
                        raw_name: r.new.clone(),
                        constraint: r.new_version.as_ref().map(|v| Constraint {
                            raw: v.clone(),
                            parsed: gomod::version_ok(&r.new, v),
                        }),
                        locked_version: None,
                        scope: Scope::Compile,
                        source: if req.indirect {
                            DepSource::Indirect
                        } else {
                            DepSource::Declared
                        },
                        target: Resolution::Pending,
                        provenance: owner.file.at(Some(r.line)),
                    });
                }
            }
        }
    }

    type ReplaceIndex<'r, 'm> = HashMap<(&'r str, Option<&'r str>), (&'r Replace, &'m Man<'m>)>;

    /// A manifest's replaces keyed by `(old path, old version)`; the first
    /// of any duplicates wins.
    fn replace_index<'m>(man: &'m Man<'m>) -> ReplaceIndex<'m, 'm> {
        let mut idx = HashMap::new();
        for r in &man.parsed.replaces {
            idx.entry((r.old.as_str(), r.old_version.as_deref()))
                .or_insert((r, man));
        }
        idx
    }

    /// The replace that applies to a require: an exact-version match beats a
    /// wildcard one.
    fn find_replace<'r, 'm>(
        idx: &ReplaceIndex<'r, 'm>,
        req: &gomod::Require,
    ) -> Option<(&'r Replace, &'m Man<'m>)> {
        idx.get(&(req.path.as_str(), Some(req.version.as_str())))
            .or_else(|| idx.get(&(req.path.as_str(), None)))
            .copied()
    }
}

// ---------------------------------------------------------------------------
// Cargo
// ---------------------------------------------------------------------------

/// Whether a Cargo version requirement (`1.2`, `^1`, `~0.3.1`, `>=1, <2`,
/// `1.*`, `=1.0.0-beta.2`, `*`) is well formed.
pub fn cargo_req_ok(req: &str) -> bool {
    let req = req.trim();
    if req.is_empty() {
        return false;
    }
    req.split(',').all(|c| {
        let c = c.trim();
        let c = [">=", "<=", "=", ">", "<", "~", "^"]
            .iter()
            .find_map(|op| c.strip_prefix(op))
            .unwrap_or(c)
            .trim();
        if c == "*" || c == "x" || c == "X" {
            return true;
        }
        let (c, build) = match c.split_once('+') {
            Some((a, b)) => (a, Some(b)),
            None => (c, None),
        };
        let (core, pre) = match c.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (c, None),
        };
        let ident_ok = |s: &str| {
            s.split('.').all(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        };
        if !pre.is_none_or(ident_ok) || !build.is_none_or(ident_ok) {
            return false;
        }
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return false;
        }
        if (pre.is_some() || build.is_some()) && parts.len() != 3 {
            return false;
        }
        let mut wild = false;
        for p in &parts {
            let is_wild = matches!(*p, "*" | "x" | "X");
            if is_wild {
                wild = true;
            } else if wild || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        !(wild && (pre.is_some() || build.is_some()))
    })
}

mod cargo {
    use super::toml::{self, Table, Value};
    use std::cell::OnceCell;
    use std::rc::Rc;

    use super::*;
    use crate::facts::locks::LockCaps;
    use crate::facts::locks::cargo::join;
    use crate::facts::locks::join::{Place, cut_files};
    use crate::folders::{Folders, Spans, Starts, from_folder, is_in};
    use crate::globs::{self, Glob, UsedUp, Work};

    mod locals;

    #[derive(Debug)]
    struct Man<'f> {
        file: &'f SourceFile,
        table: &'f Table,
        dir: &'f str,
        package: Option<&'f Table>,
        workspace: Option<&'f Table>,
        name: Option<&'f str>,
        module: Option<ModuleIdx>,
        /// Index of the workspace root manifest (itself for a root).
        root: Option<usize>,
        belongs: Belongs,
        /// The folder whose lockfile lists it.
        lock_dir: &'f str,
    }

    /// What is known of [`Man::root`].
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    enum Belongs {
        #[default]
        Known,
        /// Cargo can find another root, or none: on another system, or
        /// because it can read a manifest that we cannot.
        Unclear,
        /// It is said to be in a workspace that is not there. Cargo does not
        /// build it.
        Nowhere,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Normal,
        Dev,
        Build,
    }

    /// One dependency's fields, from a string or a table.
    #[derive(Debug, Default, Clone, Copy)]
    struct Spec<'t> {
        version: Option<&'t str>,
        path: Option<&'t str>,
        git: Option<&'t str>,
        branch: Option<&'t str>,
        tag: Option<&'t str>,
        rev: Option<&'t str>,
        package: Option<&'t str>,
        registry: Option<&'t str>,
        registry_index: Option<&'t str>,
        optional: bool,
        features: &'t [Value],
        default_features: Option<bool>,
        workspace: bool,
    }

    fn spec_of(v: &Value) -> Option<Spec<'_>> {
        match v {
            Value::Str(s) => Some(Spec {
                version: Some(s),
                ..Spec::default()
            }),
            Value::Table(t) => Some(Spec {
                version: t.str("version"),
                path: t.str("path"),
                git: t.str("git"),
                branch: t.str("branch"),
                tag: t.str("tag"),
                rev: t.str("rev"),
                package: t.str("package"),
                registry: t.str("registry"),
                registry_index: t.str("registry-index"),
                optional: t.bool("optional").unwrap_or(false),
                features: t.array("features").unwrap_or(&[]),
                default_features: t
                    .bool("default-features")
                    .or_else(|| t.bool("default_features")),
                workspace: t.bool("workspace").unwrap_or(false),
            }),
            _ => None,
        }
    }

    /// The dependency tables of a manifest, including `[target.*.*]`.
    fn dep_tables(t: &Table) -> Vec<(Kind, &Table)> {
        fn collect<'t>(t: &'t Table, out: &mut Vec<(Kind, &'t Table)>) {
            for (key, kind) in [
                ("dependencies", Kind::Normal),
                ("dev-dependencies", Kind::Dev),
                ("dev_dependencies", Kind::Dev),
                ("build-dependencies", Kind::Build),
                ("build_dependencies", Kind::Build),
            ] {
                if let Some(d) = t.table(key) {
                    out.push((kind, d));
                }
            }
        }
        let mut out = Vec::new();
        collect(t, &mut out);
        if let Some(targets) = t.table("target") {
            for e in targets.entries() {
                if let Value::Table(tt) = &e.value {
                    collect(tt, &mut out);
                }
            }
        }
        out
    }

    fn str_list(t: Option<&Table>, key: &str) -> Vec<String> {
        t.and_then(|t| t.array(key))
            .map(|a| {
                a.iter()
                    .filter_map(|v| match v {
                        Value::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A workspace's `members` and `exclude`, read once, as Cargo compares
    /// them with the path of a manifest: each is the start of a path, as it
    /// is written. So `.` is the start of every path, `m/../n` of none, and a
    /// glob only of a folder that has that very name.
    #[derive(Debug, Default)]
    struct WsSets {
        explicit: Starts,
        exclude: Starts,
        /// The folders of the snapshot whose manifests they are starts of.
        explicit_at: Spans,
        exclude_at: Spans,
        /// Something is excluded, and an entry has a `\\`: that separates
        /// folders only on Windows. Here it does as well.
        unclear: bool,
        /// Whether the workspace leaves out its own root depends on that.
        own_unclear: bool,
    }

    impl WsSets {
        /// `at`: the place of the workspace among the folders.
        fn of(ws: &Table, folders: &Folders<'_>, at: usize) -> Self {
            let (members, exclude) = (str_list(Some(ws), "members"), str_list(Some(ws), "exclude"));
            if exclude.is_empty() {
                return WsSets::default();
            }
            let mut entries = members.iter().chain(&exclude);
            let unclear = entries.any(|e| e.contains('\\'));
            let starts = |all: &[String]| Starts::new(all.iter().filter_map(|e| as_start(e)));
            // On another system no folder has a name with a `\\`.
            let names_own = |all: &[String], windows: bool| {
                all.iter()
                    .filter(|e| windows || !e.contains('\\'))
                    .any(|e| matches!(as_start(e).as_deref(), Some("" | "Cargo.toml")))
            };
            let own = |windows| names_own(&exclude, windows) && !names_own(&members, windows);
            let own_unclear = own(true) != own(false);
            let (explicit, exclude) = (starts(&members), starts(&exclude));
            WsSets {
                explicit_at: explicit.spans(folders, at, "Cargo.toml"),
                exclude_at: exclude.spans(folders, at, "Cargo.toml"),
                explicit,
                exclude,
                unclear,
                own_unclear,
            }
        }

        /// Whether the package in this folder is left out: `exclude` beats a
        /// glob in `members`, and an exact entry there beats `exclude`.
        fn excludes(&self, folder: usize) -> bool {
            self.exclude_at.has(folder) && !self.explicit_at.has(folder)
        }

        /// The same for a folder that has no manifest in the snapshot, by its
        /// path from the workspace.
        fn excludes_path(&self, rel: &str) -> bool {
            if self.exclude.is_empty() {
                return false;
            }
            let manifest = match rel {
                "" => "Cargo.toml".to_string(),
                _ => format!("{rel}/Cargo.toml"),
            };
            self.exclude.has_start_of(&manifest) && !self.explicit.has_start_of(&manifest)
        }
    }

    /// An entry of `members` or `exclude` as the start of paths below the
    /// workspace; `""` is that of all. `None`: it is the start of none.
    fn as_start(entry: &str) -> Option<String> {
        let parts: Vec<&str> = entry
            .split(['/', '\\'])
            .filter(|p| !matches!(*p, "" | "."))
            .collect();
        // Of an absolute path only the top is sure to be above the workspace.
        let elsewhere = entry.starts_with('/') && !parts.is_empty();
        (!elsewhere && !parts.contains(&"..")).then(|| parts.join("/"))
    }

    /// Where a package says that its workspace is.
    #[derive(Debug, Clone, Copy)]
    enum Pointer {
        To(usize),
        /// In this folder, whose manifest could not be read.
        Unread(usize),
        /// Where there is none.
        Nowhere,
    }

    /// The manifests of a snapshot and how they lie to each other.
    struct Layout<'f> {
        /// The folders that have a manifest, read or not.
        folders: Folders<'f>,
        /// The manifest in each folder, if it was read.
        man_in: Vec<Option<usize>>,
        /// The places in `folders` whose manifest could not be read.
        unread: Vec<usize>,
        /// The manifests that were read, by folder.
        by_dir: HashMap<&'f str, usize>,
        /// The folder of each manifest.
        folder_of: Vec<usize>,
        /// `members` and `exclude` of each manifest that is a workspace.
        sets: Vec<Option<WsSets>>,
        /// Where `package.workspace` of each manifest leads, if it has one.
        pointers: Vec<Option<Pointer>>,
        /// Whether each folder has a lockfile.
        has_lock: Vec<bool>,
    }

    /// The workspace of a manifest, as [`Man`] has it.
    struct Found<'f> {
        root: Option<usize>,
        belongs: Belongs,
        lock_dir: &'f str,
    }

    impl<'f> Layout<'f> {
        fn of(mans: &[Man<'f>], input: &ParseInput<'f>) -> Self {
            let (files, unread) = (input.files, input.unread);
            let paths = files.iter().map(|f| &f.path).chain(unread);
            let manifests = paths.filter(|p| basename(p) == "Cargo.toml");
            let folders = Folders::new(manifests.map(|p| dirname(p)));
            let mut man_in = vec![None; folders.len()];
            let folder_of: Vec<usize> = mans
                .iter()
                .map(|m| folders.find(m.dir).unwrap_or_default())
                .collect();
            for (i, at) in folder_of.iter().enumerate() {
                man_in[*at] = Some(i);
            }
            let sets = mans
                .iter()
                .zip(&folder_of)
                .map(|(m, at)| Some(WsSets::of(m.workspace?, &folders, *at)))
                .collect();
            let mut has_lock = vec![false; folders.len()];
            for f in files.iter().filter(|f| basename(&f.path) == "Cargo.lock") {
                if let Some(at) = folders.find(dirname(&f.path)) {
                    has_lock[at] = true;
                }
            }
            let by_dir: HashMap<&str, usize> =
                mans.iter().enumerate().map(|(i, m)| (m.dir, i)).collect();
            let pointer = |m: &Man<'_>| {
                let to = m.package?.str("workspace")?;
                let Some(dir) = join_rel(m.dir, to) else {
                    return Some(Pointer::Nowhere);
                };
                Some(match (by_dir.get(dir.as_str()), folders.find(&dir)) {
                    (Some(&r), _) if mans[r].workspace.is_some() => Pointer::To(r),
                    (None, Some(folder)) => Pointer::Unread(folder),
                    _ => Pointer::Nowhere,
                })
            };
            Layout {
                pointers: mans.iter().map(pointer).collect(),
                unread: (0..folders.len())
                    .filter(|at| man_in[*at].is_none())
                    .collect(),
                by_dir,
                sets,
                has_lock,
                man_in,
                folder_of,
                folders,
            }
        }

        /// The workspace that Cargo finds for manifest `i`.
        fn find(&self, mans: &[Man<'f>], i: usize) -> Found<'f> {
            // The folders of the workspaces that it can be in, but that is
            // not sure: it depends on the system, or the manifest there could
            // not be read. The nearest first.
            let mut in_doubt: Vec<usize> = Vec::new();
            let (root, mut belongs) = self.find_root(mans, i, &mut in_doubt);
            let mut place = self.folder_of[root.unwrap_or(i)];
            if !in_doubt.is_empty() {
                belongs = Belongs::Unclear;
                // It can also be in none, and have a lockfile of its own.
                place = [place, self.folder_of[i]]
                    .into_iter()
                    .chain(in_doubt)
                    .find(|at| self.has_lock[*at])
                    .unwrap_or(place);
            }
            Found {
                root,
                belongs,
                lock_dir: self.folders.path(place),
            }
        }

        fn find_root(
            &self,
            mans: &[Man<'_>],
            i: usize,
            in_doubt: &mut Vec<usize>,
        ) -> (Option<usize>, Belongs) {
            let folder = self.folder_of[i];
            // A workspace that leaves out its own root can be in another one.
            let own = self.sets[i].as_ref();
            if own.is_some_and(|set| !set.excludes(folder) && !set.own_unclear) {
                return (Some(i), Belongs::Known);
            }
            // `package.workspace` decides, also for the packages below.
            let to = |pointer: Pointer, in_doubt: &mut Vec<usize>| match pointer {
                Pointer::To(r) => {
                    if self.sets[r].as_ref().is_some_and(|ws| ws.unclear) {
                        in_doubt.push(self.folder_of[r]);
                    }
                    (Some(r), Belongs::Known)
                }
                Pointer::Unread(folder) => {
                    in_doubt.push(folder);
                    (None, Belongs::Known)
                }
                Pointer::Nowhere => (None, Belongs::Nowhere),
            };
            if let Some(root) = self.pointers[i] {
                return to(root, in_doubt);
            }
            if own.is_some_and(|set| set.own_unclear) {
                in_doubt.push(folder);
            }
            let mut next = self.folders.above(folder);
            while let Some(above) = next {
                #[cfg(test)]
                globs::STEPS.with(|n| n.set(n.get() + 1));
                next = self.folders.above(above);
                let Some(r) = self.man_in[above] else {
                    // It is there and could not be read. Cargo can find a
                    // workspace in it that owns the package.
                    in_doubt.push(above);
                    continue;
                };
                if mans[r].module.is_none() {
                    continue;
                }
                if let Some(ws) = &self.sets[r] {
                    // The nearest ancestor workspace owns the package unless
                    // it excludes it; then the next one may. A package below
                    // a workspace that is neither listed in `members` nor
                    // excluded is a cargo error unless it is a path
                    // dependency of a member (an implicit member), so it is
                    // accepted too.
                    if ws.unclear {
                        in_doubt.push(above);
                    }
                    if !ws.excludes(folder) {
                        return (Some(r), Belongs::Known);
                    }
                } else if let Some(root) = self.pointers[r] {
                    return to(root, in_doubt);
                }
            }
            // Its own root either way, if there is no other one.
            in_doubt.retain(|at| *at != folder);
            (own.map(|_| i), Belongs::Known)
        }
    }

    /// The package version, following `version.workspace = true`.
    fn package_version<'t>(mans: &[Man<'t>], i: usize) -> Option<&'t str> {
        let pkg = mans[i].package?;
        match pkg.get("version")? {
            Value::Str(s) => Some(s),
            Value::Table(t) if t.bool("workspace") == Some(true) => {
                let root = mans[i].root?;
                mans[root].workspace?.table("package")?.str("version")
            }
            _ => None,
        }
    }

    /// Whether package `i` may be published: `publish = false` or `[]`
    /// keeps it off every registry; `publish.workspace = true` follows
    /// `[workspace.package]`. `None` when that cannot be settled.
    fn publish_of(mans: &[Man<'_>], i: usize) -> Option<bool> {
        fn literal(v: Option<&Value>) -> Option<bool> {
            match v {
                None => Some(true),
                Some(Value::Bool(b)) => Some(*b),
                Some(Value::Array(a)) => Some(!a.is_empty()),
                Some(_) => None,
            }
        }
        let pkg = mans[i].package?;
        match pkg.get("publish") {
            Some(Value::Table(t)) if t.bool("workspace") == Some(true) => {
                let root = mans[i].root?;
                literal(mans[root].workspace?.table("package")?.get("publish"))
            }
            v => literal(v),
        }
    }

    pub(super) fn assemble(
        cx: &mut Cx<'_>,
        tomls: &[(&SourceFile, Table)],
        locks: &[(&SourceFile, Table)],
        input: &ParseInput<'_>,
    ) {
        let mut mans: Vec<Man<'_>> = Vec::with_capacity(tomls.len());
        for (f, t) in tomls {
            let package = t.table("package").or_else(|| t.table("project"));
            let workspace = t.table("workspace");
            let name = package.and_then(|p| p.str("name"));
            if package.is_some() && name.is_none() {
                cx.diag(
                    f,
                    package.map(|p| p.line),
                    Severity::Warn,
                    DiagCode::ParseError,
                    "[package] has no literal name",
                );
            }
            let declares = || {
                [
                    "dependencies",
                    "dev-dependencies",
                    "build-dependencies",
                    "target",
                ]
                .iter()
                .any(|k| t.table(k).is_some())
            };
            let module = if package.is_some() || workspace.is_some() {
                // Cargo does not build such a workspace.
                if package.is_none() && declares() {
                    cx.diag(
                        f,
                        None,
                        Severity::Warn,
                        DiagCode::ParseError,
                        "dependencies of a [workspace] without a [package]; not extracted",
                    );
                }
                // A package cites its `name = "..."` line; a virtual
                // workspace (no name) its `[workspace]` header.
                let line = package
                    .and_then(|p| p.entry("name"))
                    .map(|e| e.line)
                    .or(package.or(workspace).map(|t| t.line));
                cx.add_module(Module {
                    ecosystem: Ecosystem::Cargo,
                    build_system: BuildSystem::Cargo,
                    path: dirname(&f.path).to_string(),
                    manifest_path: f.path.clone(),
                    name: name.map(str::to_string),
                    role: classify_role(&f.path),
                    parent: None,
                    provenance: f.at(line),
                })
            } else {
                if declares() {
                    cx.diag(
                        f,
                        None,
                        Severity::Warn,
                        DiagCode::ParseError,
                        "dependencies without a [package] or a [workspace]; not extracted",
                    );
                }
                None
            };
            mans.push(Man {
                file: f,
                table: t,
                dir: dirname(&f.path),
                package,
                workspace,
                name,
                module,
                root: None,
                belongs: Belongs::Known,
                lock_dir: dirname(&f.path),
            });
        }
        let by_dir: HashMap<&str, usize> = mans
            .iter()
            .enumerate()
            .filter(|(_, m)| m.module.is_some())
            .map(|(i, m)| (m.dir, i))
            .collect();
        let layout = Layout::of(&mans, input);
        for i in 0..mans.len() {
            let found = layout.find(&mans, i);
            mans[i].root = found.root;
            mans[i].belongs = found.belongs;
            mans[i].lock_dir = found.lock_dir;
            if let (Some(r), Some(child)) = (mans[i].root, mans[i].module) {
                if let Some(parent) = mans[r].module {
                    cx.set_parent(child, parent);
                }
            }
        }

        // Members that have no manifest here: not in the tree, or a link.
        let have: HashSet<&str> = cx
            .files
            .iter()
            .filter(|p| basename(p) == "Cargo.toml")
            .map(|p| dirname(p))
            .collect();
        let (roots, all): (Vec<_>, Vec<crate::members::Workspace<'_>>) = mans
            .iter()
            .filter_map(|man| Some((man, man.workspace?)))
            .map(|(man, ws)| {
                let members = str_list(Some(ws), "members");
                let mut exclude = str_list(Some(ws), "exclude");
                // As [`WsSets`] has it: such an entry is stronger, for all.
                let is_all = |e: &String| as_start(e).is_some_and(|e| e.is_empty());
                if members.iter().any(is_all) {
                    exclude.clear();
                }
                let line = ws.entry("members").map(|e| e.line);
                (
                    (man.file, line),
                    crate::members::Workspace {
                        dir: man.dir,
                        members: crate::members::Members::new(
                            members.iter().map(String::as_str),
                            crate::members::Syntax::Cargo,
                        ),
                        // One with a `\\` leaves out a folder on Windows only.
                        exclude: exclude
                            .iter()
                            .filter(|e| !e.contains('\\'))
                            .filter_map(|e| as_start(e))
                            .collect(),
                    },
                )
            })
            .unzip();
        let found = crate::members::notes_with_submodules(&all, cx.symlinks, &cx.submodules, &have);
        let hidden: HashSet<String> = all
            .iter()
            .zip(&found)
            .filter(|(_, found)| found.hidden)
            .map(|(w, _)| w.dir.to_string())
            .collect();
        for ((file, line), found) in roots.into_iter().zip(found) {
            if let Some(msg) = found.note {
                cx.diag(
                    file,
                    line,
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    msg,
                );
            }
        }

        // Publications and declared dependencies.
        for (i, man) in mans.iter().enumerate() {
            let (Some(midx), Some(pkg)) = (man.module, man.package) else {
                continue;
            };
            let primary = cx.out.modules[midx.0 as usize].role == crate::model::ModuleRole::Primary;
            let publish = publish_of(&mans, i);
            // The verdict of every row of a package that publishes nothing
            // (or may not); `None` leaves it to `published::annotate`.
            let unpublished = if !primary || man.name.is_none() || publish == Some(false) {
                Some(Published::unchecked(why::NOT_PUBLISHED, Vec::new()))
            } else if publish.is_none() {
                Some(Published::unchecked(why::COMPUTED_CONFIG, Vec::new()))
            } else {
                None
            };
            // An unsettled `publish` still links: a missed edge is worse.
            if let (true, Some(name), true) = (primary, man.name, publish != Some(false)) {
                let line = pkg.entry("name").map(|e| e.line);
                cx.add_publication(Publication {
                    module: midx,
                    coordinate: Coordinate::new(Ecosystem::Cargo, name),
                    version: package_version(&mans, i).map(str::to_string),
                    confidence: Confidence::Exact,
                    provenance: man.file.at(line),
                });
            }
            let ws_deps = man
                .root
                .and_then(|r| mans[r].workspace)
                .and_then(|w| w.table("dependencies"));
            for (kind, deps) in dep_tables(man.table) {
                for e in deps.entries() {
                    let Some(own) = spec_of(&e.value) else {
                        cx.diag(
                            man.file,
                            Some(e.line),
                            Severity::Warn,
                            DiagCode::ParseError,
                            format!("dependency {:?} is neither a string nor a table", e.key),
                        );
                        continue;
                    };
                    let (spec, base_dir, source) = if own.workspace {
                        let inherited = ws_deps.and_then(|w| w.get(&e.key)).and_then(spec_of);
                        match (inherited, man.root) {
                            (Some(ws), Some(r)) => (
                                Spec {
                                    optional: own.optional,
                                    workspace: false,
                                    ..ws
                                },
                                mans[r].dir,
                                DepSource::WorkspaceInherited,
                            ),
                            _ => {
                                cx.diag(
                                    man.file,
                                    Some(e.line),
                                    Severity::Warn,
                                    DiagCode::ParseError,
                                    if man.root.is_some() {
                                        format!(
                                            "{} = {{ workspace = true }} but the workspace has \
                                             no such [workspace.dependencies] entry",
                                            e.key
                                        )
                                    } else {
                                        format!(
                                            "{} = {{ workspace = true }} but the package is not \
                                             a member of any workspace in this snapshot",
                                            e.key
                                        )
                                    },
                                );
                                cx.add_dependency(Dependency {
                                    use_unknown: false,
                                    published: unpublished.clone(),
                                    module: midx,
                                    coordinate: Coordinate::new(Ecosystem::Cargo, &e.key),
                                    raw_name: e.key.clone(),
                                    constraint: None,
                                    locked_version: None,
                                    scope: scope_of(kind, own.optional),
                                    source: DepSource::WorkspaceInherited,
                                    target: Resolution::Unresolved {
                                        reason: if man.root.is_some() {
                                            "no such [workspace.dependencies] entry".into()
                                        } else {
                                            "`workspace = true` outside any workspace".into()
                                        },
                                    },
                                    provenance: man.file.at(Some(e.line)),
                                });
                                continue;
                            }
                        }
                    } else {
                        (own, man.dir, DepSource::Declared)
                    };
                    let real = spec.package.unwrap_or(&e.key);
                    let constraint = match (spec.version, spec.git) {
                        (Some(v), _) => {
                            let parsed = cargo_req_ok(v);
                            if !parsed {
                                cx.diag(
                                    man.file,
                                    Some(e.line),
                                    Severity::Info,
                                    DiagCode::ParseError,
                                    format!("{real}: unparsable version requirement {v:?}"),
                                );
                            }
                            Some(Constraint {
                                raw: v.to_string(),
                                parsed,
                            })
                        }
                        (None, Some(url)) => Some(Constraint {
                            raw: git_spec(url, &spec),
                            parsed: false,
                        }),
                        (None, None) => None,
                    };
                    let target = match spec.path {
                        Some(p) => match join_rel(base_dir, p) {
                            Some(d) => match by_dir
                                .get(d.as_str())
                                .filter(|&&j| mans[j].package.is_some())
                                .and_then(|&j| mans[j].module)
                            {
                                Some(t) => Resolution::InternalResolved { module: t },
                                None => Resolution::Unresolved {
                                    reason: format!(
                                        "path = {p:?}: no Cargo package at {d:?} in this snapshot"
                                    ),
                                },
                            },
                            None => Resolution::Unresolved {
                                reason: format!("path = {p:?} is outside the repo"),
                            },
                        },
                        None => Resolution::Pending,
                    };
                    // A git dependency with no `version` cannot be published
                    // as written (its constraint is the git spec).
                    let published = unpublished.clone().or_else(|| {
                        (spec.version.is_none() && spec.git.is_some())
                            .then(|| Published::unchecked(why::COMPUTED_CONFIG, Vec::new()))
                    });
                    cx.add_dependency(Dependency {
                        use_unknown: false,
                        published,
                        module: midx,
                        coordinate: Coordinate::new(Ecosystem::Cargo, real),
                        raw_name: real.to_string(),
                        constraint,
                        locked_version: None,
                        scope: scope_of(kind, spec.optional),
                        source,
                        target,
                        provenance: man.file.at(Some(e.line)),
                    });
                }
            }
        }

        // The manifests that the lockfile in each folder is in force for:
        // those of its workspace, or the lone package.
        let mut covered: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, m) in mans.iter().enumerate() {
            let dir = m.root.map_or(m.dir, |r| mans[r].dir);
            covered.entry(dir).or_default().push(i);
        }
        let declared = declared_scopes(&cx.out.dependencies);
        for (f, t) in locks {
            let of = covered.get(dirname(&f.path)).map_or(&[][..], Vec::as_slice);
            lockfile(cx, &mans, of, &declared, f, t);
        }
        join_locks(cx, &mans, &layout, &hidden, input);
    }

    /// The scope of each crate that a module declares, the strongest one, to
    /// give its locked rows the same.
    fn declared_scopes(all: &[Dependency]) -> HashMap<(ModuleIdx, String), Scope> {
        #[cfg(test)]
        super::tests::DECLARATIONS_READ.with(|n| n.set(n.get() + all.len()));
        let mut declared: HashMap<(ModuleIdx, String), Scope> = HashMap::new();
        for d in all {
            if d.coordinate.ecosystem == Ecosystem::Cargo && d.source != DepSource::Locked {
                let k = (d.module, d.coordinate.name.clone());
                let s = declared.entry(k).or_insert(d.scope);
                if scope_rank(d.scope) < scope_rank(*s) {
                    *s = d.scope;
                }
            }
        }
        declared
    }

    /// The folders whose Cargo configuration decides on a lockfile, or cannot be
    /// read: also when `.cargo` itself is a link or a submodule, whose files
    /// are not in the tree. It holds for all that lies below them. What decides
    /// is a `[patch]`, an `include` of a file that can have one, and a
    /// `resolver.lockfile-path`, which names another lockfile. And `paths`: a
    /// folder in it takes the place of a crate, and Cargo fails if one is not
    /// there or if it is no list.
    fn configured_patches(input: &ParseInput<'_>) -> Starts {
        let there = OnceCell::new();
        let includes = |f: &SourceFile, all: &Value| {
            let Value::Array(all) = all else { return true };
            let there = || there.get_or_init(|| There::of(input));
            !all.iter().all(|one| passes_over(&f.path, one, there))
        };
        let decides = |f: &&SourceFile| {
            let text = std::str::from_utf8(&f.bytes).ok();
            let table = text.and_then(|t| toml::parse(t, input.limits.max_nesting).ok());
            table.is_none_or(|t| {
                let resolver = t.table("resolver");
                let no_paths = |v: &Value| matches!(v, Value::Array(all) if all.is_empty());
                t.get("patch").is_some()
                    || t.get("paths").is_some_and(|v| !no_paths(v))
                    || t.get("include").is_some_and(|all| includes(f, all))
                    || resolver.is_some_and(|r| r.get("lockfile-path").is_some())
            })
        };
        let read = input.files.iter().filter(|f| is_cargo_config(&f.path));
        let unread = input.unread.iter().filter(|p| is_cargo_config(p));
        let paths = read.filter(decides).map(|f| &f.path).chain(unread);
        let links = input.symlinks.iter();
        let away = links.chain(input.gitlinks.iter().map(|g| &g.path));
        let away = away.filter(|p| basename(p) == ".cargo");
        let folders = paths.map(|p| dirname(p)).chain(away.map(|p| &p[..]));
        Starts::new(folders.map(|p| dirname(p).to_string()))
    }

    /// What a path in the configuration of Cargo can lead to, in lower case.
    struct There {
        /// Also folders with the name of such a file, but none within another
        /// one: see [`super::folders_for_config`].
        files: HashSet<String>,
        /// Links and submodules: what lies below them is not known.
        away: HashSet<String>,
    }

    impl There {
        fn of(input: &ParseInput<'_>) -> Self {
            let files = input.files.iter().map(|f| &f.path).chain(input.unread);
            let away = input.symlinks.iter();
            let away = away.chain(input.gitlinks.iter().map(|g| &g.path));
            There {
                files: files.map(|p| p.to_lowercase()).collect(),
                away: away.map(|p| p.to_lowercase()).collect(),
            }
        }

        /// Whether nothing can be at a path of the repository.
        fn has_none_at(&self, path: &str) -> bool {
            let path = path.to_lowercase();
            let mut above = path.match_indices('/').map(|(at, _)| &path[..at]);
            let is_known = |path: &str| !self.files.contains(path) && !self.away.contains(path);
            is_known(&path) && above.all(is_known)
        }
    }

    /// Whether Cargo passes over an entry of `include` in the configuration at
    /// `config`: it is `optional`, and there is no such file. Tried with Cargo
    /// 1.100. What it does not take for a path, a folder with that name, and one
    /// that leads out of the repository, is not passed over.
    fn passes_over<'t>(config: &str, one: &Value, there: impl Fn() -> &'t There) -> bool {
        /// Longer than any path that a system opens.
        const MAX_PATH: usize = 4096;
        /// The most folders on the way that are looked at.
        const MAX_FOLDERS: usize = 64;
        let Value::Table(one) = one else { return false };
        let (Some(Value::Str(path)), Some(Value::Bool(true))) =
            (one.get("path"), one.get("optional"))
        else {
            return false;
        };
        let is_plain = path.len() <= MAX_PATH
            && path.ends_with(".toml")
            && basename(path) != ".toml"
            && path.trim() == path
            && !path.contains(['\\', '{', '}', '\0']);
        let at = is_plain.then(|| join_rel(dirname(config), path)).flatten();
        at.is_some_and(|at| at.matches('/').count() <= MAX_FOLDERS && there().has_none_at(&at))
    }

    /// Fill [`ParseOutput::locks`]: every `Cargo.lock`, and under each the
    /// modules it is in force for. `hidden`: the folders of the workspaces
    /// that can have a member behind a link.
    fn join_locks(
        cx: &mut Cx<'_>,
        mans: &[Man<'_>],
        layout: &Layout<'_>,
        hidden: &HashSet<String>,
        input: &ParseInput<'_>,
    ) {
        let files = input.files;
        let patched_from_outside = configured_patches(input);
        let mut listed: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, m) in mans.iter().enumerate() {
            // Cargo does not build one that is nowhere.
            if m.belongs != Belongs::Nowhere {
                listed.entry(m.lock_dir).or_default().push(i);
            }
        }
        let cut = cut_files(&cx.out.diagnostics.as_slice());
        let mut ways = Ways::new(mans, layout);
        let mut work = Work::new(globs::MAX_STEPS);
        for f in files.iter().filter(|f| basename(&f.path) == "Cargo.lock") {
            let dir = dirname(&f.path);
            let mut listed = listed.remove(dir).unwrap_or_default();
            // The rest are of another workspace, or of none, which has no
            // lockfile, if they are not of this one.
            let is_here = |i: &usize| mans[mans[*i].root.unwrap_or(*i)].dir == dir;
            let covered: Vec<usize> = listed.iter().copied().filter(is_here).collect();
            // Cargo does not build a package that is below a workspace and
            // no member of it, so no lockfile is in force for one.
            let members = match members(&mut ways, &covered, &cut, &mut work) {
                Members::Found(_) if hidden.contains(dir) => Members::Unknown,
                found => found,
            };
            if let Members::Found(members) = &members {
                let is_unclear = |i: usize| mans[i].belongs == Belongs::Unclear;
                listed.retain(|i| members.contains(i) || is_unclear(*i));
            }
            // The root is one, whoever else is.
            let is_known = |i: usize| {
                mans[i].belongs == Belongs::Known
                    && (members != Members::NotSearched || mans[i].root == Some(i))
            };
            let mut inside: Vec<usize> = match &members {
                Members::Found(found) => found.iter().copied().collect(),
                Members::Unknown | Members::NotSearched => covered.clone(),
            };
            inside.sort_unstable();
            let is_inside = |i: &usize| inside.binary_search(i).is_ok();
            let unsure: Vec<usize> = listed.iter().copied().filter(|i| !is_inside(i)).collect();
            // They all have the same root manifest: the one beside the file.
            let root = covered.first().map(|&i| mans[i].root.unwrap_or(i));
            let locals = locals::locals(&mut ways, root, &inside, &unsure, &cut, &mut work);
            let has_replace = root.is_some_and(|r| mans[r].table.get("replace").is_some());
            let covered = join::Covered {
                all_known: locals.all_known
                    && matches!(members, Members::Found(_))
                    && !patched_from_outside.has_start_of(dir),
                has_replace,
                packages: locals.packages,
                patches: locals.patches,
                modules: listed
                    .into_iter()
                    .filter_map(|i| {
                        Some(join::Module {
                            module: mans[i].module?,
                            package: *locals.at.get(&i)?,
                            in_force: is_known(i),
                        })
                    })
                    .collect(),
            };
            let occurrence = join::occurrence(f, &covered, cx.limits, &LockCaps::DEFAULT);
            cx.out.locks.push(occurrence);
        }
    }

    /// Most globs in the `members` of a workspace that are tried, and the
    /// longest one.
    const MAX_MEMBER_GLOBS: usize = 256;
    const MAX_MEMBER_GLOB: usize = 256;

    /// The members of a workspace.
    #[derive(Debug, PartialEq, Eq)]
    enum Members {
        Found(HashSet<usize>),
        /// A manifest that is not there or not read in full, or a glob that
        /// we do not read, can lead to more than we find.
        Unknown,
        /// Finding them takes more globs or steps than there may be.
        NotSearched,
    }

    /// The members of the workspace that the manifests `covered` lie in, as
    /// Cargo finds them: the root, what `members` names, and every path
    /// dependency of a member that lies below the root and is not excluded.
    fn members(
        ways: &mut Ways<'_, '_>,
        covered: &[usize],
        cut: &HashSet<String>,
        work: &mut Work,
    ) -> Members {
        match find_members(ways, covered, cut, work) {
            Ok(Some(found)) => Members::Found(found),
            Ok(None) => Members::Unknown,
            Err(UsedUp) => Members::NotSearched,
        }
    }

    /// Where a path dependency leads.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    enum Way<'t> {
        /// To the folder of this manifest.
        To(usize),
        /// To a folder without one that was read: this path, from the folder
        /// of this manifest.
        Gone(usize, &'t str),
    }

    /// What the declarations of a manifest lead to, each thing once.
    #[derive(Debug)]
    struct Leads<'t> {
        /// Whether all of its declarations were read.
        in_full: bool,
        ways: Vec<Way<'t>>,
        /// The names of those that the workspace states.
        inherited: Vec<&'t str>,
    }

    /// Where the path dependencies of a snapshot lead. A path is followed
    /// once, however many declarations inherit it, and a manifest is gone
    /// through once, however many workspaces lead to it.
    struct Ways<'m, 't> {
        mans: &'m [Man<'t>],
        layout: &'m Layout<'t>,
        leads: HashMap<usize, Rc<Leads<'t>>>,
        /// What each asks for ([`locals`]).
        asks: HashMap<usize, Rc<locals::Asks<'t>>>,
        /// Those that a workspace states, by the text of the path.
        inherited: HashMap<(usize, Place<'t>), Option<Way<'t>>>,
    }

    impl<'m, 't> Ways<'m, 't> {
        fn new(mans: &'m [Man<'t>], layout: &'m Layout<'t>) -> Self {
            Ways {
                mans,
                layout,
                leads: HashMap::new(),
                asks: HashMap::new(),
                inherited: HashMap::new(),
            }
        }

        /// Where `path` leads from the folder of manifest `from`. `None`: out
        /// of the repository, and so out of the workspace.
        fn follow(
            &self,
            from: usize,
            path: &'t str,
            work: &mut Work,
        ) -> Result<Option<Way<'t>>, UsedUp> {
            let base = self.mans[from].dir;
            work.spend(1 + (base.len() + path.len()) / 16)?;
            let dir = join_rel(base, path);
            Ok(dir.map(|dir| match self.layout.by_dir.get(dir.as_str()) {
                Some(&i) => Way::To(i),
                None => Way::Gone(from, path),
            }))
        }

        /// The same for a path that the workspace `root` states.
        fn follow_inherited(
            &mut self,
            root: usize,
            path: &'t str,
            work: &mut Work,
        ) -> Result<Option<Way<'t>>, UsedUp> {
            work.spend(1)?;
            if let Some(known) = self.inherited.get(&(root, Place(path))) {
                return Ok(*known);
            }
            let way = self.follow(root, path, work)?;
            self.inherited.insert((root, Place(path)), way);
            Ok(way)
        }

        fn leads(
            &mut self,
            i: usize,
            cut: &HashSet<String>,
            work: &mut Work,
        ) -> Result<Rc<Leads<'t>>, UsedUp> {
            if let Some(known) = self.leads.get(&i) {
                return Ok(known.clone());
            }
            let man = &self.mans[i];
            let mut leads = Leads {
                in_full: !cut.contains(&man.file.path) && has_only_tables(man.table),
                ways: Vec::new(),
                inherited: Vec::new(),
            };
            let (mut ways, mut names) = (HashSet::new(), HashSet::new());
            for (_, deps) in dep_tables(man.table) {
                for e in deps.entries() {
                    let Some(spec) = spec_of(&e.value) else {
                        continue;
                    };
                    if spec.workspace {
                        if names.insert(e.key.as_str()) {
                            leads.inherited.push(&e.key);
                        }
                    } else if let Some(path) = spec.path {
                        let way = self.follow(i, path, work)?;
                        leads.ways.extend(way.filter(|w| ways.insert(*w)));
                    }
                }
            }
            let leads = Rc::new(leads);
            self.leads.insert(i, leads.clone());
            Ok(leads)
        }
    }

    /// See [`members`]; `None` for [`Members::Unknown`].
    fn find_members(
        ways: &mut Ways<'_, '_>,
        covered: &[usize],
        cut: &HashSet<String>,
        work: &mut Work,
    ) -> Result<Option<HashSet<usize>>, UsedUp> {
        let (mans, layout) = (ways.mans, ways.layout);
        let covered_set: HashSet<usize> = covered.iter().copied().collect();
        let Some(root) = covered.first().and_then(|&i| mans[i].root) else {
            // Packages without a workspace.
            return Ok(Some(covered_set));
        };
        let (base, Some(ws), Some(set)) =
            (mans[root].dir, mans[root].workspace, &layout.sets[root])
        else {
            return Ok(None);
        };
        let below = layout.folders.below(layout.folder_of[root]);
        // One that is read, but in another workspace or in none.
        let is_elsewhere = |i: usize| !covered_set.contains(&i) && mans[i].module.is_some();
        // Cargo follows a package below the root also if it finds another
        // workspace for that package itself. It refuses a second root.
        let is_through =
            |i: usize| below.contains(&layout.folder_of[i]) && mans[i].workspace.is_none();

        let mut globs: Vec<String> = Vec::new();
        let mut next = vec![root];
        match ws.get("members") {
            None => {}
            Some(Value::Array(all)) => {
                for m in all {
                    let Value::Str(m) = m else {
                        return Ok(None);
                    };
                    work.spend(1 + (base.len() + m.len()) / 16)?;
                    // `.*` is also the folder itself and the one above it.
                    let dots = |p: &str| p.starts_with('.') && p.contains(['*', '?']);
                    if m.contains('[') || m.split('/').any(dots) {
                        return Ok(None);
                    } else if m.contains(['*', '?']) {
                        let Some(glob) = join_rel("", m) else {
                            return Ok(None);
                        };
                        globs.push(glob);
                        continue;
                    }
                    let Some(dir) = join_rel(base, m) else {
                        return Ok(None);
                    };
                    let is_there = |i: &usize| covered_set.contains(i) || is_elsewhere(*i);
                    let man = |dir: &str| layout.by_dir.get(dir).copied().filter(is_there);
                    match man(&dir) {
                        Some(i) if covered_set.contains(&i) || is_through(i) => next.push(i),
                        Some(_) => {}
                        // A manifest is no folder, and Cargo skips it.
                        None if basename(&dir) == "Cargo.toml" && man(dirname(&dir)).is_some() => {}
                        None => return Ok(None),
                    }
                }
            }
            Some(_) => return Ok(None),
        }
        if globs.len() > MAX_MEMBER_GLOBS || globs.iter().any(|g| g.len() > MAX_MEMBER_GLOB) {
            return Err(UsedUp);
        }
        if !globs.is_empty() {
            let globs: Vec<Glob<'_>> = globs.iter().map(|g| Glob::new(g)).collect();
            let mut named = |folder: usize| {
                let rel = globs::parts(from_folder(base, layout.folders.path(folder)));
                for g in &globs {
                    if g.names(&rel, work)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            for &i in covered {
                let folder = layout.folder_of[i];
                if below.contains(&folder) && named(folder)? {
                    next.push(i);
                }
            }
            // A manifest that is there and could not be read.
            let from = layout.unread.partition_point(|at| *at < below.start);
            for &at in layout.unread[from..]
                .iter()
                .take_while(|at| **at < below.end)
            {
                if !set.excludes(at) && named(at)? {
                    return Ok(None);
                }
            }
        }

        let inherited = ws.table("dependencies");
        let mut found = HashSet::new();
        while let Some(i) = next.pop() {
            work.spend(1)?;
            // One that names this workspace itself can still be left out. The
            // root is a member then too, but what it asks for is not one.
            let excluded = set.excludes(layout.folder_of[i]);
            if (excluded && i != root) || !found.insert(i) || excluded {
                continue;
            }
            let leads = ways.leads(i, cut, work)?;
            if !leads.in_full {
                return Ok(None);
            }
            let mut to = leads.ways.clone();
            for name in &leads.inherited {
                work.spend(1)?;
                let spec = inherited.and_then(|w| w.get(name)).and_then(spec_of);
                if let Some(path) = spec.and_then(|s| s.path) {
                    to.extend(ways.follow_inherited(root, path, work)?);
                }
            }
            for way in to {
                work.spend(1)?;
                match way {
                    Way::To(j) if covered_set.contains(&j) => next.push(j),
                    Way::To(j) if is_elsewhere(j) => next.extend(is_through(j).then_some(j)),
                    Way::To(j) => {
                        let folder = layout.folder_of[j];
                        if below.contains(&folder) && !set.excludes(folder) {
                            return Ok(None);
                        }
                    }
                    Way::Gone(from, path) => {
                        let from = mans[from].dir;
                        work.spend((from.len() + path.len()) / 16)?;
                        let dir = join_rel(from, path);
                        let dir = dir.as_deref().filter(|dir| is_in(base, dir));
                        if dir.is_some_and(|dir| !set.excludes_path(from_folder(base, dir))) {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        Ok(Some(found))
    }

    /// Whether whatever should hold dependencies is a table. Nothing else
    /// says so: the readers above take anything else for "none".
    fn has_only_tables(manifest: &Table) -> bool {
        let sections_are = |t: &Table| {
            [
                "dependencies",
                "dev-dependencies",
                "dev_dependencies",
                "build-dependencies",
                "build_dependencies",
            ]
            .iter()
            .all(|k| t.get(k).is_none() || t.table(k).is_some())
        };
        sections_are(manifest)
            && match manifest.get("target") {
                None => true,
                Some(Value::Table(targets)) => targets
                    .entries()
                    .iter()
                    .all(|e| matches!(&e.value, Value::Table(t) if sections_are(t))),
                Some(_) => false,
            }
    }

    /// Whether the fields that [`spec_of`] reads are what Cargo takes there
    /// (it ignores one that is not), and all that say where a crate is.
    fn has_known_types(v: &Value) -> bool {
        let Value::Table(t) = v else {
            return true;
        };
        [
            "version",
            "path",
            "git",
            "branch",
            "tag",
            "rev",
            "package",
            "registry",
            "registry-index",
        ]
        .iter()
        .all(|k| matches!(t.get(k), None | Some(Value::Str(_))))
            && ["workspace", "optional", "default-features", "default_features"]
                .iter()
                .all(|k| matches!(t.get(k), None | Some(Value::Bool(_))))
            && matches!(t.get("features"), None | Some(Value::Array(_)))
            // The start of `path`, and it stands in Cargo's configuration.
            && t.get("base").is_none()
    }

    fn scope_of(kind: Kind, optional: bool) -> Scope {
        match kind {
            Kind::Normal if optional => Scope::Optional,
            Kind::Normal => Scope::Compile,
            Kind::Dev => Scope::Dev,
            Kind::Build => Scope::Build,
        }
    }

    /// `git+<url>?branch=x#rev`, the same shape Cargo.lock uses for `source`.
    fn git_spec(url: &str, s: &Spec<'_>) -> String {
        let mut out = format!("git+{url}");
        if let Some(b) = s.branch {
            out.push_str(&format!("?branch={b}"));
        } else if let Some(t) = s.tag {
            out.push_str(&format!("?tag={t}"));
        }
        if let Some(r) = s.rev {
            out.push_str(&format!("#{r}"));
        }
        out
    }

    /// Most lock entries considered for one `name [version]` lookup.
    const MAX_LOCK_CANDIDATES: usize = 64;

    #[derive(Debug)]
    struct LockPkg<'t> {
        name: &'t str,
        version: Option<&'t str>,
        source: Option<&'t str>,
        deps: Vec<&'t str>,
        line: u32,
    }

    /// Locked rows for the direct dependencies of every package the lockfile
    /// covers: the workspace rooted at its directory, or the lone package
    /// there.
    fn lockfile(
        cx: &mut Cx<'_>,
        mans: &[Man<'_>],
        covered: &[usize],
        declared: &HashMap<(ModuleIdx, String), Scope>,
        f: &SourceFile,
        t: &Table,
    ) {
        let pkgs: Vec<LockPkg<'_>> = t
            .array("package")
            .unwrap_or_default()
            .iter()
            .filter_map(|v| match v {
                Value::Table(p) => Some(LockPkg {
                    name: p.str("name")?,
                    version: p.str("version"),
                    source: p.str("source"),
                    deps: p
                        .array("dependencies")
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|d| match d {
                            Value::Str(s) => Some(s.as_str()),
                            _ => None,
                        })
                        .collect(),
                    // The `name = "..."` line, not the `[[package]]` header.
                    line: p.entry("name").map_or(p.line, |e| e.line),
                }),
                _ => None,
            })
            .collect();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_name_ver: HashMap<(String, &str), Vec<usize>> = HashMap::new();
        for (i, p) in pkgs.iter().enumerate() {
            let k = crate::model::normalize_name(Ecosystem::Cargo, p.name);
            if let Some(v) = p.version {
                by_name_ver.entry((k.clone(), v)).or_default().push(i);
            }
            by_name.entry(k).or_default().push(i);
        }
        // Candidate entries for `name [version]`; at most MAX_LOCK_CANDIDATES
        // so a hostile lockfile cannot make matching quadratic.
        let lookup = |key: &str, ver: Option<&str>| -> Vec<&LockPkg<'_>> {
            let list = match ver {
                Some(v) => by_name_ver.get(&(key.to_string(), v)),
                None => by_name.get(key),
            };
            list.map(|v| {
                v.iter()
                    .take(MAX_LOCK_CANDIDATES + 1)
                    .map(|&j| &pkgs[j])
                    .collect()
            })
            .unwrap_or_default()
        };
        let covered: Vec<usize> = covered
            .iter()
            .copied()
            .filter(|&i| mans[i].package.is_some() && mans[i].module.is_some())
            .collect();
        if covered.is_empty() {
            cx.diag(
                f,
                None,
                Severity::Info,
                DiagCode::ParseError,
                crate::model::unclaimed_lock::CARGO,
            );
            return;
        }
        // Path packages of the snapshot by crate name, for internal links.
        let local: HashMap<String, ModuleIdx> = covered
            .iter()
            .filter_map(|&i| {
                Some((
                    crate::model::normalize_name(Ecosystem::Cargo, mans[i].name?),
                    mans[i].module?,
                ))
            })
            .collect();

        for &i in &covered {
            let (Some(name), Some(midx)) = (mans[i].name, mans[i].module) else {
                continue;
            };
            let version = package_version(mans, i);
            let key = crate::model::normalize_name(Ecosystem::Cargo, name);
            let me = lookup(&key, version)
                .into_iter()
                .find(|p| p.source.is_none())
                .or_else(|| lookup(&key, None).into_iter().find(|p| p.source.is_none()));
            let Some(me) = me else {
                if !cx.counted_diag(
                    f,
                    None,
                    DiagCode::ParseError,
                    format!("no lock entry for workspace package {name} (stale lockfile?)"),
                ) {
                    return;
                }
                continue;
            };
            for dep in &me.deps {
                let mut it = dep.split_whitespace();
                let Some(dname) = it.next() else { continue };
                let dver = it.next();
                let dkey = crate::model::normalize_name(Ecosystem::Cargo, dname);
                let all = lookup(&dkey, dver);
                // `name ver (source)`: the source is only written when
                // name and version alone are ambiguous, so a bare entry
                // that still matches several means the source-less one.
                let dsrc = dep
                    .split_once('(')
                    .and_then(|(_, r)| r.rsplit_once(')'))
                    .map(|(s, _)| s);
                let mut matching: Vec<&LockPkg<'_>> = all
                    .into_iter()
                    .filter(|p| dsrc.is_none() || p.source == dsrc)
                    .collect();
                if matching.len() > 1
                    && dsrc.is_none()
                    && matching.iter().any(|p| p.source.is_none())
                {
                    matching.retain(|p| p.source.is_none());
                }
                let [target_pkg] = matching.as_slice() else {
                    let n = if matching.len() > MAX_LOCK_CANDIDATES {
                        format!("more than {MAX_LOCK_CANDIDATES}")
                    } else {
                        matching.len().to_string()
                    };
                    if !cx.counted_diag(
                        f,
                        Some(me.line),
                        DiagCode::ParseError,
                        format!("{name}: lock dependency {dep:?} matches {n} entries"),
                    ) {
                        return;
                    }
                    continue;
                };
                let target = match target_pkg.source {
                    None => local.get(&dkey).map_or(Resolution::Pending, |&m| {
                        Resolution::InternalResolved { module: m }
                    }),
                    Some(_) => Resolution::Pending,
                };
                let scope = declared
                    .get(&(midx, dkey.clone()))
                    .copied()
                    .unwrap_or(Scope::Compile);
                cx.add_dependency(Dependency {
                    use_unknown: false,
                    published: None,
                    module: midx,
                    coordinate: Coordinate::new(Ecosystem::Cargo, target_pkg.name),
                    raw_name: target_pkg.name.to_string(),
                    constraint: None,
                    locked_version: target_pkg.version.map(str::to_string),
                    scope,
                    source: DepSource::Locked,
                    target,
                    provenance: f.at(Some(target_pkg.line)),
                });
                if cx.is_capped(&f.path) {
                    return;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// A bounded TOML reader
// ---------------------------------------------------------------------------

/// A small TOML reader covering what Cargo manifests and lockfiles use:
/// comments, bare/quoted/dotted keys, `[table]` and `[[array]]` headers,
/// basic and literal strings (single and multi-line), arrays, inline tables
/// and opaque scalars (numbers, dates). Every key and table records its
/// 1-based line. Nesting deeper than the cap is an error, never a stack
/// overflow.
// TODO(depgraph): swap for the `toml` crate once that coordinated workspace
// dependency lands; keep the per-key line numbers.
pub mod toml {
    use std::collections::HashMap;
    /// A value.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        /// A string.
        Str(String),
        /// A boolean.
        Bool(bool),
        /// A number or date, verbatim.
        Scalar(String),
        /// An array.
        Array(Vec<Value>),
        /// A table (header, inline or implicit).
        Table(Table),
    }

    /// A table, in declaration order, with a key index so lookups and
    /// inserts stay O(1) on hostile, very wide tables.
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct Table {
        /// 1-based line where the table starts.
        pub line: u32,
        entries: Vec<Entry>,
        index: HashMap<String, usize>,
    }

    /// One key.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Entry {
        /// The key (unquoted).
        pub key: String,
        /// 1-based line of the key.
        pub line: u32,
        /// The value.
        pub value: Value,
    }

    impl Table {
        fn new(line: u32) -> Self {
            Table {
                line,
                ..Table::default()
            }
        }
        /// Its keys, in declaration order.
        pub fn entries(&self) -> &[Entry] {
            &self.entries
        }
        /// The entry for `key`.
        pub fn entry(&self, key: &str) -> Option<&Entry> {
            self.entries.get(*self.index.get(key)?)
        }
        /// The value for `key`.
        pub fn get(&self, key: &str) -> Option<&Value> {
            self.entry(key).map(|e| &e.value)
        }
        /// `key` as a table.
        pub fn table(&self, key: &str) -> Option<&Table> {
            match self.get(key)? {
                Value::Table(t) => Some(t),
                _ => None,
            }
        }
        /// `key` as a string.
        pub fn str(&self, key: &str) -> Option<&str> {
            match self.get(key)? {
                Value::Str(s) => Some(s),
                _ => None,
            }
        }
        /// `key` as a boolean.
        pub fn bool(&self, key: &str) -> Option<bool> {
            match self.get(key)? {
                Value::Bool(b) => Some(*b),
                _ => None,
            }
        }
        /// `key` as an array.
        pub fn array(&self, key: &str) -> Option<&[Value]> {
            match self.get(key)? {
                Value::Array(a) => Some(a),
                _ => None,
            }
        }

        fn push(&mut self, key: &str, line: u32, value: Value) -> usize {
            let i = self.entries.len();
            self.index.insert(key.to_string(), i);
            self.entries.push(Entry {
                key: key.to_string(),
                line,
                value,
            });
            i
        }

        /// The sub-table `key`, created if absent. For an array of tables it
        /// is the last element (`[[a]]` then `[a.b]`).
        fn child_mut(&mut self, key: &str, line: u32) -> Result<&mut Table, String> {
            #[cfg(test)]
            LOOKED_UP.with(|n| n.set(n.get() + key.len()));
            let i = match self.index.get(key) {
                Some(&i) => i,
                None => self.push(key, line, Value::Table(Table::new(line))),
            };
            match self.entries.get_mut(i).map(|e| &mut e.value) {
                Some(Value::Table(t)) => Ok(t),
                Some(Value::Array(a)) => match a.last_mut() {
                    Some(Value::Table(t)) => Ok(t),
                    _ => Err(format!("key {key:?} is not a table")),
                },
                _ => Err(format!("key {key:?} is not a table")),
            }
        }

        fn push_array_table(&mut self, key: &str, line: u32) -> Result<(), String> {
            let fresh = Value::Table(Table::new(line));
            match self.index.get(key).copied() {
                None => {
                    self.push(key, line, Value::Array(vec![fresh]));
                    Ok(())
                }
                Some(i) => match self.entries.get_mut(i).map(|e| &mut e.value) {
                    Some(Value::Array(a)) => {
                        a.push(fresh);
                        Ok(())
                    }
                    _ => Err(format!("key {key:?} is not an array of tables")),
                },
            }
        }

        fn insert(&mut self, key: &str, line: u32, value: Value) {
            // Duplicate keys are invalid TOML; keep the last one, like a
            // lenient reader, rather than failing the whole file.
            match self.index.get(key).and_then(|&i| self.entries.get_mut(i)) {
                Some(e) => {
                    e.line = line;
                    e.value = value;
                }
                None => {
                    self.push(key, line, value);
                }
            }
        }
    }

    #[cfg(test)]
    thread_local! {
        /// The bytes of the names of tables that were looked up.
        pub(crate) static LOOKED_UP: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn table_at<'t>(
        mut t: &'t mut Table,
        path: &[String],
        line: u32,
    ) -> Result<&'t mut Table, String> {
        for k in path {
            t = t.child_mut(k, line)?;
        }
        Ok(t)
    }

    /// Why a document was rejected.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Error {
        /// 1-based line.
        pub line: u32,
        /// What went wrong.
        pub msg: String,
        /// The nesting cap was hit.
        pub depth: bool,
    }

    /// Parse a document.
    pub fn parse(src: &str, max_depth: usize) -> Result<Table, Error> {
        Parser {
            s: src,
            b: src.as_bytes(),
            i: 0,
            line: 1,
            max_depth,
        }
        .document()
    }

    #[derive(Debug)]
    struct Parser<'a> {
        s: &'a str,
        b: &'a [u8],
        i: usize,
        line: u32,
        max_depth: usize,
    }

    type R<T> = Result<T, Error>;

    impl Parser<'_> {
        fn peek(&self) -> Option<u8> {
            self.b.get(self.i).copied()
        }
        fn peek_at(&self, o: usize) -> Option<u8> {
            self.b.get(self.i + o).copied()
        }
        fn starts(&self, pat: &[u8]) -> bool {
            self.b.get(self.i..).is_some_and(|r| r.starts_with(pat))
        }
        fn newline(&mut self) {
            self.i += 1;
            self.line = self.line.saturating_add(1);
        }
        fn err(&self, msg: impl Into<String>) -> Error {
            Error {
                line: self.line,
                msg: msg.into(),
                depth: false,
            }
        }
        fn at(&self, msg: String) -> Error {
            self.err(msg)
        }
        fn depth_err(&self) -> Error {
            Error {
                line: self.line,
                msg: format!("nesting deeper than {}", self.max_depth),
                depth: true,
            }
        }
        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t')) {
                self.i += 1;
            }
        }
        fn skip_comment(&mut self) {
            if self.peek() == Some(b'#') {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.i += 1;
                }
            }
        }
        fn skip_blank(&mut self) {
            loop {
                self.skip_ws();
                self.skip_comment();
                match self.peek() {
                    Some(b'\n') => self.newline(),
                    Some(b'\r') if self.peek_at(1) == Some(b'\n') => self.i += 1,
                    _ => break,
                }
            }
        }
        fn end_of_line(&mut self) -> R<()> {
            self.skip_ws();
            self.skip_comment();
            match self.peek() {
                None => Ok(()),
                Some(b'\n') => {
                    self.newline();
                    Ok(())
                }
                Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                    self.i += 1;
                    self.newline();
                    Ok(())
                }
                _ => Err(self.err("expected the end of the line")),
            }
        }

        fn document(mut self) -> R<Table> {
            let mut root = Table::new(1);
            let mut current: Vec<String> = Vec::new();
            loop {
                // The name of a table can be long and many keys can stand below
                // it, so it is looked up once for all of them.
                let at = self.line;
                let table = table_at(&mut root, &current, at).map_err(|m| self.at(m))?;
                self.keys_of(table)?;
                if self.peek().is_none() {
                    break;
                }
                let line = self.line;
                let array = self.peek_at(1) == Some(b'[');
                self.i += if array { 2 } else { 1 };
                let path = self.key_path()?;
                self.skip_ws();
                let close: &[u8] = if array { b"]]" } else { b"]" };
                if !self.starts(close) {
                    return Err(self.err("unterminated table header"));
                }
                self.i += close.len();
                self.end_of_line()?;
                let Some((last, parents)) = path.split_last() else {
                    return Err(self.err("empty table header"));
                };
                let parent = table_at(&mut root, parents, line).map_err(|m| self.at(m))?;
                if array {
                    parent
                        .push_array_table(last, line)
                        .map_err(|m| self.at(m))?;
                } else {
                    parent.child_mut(last, line).map_err(|m| self.at(m))?;
                }
                current = path;
            }
            Ok(root)
        }

        /// The keys up to the next header or the end.
        fn keys_of(&mut self, table: &mut Table) -> R<()> {
            loop {
                self.skip_blank();
                if matches!(self.peek(), None | Some(b'[')) {
                    return Ok(());
                }
                let line = self.line;
                let path = self.key_path()?;
                self.skip_ws();
                if self.peek() != Some(b'=') {
                    return Err(self.err("expected `=` after a key"));
                }
                self.i += 1;
                self.skip_ws();
                let value = self.value(1)?;
                self.end_of_line()?;
                let Some((last, parents)) = path.split_last() else {
                    return Err(self.err("empty key"));
                };
                let t = table_at(table, parents, line).map_err(|m| self.at(m))?;
                t.insert(last, line, value);
            }
        }

        fn key_path(&mut self) -> R<Vec<String>> {
            let mut path = Vec::new();
            loop {
                self.skip_ws();
                path.push(self.key()?);
                if path.len() > self.max_depth {
                    return Err(self.depth_err());
                }
                self.skip_ws();
                if self.peek() == Some(b'.') {
                    self.i += 1;
                } else {
                    return Ok(path);
                }
            }
        }

        fn key(&mut self) -> R<String> {
            match self.peek() {
                Some(b'"') => self.basic_string(),
                Some(b'\'') => self.literal_string(),
                _ => {
                    let start = self.i;
                    while self
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    {
                        self.i += 1;
                    }
                    if self.i == start {
                        return Err(self.err("expected a key"));
                    }
                    Ok(self.s[start..self.i].to_string())
                }
            }
        }

        fn value(&mut self, depth: usize) -> R<Value> {
            if depth > self.max_depth {
                return Err(self.depth_err());
            }
            match self.peek() {
                Some(b'"') if self.starts(b"\"\"\"") => self.ml_basic().map(Value::Str),
                Some(b'"') => self.basic_string().map(Value::Str),
                Some(b'\'') if self.starts(b"'''") => self.ml_literal().map(Value::Str),
                Some(b'\'') => self.literal_string().map(Value::Str),
                Some(b'[') => self.array(depth),
                Some(b'{') => self.inline_table(depth),
                _ => {
                    let start = self.i;
                    self.scalar_run();
                    // `1979-05-27 07:32:00`: a date and a time may be
                    // separated by one space.
                    let date = &self.b[start..self.i];
                    if date.len() == 10
                        && date[4] == b'-'
                        && date[7] == b'-'
                        && self.peek() == Some(b' ')
                        && self.peek_at(1).is_some_and(|c| c.is_ascii_digit())
                    {
                        self.i += 1;
                        self.scalar_run();
                    }
                    let raw = &self.s[start..self.i];
                    match raw {
                        "" => Err(self.err("expected a value")),
                        "true" => Ok(Value::Bool(true)),
                        "false" => Ok(Value::Bool(false)),
                        _ if raw.bytes().all(|c| {
                            c.is_ascii_alphanumeric()
                                || matches!(c, b'+' | b'-' | b'_' | b'.' | b':' | b' ')
                        }) =>
                        {
                            Ok(Value::Scalar(raw.to_string()))
                        }
                        _ => Err(self.err(format!("invalid value {raw:?}"))),
                    }
                }
            }
        }

        /// Advance over a bare scalar token.
        fn scalar_run(&mut self) {
            while !matches!(
                self.peek(),
                None | Some(b',' | b']' | b'}' | b'#' | b'\n' | b'\r' | b' ' | b'\t')
            ) {
                self.i += 1;
            }
        }

        fn array(&mut self, depth: usize) -> R<Value> {
            self.i += 1;
            let mut items = Vec::new();
            loop {
                self.skip_blank();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(Value::Array(items));
                }
                items.push(self.value(depth + 1)?);
                self.skip_blank();
                match self.peek() {
                    Some(b',') => self.i += 1,
                    Some(b']') => {
                        self.i += 1;
                        return Ok(Value::Array(items));
                    }
                    _ => return Err(self.err("expected `,` or `]` in an array")),
                }
            }
        }

        fn inline_table(&mut self, depth: usize) -> R<Value> {
            let mut t = Table::new(self.line);
            self.i += 1;
            loop {
                self.skip_blank();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(Value::Table(t));
                }
                let line = self.line;
                let path = self.key_path()?;
                self.skip_ws();
                if self.peek() != Some(b'=') {
                    return Err(self.err("expected `=` in an inline table"));
                }
                self.i += 1;
                self.skip_ws();
                let v = self.value(depth + 1)?;
                let Some((last, parents)) = path.split_last() else {
                    return Err(self.err("empty key"));
                };
                table_at(&mut t, parents, line)
                    .map_err(|m| self.at(m))?
                    .insert(last, line, v);
                self.skip_blank();
                match self.peek() {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        return Ok(Value::Table(t));
                    }
                    _ => return Err(self.err("expected `,` or `}` in an inline table")),
                }
            }
        }

        fn basic_string(&mut self) -> R<String> {
            self.i += 1;
            let mut out = String::new();
            let mut run = self.i;
            loop {
                match self.peek() {
                    None | Some(b'\n') => return Err(self.err("unterminated string")),
                    Some(b'"') => {
                        out.push_str(&self.s[run..self.i]);
                        self.i += 1;
                        return Ok(out);
                    }
                    Some(b'\\') => {
                        out.push_str(&self.s[run..self.i]);
                        self.escape(&mut out, false)?;
                        run = self.i;
                    }
                    Some(_) => self.i += 1,
                }
            }
        }

        fn ml_basic(&mut self) -> R<String> {
            self.i += 3;
            self.trim_first_newline();
            let mut out = String::new();
            let mut run = self.i;
            loop {
                match self.peek() {
                    None => return Err(self.err("unterminated multi-line string")),
                    Some(b'"') if self.starts(b"\"\"\"") => {
                        out.push_str(&self.s[run..self.i]);
                        let mut q = 3;
                        while q < 5 && self.peek_at(q) == Some(b'"') {
                            q += 1;
                        }
                        out.push_str(&"\"".repeat(q - 3));
                        self.i += q;
                        return Ok(out);
                    }
                    Some(b'\\') => {
                        out.push_str(&self.s[run..self.i]);
                        self.escape(&mut out, true)?;
                        run = self.i;
                    }
                    Some(b'\n') => self.newline(),
                    Some(_) => self.i += 1,
                }
            }
        }

        fn literal_string(&mut self) -> R<String> {
            self.i += 1;
            let start = self.i;
            loop {
                match self.peek() {
                    None | Some(b'\n') => return Err(self.err("unterminated literal string")),
                    Some(b'\'') => {
                        let s = self.s[start..self.i].to_string();
                        self.i += 1;
                        return Ok(s);
                    }
                    Some(_) => self.i += 1,
                }
            }
        }

        fn ml_literal(&mut self) -> R<String> {
            self.i += 3;
            self.trim_first_newline();
            let start = self.i;
            loop {
                match self.peek() {
                    None => return Err(self.err("unterminated multi-line literal string")),
                    Some(b'\'') if self.starts(b"'''") => {
                        let mut q = 3;
                        while q < 5 && self.peek_at(q) == Some(b'\'') {
                            q += 1;
                        }
                        let end = self.i + q - 3;
                        let s = self.s[start..end].to_string();
                        self.i += q;
                        return Ok(s);
                    }
                    Some(b'\n') => self.newline(),
                    Some(_) => self.i += 1,
                }
            }
        }

        fn trim_first_newline(&mut self) {
            if self.starts(b"\r\n") {
                self.i += 1;
            }
            if self.peek() == Some(b'\n') {
                self.newline();
            }
        }

        fn escape(&mut self, out: &mut String, multiline: bool) -> R<()> {
            self.i += 1; // the backslash
            let Some(c) = self.peek() else {
                return Err(self.err("unterminated escape"));
            };
            let simple = match c {
                b'b' => Some('\u{8}'),
                b't' => Some('\t'),
                b'n' => Some('\n'),
                b'f' => Some('\u{c}'),
                b'r' => Some('\r'),
                b'e' => Some('\u{1b}'),
                b'"' => Some('"'),
                b'\\' => Some('\\'),
                _ => None,
            };
            if let Some(ch) = simple {
                out.push(ch);
                self.i += 1;
                return Ok(());
            }
            match c {
                b'u' | b'U' => {
                    let n = if c == b'u' { 4 } else { 8 };
                    let hex = self
                        .b
                        .get(self.i + 1..self.i + 1 + n)
                        .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                        .ok_or_else(|| self.err("bad unicode escape"))?;
                    let code = hex.iter().fold(0u32, |acc, &h| {
                        acc * 16 + char::from(h).to_digit(16).unwrap_or(0)
                    });
                    let ch = char::from_u32(code).ok_or_else(|| self.err("bad unicode scalar"))?;
                    out.push(ch);
                    self.i += 1 + n;
                    Ok(())
                }
                b' ' | b'\t' | b'\r' | b'\n' if multiline => {
                    // Line-ending backslash: drop whitespace through the
                    // next non-blank character.
                    self.skip_ws();
                    match self.peek() {
                        Some(b'\n') => {}
                        Some(b'\r') if self.peek_at(1) == Some(b'\n') => {}
                        _ => return Err(self.err("`\\` followed by text on the same line")),
                    }
                    loop {
                        match self.peek() {
                            Some(b' ' | b'\t' | b'\r') => self.i += 1,
                            Some(b'\n') => self.newline(),
                            _ => return Ok(()),
                        }
                    }
                }
                _ => Err(self.err("invalid escape")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModuleRole, SnapshotId};
    use crate::parser::Limits;

    thread_local! {
        /// How many declarations were gone through for their scopes.
        pub(super) static DECLARATIONS_READ: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    /// The declarations of a snapshot are gone through once, however many
    /// lockfiles it has.
    #[test]
    fn declarations_are_not_read_again_for_each_lockfile() {
        let read = |lockfiles: usize| {
            let mut files = Vec::new();
            for i in 0..20 {
                let text = "[package]\nname = \"x\"\nversion = \"0.1.0\"\n\
                            [dependencies]\na = \"1\"\nb = \"1\"\n";
                files.push(file(&format!("d{i}/Cargo.toml"), text));
                if i < lockfiles {
                    let text = "[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n";
                    files.push(file(&format!("d{i}/Cargo.lock"), text));
                }
            }
            DECLARATIONS_READ.set(0);
            assert_eq!(run(&files).locks.len(), lockfiles);
            DECLARATIONS_READ.get()
        };
        assert_eq!(read(1), 40);
        assert_eq!(read(20), 40);
    }

    fn file(path: &str, text: &str) -> SourceFile {
        let kind = if path.ends_with(".lock") {
            FileKind::Lockfile
        } else {
            FileKind::Manifest
        };
        SourceFile {
            path: path.into(),
            blob_oid: format!("oid:{path}"),
            kind,
            bytes: text.as_bytes().to_vec(),
        }
    }

    fn run_with(files: &[SourceFile], limits: &Limits) -> ParseOutput {
        let snap = SnapshotId {
            repo_id: "example.com/r".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".into(),
        };
        GoCargoParser.parse(&ParseInput {
            snapshot: &snap,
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

    fn module_by_manifest(out: &ParseOutput, manifest: &str) -> ModuleIdx {
        let i = out
            .modules
            .iter()
            .position(|m| m.manifest_path == manifest)
            .unwrap_or_else(|| panic!("no module for {manifest}"));
        ModuleIdx(i as u32)
    }

    fn deps_of(out: &ParseOutput, m: ModuleIdx) -> Vec<&Dependency> {
        out.dependencies.iter().filter(|d| d.module == m).collect()
    }

    fn dep<'o>(out: &'o ParseOutput, m: ModuleIdx, name: &str, src: DepSource) -> &'o Dependency {
        out.dependencies
            .iter()
            .find(|d| d.module == m && d.coordinate.name == name && d.source == src)
            .unwrap_or_else(|| panic!("no {src:?} dep {name} on module {m:?}"))
    }

    #[test]
    fn detects_go_and_cargo_but_not_go_sum_or_vendored_go() {
        let paths = [
            "go.mod",
            "go.sum",
            "api/go.mod",
            "go.work",
            "vendor/github.com/x/y/go.work",
            "vendor/github.com/x/y/go.mod",
            "Cargo.toml",
            "Cargo.lock",
            "main.go",
        ];
        let got: Vec<_> = GoCargoParser
            .detect(&paths)
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            got,
            [
                "go.mod",
                "api/go.mod",
                "go.work",
                "Cargo.toml",
                "Cargo.lock"
            ]
        );
    }

    // ---------------------------------------------------------------- Go

    const GO_MOD: &str = r#"// leading comment
module github.com/acme/widget/v2

go 1.22
toolchain go1.22.3

require github.com/spf13/cobra v1.8.0

require (
	golang.org/x/sync v0.7.0
	"golang.org/x/text" v0.14.0 // indirect
	gopkg.in/yaml.v3 v3.0.1
	github.com/old/thing v1.2.0
	github.com/pinned/only v1.0.0
	github.com/pinned/other v1.1.0
	github.com/bad/v3 v2.0.0
	github.com/acme/widget/internal/tools v0.0.0-20240101000000-abcdefabcdef
)

replace github.com/old/thing => github.com/fork/thing v1.2.1
replace github.com/pinned/only v1.0.0 => ./third/only
replace github.com/pinned/other v9.9.9 => ./never
replace github.com/acme/widget/internal/tools => ./internal/tools
replace example.com/sibling => ../sibling

exclude golang.org/x/sync v0.6.0
retract v2.0.1
"#;

    #[test]
    fn go_mod_reader_handles_all_directives() {
        let g = gomod::parse(GO_MOD);
        assert_eq!(g.module, Some(("github.com/acme/widget/v2".into(), 2)));
        assert_eq!(g.requires.len(), 9);
        let text = &g.requires[2];
        assert_eq!(text.path, "golang.org/x/text");
        assert!(text.indirect);
        assert_eq!(text.line, 11);
        assert!(!g.requires[0].indirect);
        assert_eq!(g.replaces.len(), 5);
        assert_eq!(g.replaces[1].old_version.as_deref(), Some("v1.0.0"));
        assert!(g.replaces[1].is_local());
        assert!(!g.replaces[0].is_local());
        assert_eq!(g.replaces[0].new_version.as_deref(), Some("v1.2.1"));
        assert_eq!(
            g.excludes,
            [("golang.org/x/sync".into(), "v0.6.0".into(), 26)]
        );
        assert!(g.errors.is_empty(), "{:?}", g.errors);
    }

    #[test]
    fn go_mod_reader_reports_malformed_lines() {
        let g = gomod::parse(
            "module\nrequire a\nreplace a b\nrequire \"unterminated v1\nrequire (\n x v1.0.0\n",
        );
        assert_eq!(g.module, None);
        assert_eq!(g.requires.len(), 1);
        let lines: Vec<u32> = g.errors.iter().map(|e| e.0).collect();
        assert_eq!(lines, [1, 2, 3, 4, 7]);
    }

    #[test]
    fn go_major_version_suffix_rules() {
        use gomod::{path_major, version_ok};
        assert_eq!(path_major("github.com/x/y/v2"), Some(2));
        assert_eq!(path_major("github.com/x/y"), None);
        assert_eq!(path_major("github.com/x/y/v1"), None);
        assert_eq!(path_major("gopkg.in/yaml.v3"), Some(3));
        assert!(version_ok("github.com/x/y/v2", "v2.1.0"));
        assert!(!version_ok("github.com/x/y/v2", "v1.0.0"));
        assert!(version_ok("github.com/x/y", "v1.0.0-rc.1+meta"));
        assert!(version_ok("github.com/x/y", "v3.0.0+incompatible"));
        assert!(!version_ok("github.com/x/y", "v3.0.0"));
        assert!(version_ok("gopkg.in/yaml.v3", "v3.0.1"));
        assert!(version_ok(
            "golang.org/x/net",
            "v0.0.0-20240101000000-abcdefabcdef"
        ));
        assert!(!version_ok("a/b", "1.2.3"));
        assert!(!version_ok("a/b", "v1.02.3"));
        assert!(!version_ok("a/b", "latest"));
        // `/v2` is part of the identity.
        assert_ne!(
            Coordinate::new(Ecosystem::Go, "github.com/x/y/v2"),
            Coordinate::new(Ecosystem::Go, "github.com/x/y")
        );
    }

    #[test]
    fn go_mod_requires_replaces_and_publication() {
        let out = run(&[
            file("go.mod", GO_MOD),
            file("third/only/go.mod", "module github.com/pinned/only\n"),
            file(
                "internal/tools/go.mod",
                "module github.com/acme/widget/internal/tools\n",
            ),
            file(
                "examples/demo/go.mod",
                "module example.com/demo\nrequire github.com/acme/widget/v2 v2.0.0\n",
            ),
        ]);
        let root = module_by_manifest(&out, "go.mod");
        let only = module_by_manifest(&out, "third/only/go.mod");
        let tools = module_by_manifest(&out, "internal/tools/go.mod");
        let demo = module_by_manifest(&out, "examples/demo/go.mod");
        assert_eq!(out.modules[demo.0 as usize].role, ModuleRole::Example);

        // Publications: primary modules only, exact, with /v2 kept.
        let pubs: Vec<&str> = out
            .publications
            .iter()
            .map(|p| p.coordinate.name.as_str())
            .collect();
        assert_eq!(
            pubs,
            [
                "github.com/acme/widget/v2",
                "github.com/pinned/only",
                "github.com/acme/widget/internal/tools"
            ]
        );
        assert_eq!(out.publications[0].confidence, Confidence::Exact);
        assert_eq!(out.publications[0].provenance.line, Some(2));

        let cobra = dep(&out, root, "github.com/spf13/cobra", DepSource::Declared);
        assert_eq!(cobra.constraint.as_ref().unwrap().raw, "v1.8.0");
        assert!(cobra.constraint.as_ref().unwrap().parsed);
        assert_eq!(cobra.scope, Scope::Compile);
        assert_eq!(cobra.target, Resolution::Pending);
        assert_eq!(
            cobra.provenance.cite(&SnapshotId {
                repo_id: "r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".into()
            }),
            "r@main:go.mod#L7"
        );
        // `// indirect` requires are flagged as transitive pins, not direct
        // declarations.
        let text = dep(&out, root, "golang.org/x/text", DepSource::Indirect);
        assert_eq!(text.scope, Scope::Compile);
        assert_eq!(text.provenance.line, Some(11));
        assert!(out.dependencies.iter().all(
            |d| !(d.coordinate.name == "golang.org/x/text" && d.source == DepSource::Declared)
        ));
        assert_eq!(
            dep(&out, root, "golang.org/x/sync", DepSource::Declared).scope,
            Scope::Compile
        );
        // Versioned replace that matches -> internal.
        assert_eq!(
            dep(&out, root, "github.com/pinned/only", DepSource::Declared).target,
            Resolution::InternalResolved { module: only }
        );
        // Versioned replace for another version does not apply.
        assert_eq!(
            dep(&out, root, "github.com/pinned/other", DepSource::Declared).target,
            Resolution::Pending
        );
        assert_eq!(
            dep(
                &out,
                root,
                "github.com/acme/widget/internal/tools",
                DepSource::Declared
            )
            .target,
            Resolution::InternalResolved { module: tools }
        );
        // Module replacement: original row kept, replacement row added.
        assert_eq!(
            dep(&out, root, "github.com/old/thing", DepSource::Declared).target,
            Resolution::Pending
        );
        let fork = dep(&out, root, "github.com/fork/thing", DepSource::Declared);
        assert_eq!(fork.constraint.as_ref().unwrap().raw, "v1.2.1");
        assert_eq!(fork.provenance.line, Some(20));
        // Consumers never see the replacement: the published go.mod keeps
        // the original requirement only.
        let fp = fork.published.as_ref().unwrap();
        assert_eq!(fp.form, crate::model::PublishedForm::Unchecked);
        assert_eq!(
            fp.why.as_deref(),
            Some(crate::model::published_why::NOT_PUBLISHED)
        );
        assert_eq!(
            dep(&out, root, "github.com/old/thing", DepSource::Declared)
                .published
                .as_ref()
                .unwrap()
                .form,
            crate::model::PublishedForm::Confirmed
        );
        // Suffix mismatch is kept, flagged unparsed, with a diagnostic.
        let bad = dep(&out, root, "github.com/bad/v3", DepSource::Declared);
        assert!(!bad.constraint.as_ref().unwrap().parsed);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.provenance.line == Some(16) && d.code == DiagCode::ParseError)
        );
        // exclude produces no edge; 9 requires + 1 replacement row.
        assert_eq!(deps_of(&out, root).len(), 10);
        // Example module deps are recorded.
        assert_eq!(deps_of(&out, demo).len(), 1);
    }

    #[test]
    fn go_replace_outside_repo_stays_pending_and_missing_dir_is_unresolved() {
        let out = run(&[file(
            "svc/go.mod",
            "module example.com/svc\nrequire (\n\texample.com/lib v1.0.0\n\texample.com/gone v1.0.0\n)\nreplace example.com/lib => ../../lib\nreplace example.com/gone => ./gone\n",
        )]);
        let svc = module_by_manifest(&out, "svc/go.mod");
        assert_eq!(
            dep(&out, svc, "example.com/lib", DepSource::Declared).target,
            Resolution::Pending
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.provenance.line == Some(6) && d.code == DiagCode::UnevaluatedExpression)
        );
        assert!(matches!(
            dep(&out, svc, "example.com/gone", DepSource::Declared).target,
            Resolution::Unresolved { .. }
        ));
    }

    #[test]
    fn go_work_parents_members_and_applies_replaces() {
        let work = "go 1.22\n\nuse (\n\t.\n\t./cmd\n\t./missing\n)\nuse ../outside\n\nreplace example.com/ext => ./forks/ext\n";
        let out = run(&[
            file("go.work", work),
            file(
                "go.mod",
                "module example.com/app\nrequire example.com/app/cmd v0.1.0\n",
            ),
            file(
                "cmd/go.mod",
                "module example.com/app/cmd\nrequire (\n\texample.com/app v0.1.0\n\texample.com/ext v1.0.0\n)\n",
            ),
            file("forks/ext/go.mod", "module example.com/ext\n"),
        ]);
        let w = module_by_manifest(&out, "go.work");
        let app = module_by_manifest(&out, "go.mod");
        let cmd = module_by_manifest(&out, "cmd/go.mod");
        let ext = module_by_manifest(&out, "forks/ext/go.mod");
        assert_eq!(out.modules[w.0 as usize].name, None);
        assert_eq!(out.modules[app.0 as usize].parent, Some(w));
        assert_eq!(out.modules[cmd.0 as usize].parent, Some(w));
        assert_eq!(out.modules[ext.0 as usize].parent, None);
        // go.work publishes nothing.
        assert!(out.publications.iter().all(|p| p.module != w));
        // Member -> member is internal.
        assert_eq!(
            dep(&out, app, "example.com/app/cmd", DepSource::Declared).target,
            Resolution::InternalResolved { module: cmd }
        );
        assert_eq!(
            dep(&out, cmd, "example.com/app", DepSource::Declared).target,
            Resolution::InternalResolved { module: app }
        );
        // go.work replace applies to members.
        assert_eq!(
            dep(&out, cmd, "example.com/ext", DepSource::Declared).target,
            Resolution::InternalResolved { module: ext }
        );
        // Missing and outside `use`s are diagnosed.
        let lines: Vec<_> = out
            .diagnostics
            .iter()
            .filter(|d| d.provenance.path == "go.work")
            .map(|d| d.provenance.line)
            .collect();
        assert_eq!(lines, [Some(6), Some(8)]);
    }

    #[test]
    fn go_dotless_module_paths_are_not_published() {
        let out = run(&[file("tools/go.mod", "module tools\nrequire a.b/c v1.0.0\n")]);
        assert_eq!(out.modules.len(), 1);
        assert_eq!(out.modules[0].name.as_deref(), Some("tools"));
        assert!(out.publications.is_empty());
        assert_eq!(out.dependencies.len(), 1);
        assert!(gomod::fetchable("golang.org/x/sync"));
        assert!(!gomod::fetchable("compliance"));
        assert!(!gomod::fetchable("example/foo"));
    }

    #[test]
    fn go_mod_without_module_is_diagnosed() {
        let out = run(&[file("go.mod", "go 1.21\nrequire a.b/c v1.0.0\n")]);
        assert_eq!(out.modules.len(), 1);
        assert_eq!(out.modules[0].name, None);
        assert!(out.publications.is_empty());
        assert_eq!(out.dependencies.len(), 1);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.code == DiagCode::ParseError)
        );
    }

    // ---------------------------------------------------------------- TOML

    #[test]
    fn toml_reader_covers_cargo_syntax() {
        let src = r#"
# comment
[package]
name = "demo"   # trailing
version = "0.1.0"
description = """
multi "quoted" \
  line"""
license = '''raw\path'''
authors = ["a <a@x>", 'b',
  # inside
  "c",
]
edition = 2021
publish = false
when = 1979-05-27 07:32:00Z

[dependencies]
serde = { version = "1", features = ["derive"], nested = { deep = [1, [2, 3]] } }
"quoted.key" = "2"
a.b.c = "dotted"

[target.'cfg(target_os = "linux")'.dependencies]
libc = "0.2"

[[package2]]
name = "x"
[[package2]]
name = "y"
[package2.sub]
k = "\u00e9\t"
"#;
        let t = toml::parse(src, 64).expect("parses");
        let pkg = t.table("package").unwrap();
        assert_eq!(pkg.line, 3);
        assert_eq!(pkg.str("name"), Some("demo"));
        assert_eq!(pkg.entry("version").unwrap().line, 5);
        assert_eq!(pkg.str("description"), Some("multi \"quoted\" line"));
        assert_eq!(pkg.str("license"), Some("raw\\path"));
        assert_eq!(pkg.array("authors").unwrap().len(), 3);
        assert_eq!(
            pkg.get("edition"),
            Some(&toml::Value::Scalar("2021".into()))
        );
        assert_eq!(pkg.bool("publish"), Some(false));
        assert_eq!(pkg.entry("publish").unwrap().line, 15);
        assert_eq!(
            pkg.get("when"),
            Some(&toml::Value::Scalar("1979-05-27 07:32:00Z".into()))
        );
        let deps = t.table("dependencies").unwrap();
        assert_eq!(deps.table("serde").unwrap().str("version"), Some("1"));
        assert_eq!(deps.str("quoted.key"), Some("2"));
        assert_eq!(
            deps.table("a").unwrap().table("b").unwrap().str("c"),
            Some("dotted")
        );
        let linux = t
            .table("target")
            .unwrap()
            .table("cfg(target_os = \"linux\")")
            .unwrap();
        assert_eq!(
            linux.table("dependencies").unwrap().str("libc"),
            Some("0.2")
        );
        let arr = t.array("package2").unwrap();
        assert_eq!(arr.len(), 2);
        let toml::Value::Table(y) = &arr[1] else {
            panic!()
        };
        assert_eq!(y.line, 28);
        assert_eq!(y.table("sub").unwrap().str("k"), Some("é\t"));
    }

    #[test]
    fn toml_reader_rejects_bad_input_and_caps_depth() {
        for bad in [
            "a = ",
            "a = \"open",
            "[a",
            "a = [1 2]",
            "a = { b = 1",
            "= 1",
            "a = 1 b = 2",
            "a = \"\\q\"",
            "a = 1\n[a]\n",
            "a = '''x",
        ] {
            assert!(toml::parse(bad, 64).is_err(), "{bad:?}");
        }
        let deep = format!("a = {}{}", "[".repeat(100), "]".repeat(100));
        let e = toml::parse(&deep, 64).unwrap_err();
        assert!(e.depth);
        let deep_key = format!("{} = 1", vec!["k"; 100].join("."));
        assert!(toml::parse(&deep_key, 64).unwrap_err().depth);
        let e = toml::parse("a = 1\n\nb = [\n1,\n2 3]\n", 64).unwrap_err();
        assert_eq!(e.line, 5);
    }

    // ---------------------------------------------------------------- Cargo

    const WS_ROOT: &str = r#"
[workspace]
members = ["crates/*", "tools/gen", "crates/skipped/inner"]
exclude = ["crates/skipped"]

[workspace.package]
version = "1.4.0"

[workspace.dependencies]
serde = { version = "1.0.190", features = ["derive"] }
codec = { path = "crates/codec" }
rand08 = { package = "rand", version = "0.8" }
unused = "9"
"#;

    const CORE: &str = r#"
[package]
name = "acme_core"
version.workspace = true
edition = "2021"

[dependencies]
serde = { workspace = true, optional = true }
codec = { workspace = true }
rand08 = { workspace = true }
anyhow = "1"
regex-old = { package = "regex", version = "=1.5.0" }
local = { path = "../../extra/local" }
nowhere = { path = "../ghost" }
escape = { path = "../../../../up" }
fork = { git = "https://github.com/acme/fork", branch = "dev" }
weird = { version = "not a version" }
missing = { workspace = true }

[dev-dependencies]
anyhow = "1"
tempfile = "3.8"

[build-dependencies]
cc = "1.0.83"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[target.x86_64-pc-windows-msvc.dependencies]
winapi = { version = "0.3", features = ["x"] }

[dependencies.toml]
version = "0.8"
"#;

    fn cargo_fixture() -> Vec<SourceFile> {
        vec![
            file("Cargo.toml", WS_ROOT),
            file("crates/core/Cargo.toml", CORE),
            file(
                "crates/codec/Cargo.toml",
                "[package]\nname = \"codec\"\nversion = \"0.0.1\"\npublish = false\n",
            ),
            file(
                "crates/skipped/Cargo.toml",
                "[package]\nname = \"skipped\"\nversion = \"0.1.0\"\n",
            ),
            file(
                "crates/skipped/inner/Cargo.toml",
                "[package]\nname = \"inner\"\nversion.workspace = true\n",
            ),
            file(
                "extra/local/Cargo.toml",
                "[package]\nname = \"local\"\nversion = \"0.2.0\"\npublish = [\"internal-registry\"]\n",
            ),
            file(
                "fuzz/Cargo.toml",
                "[package]\nname = \"fuzz\"\nversion = \"0.0.0\"\npublish = false\n[workspace]\nmembers = [\".\"]\n",
            ),
            file(
                "Cargo.lock",
                r#"version = 3

[[package]]
name = "acme_core"
version = "1.4.0"
dependencies = [
 "anyhow",
 "codec",
 "rand 0.8.5",
 "serde",
]

[[package]]
name = "anyhow"
version = "1.0.75"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "codec"
version = "0.0.1"

[[package]]
name = "rand"
version = "0.7.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "rand"
version = "0.8.5"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.193"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
            ),
        ]
    }

    #[test]
    fn cargo_modules_workspace_and_publications() {
        let out = run(&cargo_fixture());
        let root = module_by_manifest(&out, "Cargo.toml");
        let core = module_by_manifest(&out, "crates/core/Cargo.toml");
        let codec = module_by_manifest(&out, "crates/codec/Cargo.toml");
        let skipped = module_by_manifest(&out, "crates/skipped/Cargo.toml");
        let local = module_by_manifest(&out, "extra/local/Cargo.toml");
        let fuzz = module_by_manifest(&out, "fuzz/Cargo.toml");
        let m = |i: ModuleIdx| &out.modules[i.0 as usize];
        assert_eq!(m(root).name, None, "virtual workspace has no name");
        assert_eq!(m(core).name.as_deref(), Some("acme_core"));
        assert_eq!(m(core).parent, Some(root));
        assert_eq!(m(codec).parent, Some(root));
        assert_eq!(m(skipped).parent, None, "excluded");
        let inner = module_by_manifest(&out, "crates/skipped/inner/Cargo.toml");
        assert_eq!(m(inner).parent, Some(root), "explicit member beats exclude");
        assert_eq!(m(local).parent, Some(root), "below the root, not excluded");
        assert_eq!(m(fuzz).parent, None, "own workspace");
        assert_eq!(m(core).provenance.line, Some(3));

        let pubs: Vec<(&str, Option<&str>)> = out
            .publications
            .iter()
            .map(|p| (p.coordinate.name.as_str(), p.version.as_deref()))
            .collect();
        assert_eq!(
            pubs,
            [
                ("acme-core", Some("1.4.0")),
                ("skipped", Some("0.1.0")),
                ("inner", Some("1.4.0")),
                ("local", Some("0.2.0")),
            ]
        );
    }

    #[test]
    fn cargo_fixture_cites_name_lines() {
        // Cargo.lock rows and package modules cite `name = "..."`, not the
        // `[[package]]` / `[package]` header.
        let files = cargo_fixture();
        let spec: Vec<(&str, &str)> = files
            .iter()
            .map(|f| (f.path.as_str(), std::str::from_utf8(&f.bytes).unwrap()))
            .collect();
        let out = run(&files);
        assert!(crate::audit::assert_cites_name(&spec, &out, |_, _| false) > 20);
    }

    #[test]
    fn cargo_declared_dependencies() {
        let out = run(&cargo_fixture());
        let core = module_by_manifest(&out, "crates/core/Cargo.toml");
        let codec = module_by_manifest(&out, "crates/codec/Cargo.toml");
        let local = module_by_manifest(&out, "extra/local/Cargo.toml");
        let d = |n: &str, s| dep(&out, core, n, s);
        use DepSource::{Declared, WorkspaceInherited};

        let serde = d("serde", WorkspaceInherited);
        assert_eq!(serde.constraint.as_ref().unwrap().raw, "1.0.190");
        assert_eq!(serde.scope, Scope::Optional);
        assert_eq!(serde.provenance.path, "crates/core/Cargo.toml");
        assert_eq!(serde.provenance.line, Some(8));
        assert_eq!(
            d("codec", WorkspaceInherited).target,
            Resolution::InternalResolved { module: codec }
        );
        // Renamed in the workspace table.
        let rand = d("rand", WorkspaceInherited);
        assert_eq!(rand.raw_name, "rand");
        assert_eq!(rand.constraint.as_ref().unwrap().raw, "0.8");
        // Renamed locally.
        let regex = d("regex", Declared);
        assert_eq!(regex.constraint.as_ref().unwrap().raw, "=1.5.0");
        assert!(regex.constraint.as_ref().unwrap().parsed);
        assert_eq!(
            d("local", Declared).target,
            Resolution::InternalResolved { module: local }
        );
        assert!(matches!(
            d("nowhere", Declared).target,
            Resolution::Unresolved { .. }
        ));
        assert!(matches!(
            d("escape", Declared).target,
            Resolution::Unresolved { .. }
        ));
        let fork = d("fork", Declared);
        assert_eq!(
            fork.constraint.as_ref().unwrap().raw,
            "git+https://github.com/acme/fork?branch=dev"
        );
        assert_eq!(fork.target, Resolution::Pending);
        assert!(!d("weird", Declared).constraint.as_ref().unwrap().parsed);
        assert!(matches!(
            d("missing", WorkspaceInherited).target,
            Resolution::Unresolved { .. }
        ));
        // anyhow is in [dependencies] and [dev-dependencies]: folded to compile.
        let anyhow: Vec<_> = deps_of(&out, core)
            .into_iter()
            .filter(|x| x.coordinate.name == "anyhow" && x.source == Declared)
            .collect();
        assert_eq!(anyhow.len(), 1);
        assert_eq!(anyhow[0].scope, Scope::Compile);
        assert_eq!(d("tempfile", Declared).scope, Scope::Dev);
        assert_eq!(d("cc", Declared).scope, Scope::Build);
        assert_eq!(d("libc", Declared).scope, Scope::Compile);
        assert_eq!(d("winapi", Declared).scope, Scope::Compile);
        assert_eq!(d("toml", Declared).provenance.line, Some(33));
        // The unused workspace entry produces nothing.
        assert!(
            out.dependencies
                .iter()
                .all(|x| x.coordinate.name != "unused")
        );
    }

    #[test]
    fn cargo_lock_gives_direct_locked_versions() {
        let out = run(&cargo_fixture());
        let core = module_by_manifest(&out, "crates/core/Cargo.toml");
        let codec = module_by_manifest(&out, "crates/codec/Cargo.toml");
        let locked: Vec<(&str, Option<&str>)> = deps_of(&out, core)
            .into_iter()
            .filter(|d| d.source == DepSource::Locked)
            .map(|d| (d.coordinate.name.as_str(), d.locked_version.as_deref()))
            .collect();
        assert_eq!(
            locked,
            [
                ("anyhow", Some("1.0.75")),
                ("codec", Some("0.0.1")),
                ("rand", Some("0.8.5")),
                ("serde", Some("1.0.193")),
            ]
        );
        let serde = dep(&out, core, "serde", DepSource::Locked);
        assert_eq!(serde.scope, Scope::Optional, "scope copied from declared");
        assert_eq!(serde.provenance.path, "Cargo.lock");
        assert_eq!(serde.provenance.line, Some(33));
        assert_eq!(
            dep(&out, core, "codec", DepSource::Locked).target,
            Resolution::InternalResolved { module: codec }
        );
        // Only the core entry in the lock has dependencies; no transitive rows.
        assert!(
            out.dependencies
                .iter()
                .filter(|d| d.source == DepSource::Locked)
                .all(|d| d.module == core)
        );
    }

    #[test]
    fn cargo_lockfile_v1_strings_and_ambiguity() {
        let out = run(&[
            file(
                "Cargo.toml",
                "[package]\nname = \"solo\"\nversion = \"0.1.0\"\n[dependencies]\nrand = \"*\"\nlog = \"0.4\"\n",
            ),
            file(
                "Cargo.lock",
                "[[package]]\nname = \"solo\"\nversion = \"0.1.0\"\ndependencies = [\n \"log 0.4.20 (registry+x)\",\n \"rand\",\n]\n\n[[package]]\nname = \"log\"\nversion = \"0.4.20\"\nsource = \"registry+x\"\n\n[[package]]\nname = \"rand\"\nversion = \"0.7.3\"\nsource = \"registry+x\"\n[[package]]\nname = \"rand\"\nversion = \"0.8.5\"\nsource = \"registry+x\"\n[[package]]\nname = \"log\"\nversion = \"0.4.20\"\ndependencies = [\"log 0.4.20 (registry+x)\"]\n",
            ),
        ]);
        let solo = module_by_manifest(&out, "Cargo.toml");
        assert_eq!(
            dep(&out, solo, "log", DepSource::Locked)
                .locked_version
                .as_deref(),
            Some("0.4.20")
        );
        // Two `log 0.4.20` entries: the `(source)` suffix picks the registry one.
        assert_eq!(
            dep(&out, solo, "log", DepSource::Locked).provenance.line,
            Some(10)
        );
        assert!(
            out.dependencies
                .iter()
                .all(|d| !(d.coordinate.name == "rand" && d.source == DepSource::Locked))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.provenance.path == "Cargo.lock" && d.message.contains("matches 2"))
        );
    }

    #[test]
    fn cargo_published_form_follows_publish() {
        use crate::model::PublishedForm;
        let deps =
            "[dependencies]\nserde = \"1\"\ngitdep = { git = \"https://example.test/g.git\" }\n";
        let out = run(&[
            file(
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\", \"b\", \"c\", \"d\"]\n[workspace.package]\npublish = false\n",
            ),
            file(
                "a/Cargo.toml",
                &format!("[package]\nname = \"a\"\nversion = \"1.0.0\"\npublish = false\n{deps}"),
            ),
            // Near-miss: publishes.
            file(
                "b/Cargo.toml",
                &format!("[package]\nname = \"b\"\nversion = \"1.0.0\"\n{deps}"),
            ),
            file(
                "c/Cargo.toml",
                &format!(
                    "[package]\nname = \"c\"\nversion = \"1.0.0\"\npublish.workspace = true\n{deps}"
                ),
            ),
            file(
                "d/Cargo.toml",
                &format!(
                    "[package]\nname = \"d\"\nversion = \"1.0.0\"\npublish = [\"internal\"]\n{deps}"
                ),
            ),
        ]);
        let verdict = |manifest: &str, name: &str| {
            let m = module_by_manifest(&out, manifest);
            let p = dep(&out, m, name, DepSource::Declared)
                .published
                .clone()
                .unwrap();
            (p.form, p.why)
        };
        let not_published = (
            PublishedForm::Unchecked,
            Some(why::NOT_PUBLISHED.to_string()),
        );
        let computed = (
            PublishedForm::Unchecked,
            Some(why::COMPUTED_CONFIG.to_string()),
        );
        assert_eq!(verdict("a/Cargo.toml", "serde"), not_published);
        assert_eq!(verdict("a/Cargo.toml", "gitdep"), not_published);
        assert_eq!(
            verdict("b/Cargo.toml", "serde"),
            (PublishedForm::Confirmed, None)
        );
        // A git dependency with no version cannot be published as written.
        assert_eq!(verdict("b/Cargo.toml", "gitdep"), computed);
        // `publish.workspace = true` follows `[workspace.package]`.
        assert_eq!(verdict("c/Cargo.toml", "serde"), not_published);
        assert!(
            out.publications
                .iter()
                .all(|p| p.coordinate.name != "a" && p.coordinate.name != "c")
        );
        assert_eq!(
            verdict("d/Cargo.toml", "serde"),
            (PublishedForm::Confirmed, None)
        );
    }

    #[test]
    fn cargo_req_grammar() {
        for ok in [
            "1",
            "1.2",
            "1.2.3",
            "^1.2",
            "~0.3.1",
            "=1.0.0-beta.2",
            ">=1, <2",
            "*",
            "1.*",
            "0.2.*",
            "> 1.0",
            "1.2.3+build.5",
        ] {
            assert!(cargo_req_ok(ok), "{ok}");
        }
        for bad in [
            "", "abc", "1.2.3.4", "1.*.3", ">=", "1.2-beta", "^1,", "1..2",
        ] {
            assert!(!cargo_req_ok(bad), "{bad}");
        }
    }

    /// An empty go.mod declares nothing; one without its module line does.
    #[test]
    fn a_go_mod_without_a_module_is_not_read_unless_it_is_empty() {
        for (text, want) in [
            ("", Severity::Info),
            ("\n// nothing\n", Severity::Info),
            ("require ex.org/a v1.0.0\n", Severity::Warn),
        ] {
            let out = run(&[file("go.mod", text)]);
            let notes = out
                .diagnostics
                .iter()
                .filter(|d| d.code == DiagCode::ParseError);
            let notes: Vec<Severity> = notes.map(|d| d.severity).collect();
            assert_eq!(notes, [want], "{text:?}");
        }
    }

    /// The module of a tool is the longest required path above it; a tool of
    /// the module itself has none.
    #[test]
    fn a_tool_makes_its_requirement_direct() {
        let direct = |tools: &str| -> Vec<String> {
            let req = ["ex.org", "ex.org/t", "ex.org/t/v2", "ex.org/tool"]
                .map(|p| format!("require {p} v1.0.0 // indirect\n"))
                .concat();
            let g = gomod::parse(&format!("module ex.org/app\n{req}{tools}"));
            assert!(g.errors.is_empty(), "{:?}", g.errors);
            let direct = g.requires.iter().filter(|r| !r.indirect);
            direct.map(|r| r.path.clone()).collect()
        };
        assert!(direct("").is_empty());
        assert_eq!(direct("tool ex.org/t/cmd/x\n"), ["ex.org/t"]);
        assert_eq!(direct("tool ex.org/t/v2/x\n"), ["ex.org/t/v2"]);
        assert_eq!(
            direct("tool (\n\tex.org/tool\n\tex.org/t\n)\n"),
            ["ex.org/t", "ex.org/tool"]
        );
        assert!(direct("tool ex.org/app/cmd/x\n").is_empty());
        // Also when the module requires itself.
        assert!(
            direct("require ex.org/app v1.0.0 // indirect\ntool ex.org/app/cmd/x\n").is_empty()
        );
        assert_eq!(gomod::parse("tool a b\n").errors.len(), 1);
    }

    /// A module that is required and nested in the own one is a module of its
    /// own; the longest required path is the module of a tool.
    #[test]
    fn a_tool_of_a_nested_module_is_found() {
        let g = gomod::parse(
            "module ex.org/app\nrequire ex.org/app/sub v1.0.0 // indirect\nrequire ex.org v1.0.0 // indirect\ntool ex.org/app/sub/x\ntool ex.org/apple\ntool ex.org/app\n",
        );
        let direct: Vec<bool> = g.requires.iter().map(|r| !r.indirect).collect();
        assert_eq!(direct, [true, true]);
        let g = gomod::parse(
            "module ex.org/app\nrequire ex.org v1.0.0 // indirect\ntool ex.org/app/y\n",
        );
        assert!(g.requires[0].indirect);
    }

    /// One long path, or many: the work grows with the file.
    #[test]
    fn the_work_of_tools_grows_with_the_file() {
        use crate::work::steps_of;
        type Make = fn(usize) -> String;
        let shapes: [(&str, Make); 3] = [
            ("one long path", |n| {
                format!("require a v1\ntool a{}\n", "/b".repeat(n))
            }),
            ("long paths of modules", |n| {
                let p = "/b".repeat(n);
                format!("require a{p} v1\ntool a{p}/c\n")
            }),
            ("many tools", |n| {
                (0..n / 4)
                    .map(|i| format!("require a/b{i} v1\ntool a/b{i}/c\n"))
                    .collect()
            }),
        ];
        for (what, make) in shapes {
            let steps = |n: usize| {
                let text = make(n);
                steps_of(|| {
                    gomod::parse(&text);
                }) as usize
            };
            let (one, two) = (steps(20_000), steps(40_000));
            assert!(two < one * 5 / 2 + 10, "{what}: {one} {two}");
            assert!(two < 8 * make(40_000).len(), "{what}: {two}");
        }
    }

    #[test]
    fn join_rel_normalizes_and_refuses_escapes() {
        assert_eq!(join_rel("a/b", "../c").as_deref(), Some("a/c"));
        assert_eq!(join_rel("", "./x/./y/").as_deref(), Some("x/y"));
        assert_eq!(join_rel("a", "..").as_deref(), Some(""));
        assert_eq!(join_rel("a", "../.."), None);
        assert_eq!(join_rel("a", "/abs"), None);
        assert_eq!(join_rel("a", "C:\\x"), None);
    }

    // ---------------------------------------------------------------- safety

    #[test]
    fn bad_files_become_diagnostics() {
        let mut bad = file("Cargo.toml", "");
        bad.bytes = b"[package]\nname = \"\xff\"\n".to_vec();
        let out = run(&[
            bad,
            file("sub/Cargo.toml", "[package\nname = 1"),
            file("deep/Cargo.toml", &format!("a = {}", "{b = ".repeat(80))),
        ]);
        assert!(out.modules.is_empty());
        let codes: Vec<DiagCode> = out.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            [DiagCode::NotUtf8, DiagCode::ParseError, DiagCode::DepthCap]
        );
    }

    #[test]
    fn fact_cap_stops_emission() {
        let mut text = String::from("module m\nrequire (\n");
        for i in 0..50 {
            text.push_str(&format!("\tex.com/d{i} v1.0.0\n"));
        }
        text.push_str(")\n");
        let limits = Limits {
            max_facts_per_file: 10,
            ..Limits::DEFAULT
        };
        let out = run_with(&[file("go.mod", &text)], &limits);
        let facts = out.modules.len() + out.publications.len() + out.dependencies.len();
        assert_eq!(facts, 10);
        assert_eq!(
            out.diagnostics
                .iter()
                .filter(|d| d.code == DiagCode::CountCap)
                .count(),
            1
        );
    }

    #[test]
    fn wide_hostile_inputs_stay_linear() {
        // 200k distinct keys in one table: quadratic lookups would hang here.
        let mut wide = String::from("[t]\n");
        for i in 0..200_000 {
            wide.push_str(&format!("k{i} = 1\n"));
        }
        let t = toml::parse(&wide, 64).expect("parses");
        let t = t.table("t").unwrap();
        assert_eq!(t.entries().len(), 200_000);
        assert_eq!(t.entry("k199999").unwrap().line, 200_001);

        // A lockfile where every entry shares one name and the member lists
        // each as a bare dependency: bounded candidates, capped diagnostics.
        let n = 5_000;
        let mut lock =
            String::from("[[package]]\nname = \"m\"\nversion = \"0.1.0\"\ndependencies = [\n");
        for _ in 0..n {
            lock.push_str(" \"x\",\n");
        }
        lock.push_str("]\n");
        for i in 0..n {
            lock.push_str(&format!(
                "[[package]]\nname = \"x\"\nversion = \"0.0.{i}\"\nsource = \"registry+r\"\n"
            ));
        }
        let limits = Limits {
            max_facts_per_file: 100,
            ..Limits::DEFAULT
        };
        let out = run_with(
            &[
                file(
                    "Cargo.toml",
                    "[package]\nname = \"m\"\nversion = \"0.1.0\"\n",
                ),
                file("Cargo.lock", &lock),
            ],
            &limits,
        );
        let lock_diags = out
            .diagnostics
            .iter()
            .filter(|d| d.provenance.path == "Cargo.lock")
            .count();
        assert!(lock_diags <= 101, "{lock_diags}");
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.code == DiagCode::CountCap && d.provenance.path == "Cargo.lock")
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("more than 64"))
        );
    }

    #[test]
    fn every_truncation_is_panic_free() {
        let mut lock_and_more = cargo_fixture();
        lock_and_more.push(file("go.mod", GO_MOD));
        lock_and_more.push(file(
            "go.work",
            "go 1.22\nuse (\n\t.\n)\nreplace a => ./b\n",
        ));
        for f in &lock_and_more {
            let text = String::from_utf8(f.bytes.clone()).unwrap();
            for cut in 0..=f.bytes.len() {
                let mut g = f.clone();
                g.bytes.truncate(cut);
                let _ = run(&[g]);
                if let Some(s) = text.get(..cut) {
                    let _ = toml::parse(s, 8);
                    let _ = gomod::parse(s);
                }
            }
        }
        // Multi-byte text cut mid-character must also be safe.
        let mut g = file("Cargo.toml", "[package]\nname = \"é漢字\"\n");
        for cut in 0..g.bytes.len() {
            let mut h = g.clone();
            h.bytes.truncate(cut);
            let _ = run(&[h]);
        }
        g.bytes.extend_from_slice(b"\nx = '\xe6\xbc'");
        let _ = run(&[g]);
    }

    /// T0 extraction over every repo's default branch, with this parser group
    /// only. Run with
    /// `LANTERNFISH_DEPS_T0_MANIFEST=/path/T0.json cargo test -p lanternfish-deps --release -- --ignored --nocapture t0_counts`.
    #[test]
    #[ignore = "reads the T0 mirrors"]
    fn t0_counts() {
        use std::collections::BTreeMap;
        let Ok(path) = std::env::var("LANTERNFISH_DEPS_T0_MANIFEST") else {
            eprintln!("LANTERNFISH_DEPS_T0_MANIFEST not set; skipping");
            return;
        };
        let manifest = lanternfish_core::Manifest::load(&path).expect("manifest");
        let parser = GoCargoParser;
        let parsers: [&dyn EcosystemParser; 1] = [&parser];
        let mut c: BTreeMap<String, usize> = BTreeMap::new();
        let add = |c: &mut BTreeMap<String, usize>, k: String, n: usize| {
            *c.entry(k).or_default() += n;
        };
        let mut checks: Vec<String> = Vec::new();
        for repo in &manifest.repos {
            let Some(rf) = crate::default_ref(repo) else {
                continue;
            };
            let res =
                crate::extract_snapshot(repo, rf, &parsers, &Limits::DEFAULT).expect("extract");
            let o = &res.output;
            let files = res.files_read.values().sum::<usize>();
            if files > 0 {
                add(&mut c, "repos_with_files".into(), 1);
            }
            add(&mut c, "files_read".into(), files);
            for m in &o.modules {
                add(&mut c, format!("modules/{}/{:?}", m.ecosystem, m.role), 1);
            }
            for p in &o.publications {
                add(
                    &mut c,
                    format!("publications/{}", p.coordinate.ecosystem),
                    1,
                );
            }
            for d in &o.dependencies {
                let res = match &d.target {
                    Resolution::Pending => "pending",
                    Resolution::InternalResolved { .. } => "internal",
                    Resolution::Unresolved { .. } => "unresolved",
                    _ => "other",
                };
                add(
                    &mut c,
                    format!("dependencies/{}/{:?}", d.coordinate.ecosystem, d.source),
                    1,
                );
                add(
                    &mut c,
                    format!("resolution/{}/{res}", d.coordinate.ecosystem),
                    1,
                );
            }
            for d in &o.diagnostics {
                add(
                    &mut c,
                    format!("diagnostics/{:?}/{:?}", d.severity, d.code),
                    1,
                );
            }
            let pubs: Vec<&str> = o
                .publications
                .iter()
                .map(|p| p.coordinate.name.as_str())
                .collect();
            let mods = o.modules.len();
            let internal = o
                .dependencies
                .iter()
                .filter(|d| matches!(d.target, Resolution::InternalResolved { .. }))
                .count();
            if mods > 0 {
                checks.push(format!(
                    "{}: {} modules, {} pubs (e.g. {:?}), {} deps, {} internal, {} diags",
                    repo.repo_id,
                    mods,
                    pubs.len(),
                    pubs.iter().take(3).collect::<Vec<_>>(),
                    o.dependencies.len(),
                    internal,
                    o.diagnostics.len()
                ));
            }
            for d in &o.dependencies {
                if let Resolution::Unresolved { reason } = &d.target {
                    checks.push(format!(
                        "  UNRESOLVED {} {}: {reason}",
                        d.provenance.cite(&res.snapshot),
                        d.coordinate
                    ));
                }
            }
            for d in &o.diagnostics {
                checks.push(format!(
                    "  {:?} {} {:?}: {}",
                    d.severity,
                    d.provenance.cite(&res.snapshot),
                    d.code,
                    d.message
                ));
            }
        }
        let report = serde_json::json!({ "counts": c, "repos": checks });
        let text = serde_json::to_string_pretty(&report).expect("json");
        println!("{text}");
        if let Ok(out) = std::env::var("LANTERNFISH_DEPS_T0_OUT") {
            std::fs::write(out, text).expect("write report");
        }
    }

    /// Cargo refuses it; what it declares is no less there.
    #[test]
    fn a_workspace_without_a_package_that_declares_is_noted() {
        for (text, want) in [
            ("[workspace]\nmembers = []\n", false),
            (
                "[workspace.dependencies]\na = \"1\"\n[patch.crates-io]\nb = {path = \"b\"}\n",
                false,
            ),
            ("[workspace]\n[dependencies]\na = \"1\"\n", true),
            (
                "[package]\nname = \"p\"\n[workspace]\n[dependencies]\na = \"1\"\n",
                false,
            ),
        ] {
            let out = run(&[file("Cargo.toml", text)]);
            let noted = out.diagnostics.iter().any(|d| d.severity == Severity::Warn);
            assert_eq!(noted, want, "{text}: {:?}", out.diagnostics);
        }
    }

    /// `exclude` keeps a link out of the members.
    #[test]
    fn an_excluded_link_is_no_member_of_a_cargo_workspace() {
        let noted = |exclude: &str| {
            let text = format!("[workspace]\nmembers = [\"c/*\"]\nexclude = [{exclude}]\n");
            let snapshot = SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".repeat(40),
            };
            let out = GoCargoParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &[file("Cargo.toml", &text)],
                unread: &[],
                gitlinks: &[],
                symlinks: &["c/x".to_string()],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            });
            let prefix = crate::model::not_in_full::PREFIX;
            out.diagnostics
                .iter()
                .any(|d| d.message.starts_with(prefix))
        };
        assert!(noted(""));
        assert!(noted("\"c/y\""));
        assert!(!noted("\"c/x\""));
        assert!(!noted("\"./c\""));
    }

    /// Whether the member that is not here is noted, and whether the
    /// declarations are compared with the lockfile at the root, with these
    /// paths as submodules and as links.
    fn root_lock(workspace: &str, submodules: &[&str], links: &[&str]) -> (bool, bool) {
        use crate::facts::locks::{StartsReason, StartsState};
        let text = format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\
             [dependencies]\na = \"1\"\n{workspace}"
        );
        let lock = "version = 4\n\
            [[package]]\nname = \"a\"\nversion = \"1.2.0\"\n\
            source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
            [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"a\"]\n";
        let snapshot = SnapshotId {
            repo_id: "h/r".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".repeat(40),
        };
        let gitlinks: Vec<crate::parser::Gitlink> = submodules
            .iter()
            .map(|path| crate::parser::Gitlink {
                path: path.to_string(),
                is_text: true,
                commit: "c".repeat(40),
            })
            .collect();
        let links: Vec<String> = links.iter().map(|l| l.to_string()).collect();
        let out = GoCargoParser.parse(&ParseInput {
            snapshot: &snapshot,
            files: &[file("Cargo.toml", &text), file("Cargo.lock", lock)],
            unread: &[],
            gitlinks: &gitlinks,
            symlinks: &links,
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        let gone = crate::model::not_in_full::MEMBER;
        let noted = out.diagnostics.iter().any(|d| d.message == gone);
        let state = out.locks[0].modules[0].state;
        let doubt = StartsState::Partial(StartsReason::DeclarationNotCompared);
        (noted, state != doubt)
    }

    /// Cargo reads the manifest of a member where the submodule is checked
    /// out; it is not in the tree.
    #[test]
    fn a_submodule_that_can_be_a_member_leaves_the_lockfile_in_doubt() {
        let (compared, doubt) = ((false, true), (true, false));
        let members = "[workspace]\nmembers = [\"m/*\"]\n";
        assert_eq!(root_lock(members, &[], &[]), compared);
        assert_eq!(root_lock(members, &["m/sub"], &[]), doubt);
        assert_eq!(root_lock(members, &["m"], &[]), doubt);
        assert_eq!(root_lock(members, &["vendor/sub"], &[]), compared);
        let exclude = format!("{members}exclude = [\"m/sub\"]\n");
        assert_eq!(root_lock(&exclude, &["m/sub"], &[]), compared);
        let named = "[workspace]\nmembers = [\"m/sub/x\"]\n";
        assert_eq!(root_lock(named, &["m/sub"], &[]), doubt);
    }

    /// Cargo reads the configuration in a `.cargo` that is a link or a
    /// submodule. What it says is not known here.
    #[test]
    fn a_configuration_folder_that_is_not_followed_is_not_taken_for_read() {
        let compared = |submodules: &[&str], links: &[&str]| root_lock("", submodules, links).1;
        assert!(compared(&[], &[]));
        assert!(!compared(&[], &[".cargo"]));
        assert!(!compared(&[".cargo"], &[]));
        // Cargo looks beside the lockfile and above it, not below.
        assert!(compared(&["x/.cargo"], &["y/.cargo"]));
        assert!(compared(&[], &["x.cargo", ".cargo2"]));
    }
}
