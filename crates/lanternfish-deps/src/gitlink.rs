//! Git submodule (`gitlink`) edges: the root `.gitmodules` paired with the
//! tree's gitlink entries (mode `160000`). Design: `docs/design/depgraph.md`
//! §4.5; edge kind `gitlink` (decision D19, amended).
//!
//! An edge exists only where both sides agree: a `.gitmodules` section whose
//! `path` names a gitlink of the pinned tree. The edge records the submodule
//! path (the module's `path`), the URL as written (`raw_name`), the URL
//! normalised to a canonical clone URL (the coordinate) and the pinned
//! commit (`locked_version`). Everything one-sided (a section with no
//! gitlink, a gitlink with no section, a section with no `url`) is an
//! [`DiagCode::UnpairedGitlink`] diagnostic, never an edge.
//!
//! Only the root `.gitmodules` counts: git never reads one in a
//! subdirectory (those are test data or vendored copies). The file is read
//! as git-config text by a small, bounded tokenizer; nothing is evaluated
//! and `include` directives are not followed. A file git would reject
//! (a syntax error) yields no edges and a [`DiagCode::ParseError`].
//!
//! URLs are normalised without network access ([`resolve_url`]): scheme,
//! userinfo, port, a trailing `/` and `.git` are dropped, the host is
//! lowercased, `git@host:path` becomes `host/path`, and a relative URL
//! (`./x`, `../x`) is resolved against the superproject's clone URL the way
//! git does (each `../` strips one component of that URL). A URL that does
//! not normalise to a remote repo (a local path, a relative URL that climbs
//! above the host) is kept as an edge with an `Unresolved` reason, which
//! phase 2 turns into `external` with that reason.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    BuildSystem, Coordinate, DepSource, Dependency, DiagCode, Diagnostic, Ecosystem, Module,
    ModuleIdx, ModuleRole, Provenance, Resolution, Scope, Severity, canonical_git_url,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, Gitlink, ParseInput, ParseOutput, ParserGroup,
    SourceFile, classify_role,
};

/// `res_reason` of an external submodule edge whose URL is no corpus
/// repo's clone URL. A cross-repo edge to a repo the caller cannot see is
/// shown with this same reason, so the two are indistinguishable (D18).
pub const NO_CORPUS_REPO: &str = "no visible corpus repo has this clone URL";

/// `res_reason` of a submodule edge whose URL is the superproject's own.
pub const SELF_URL: &str = "the superproject's own clone URL";

/// The only `.gitmodules` git reads.
pub const GITMODULES: &str = ".gitmodules";

/// `.gitmodules` + gitlink extractor.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitlinkParser;

impl EcosystemParser for GitlinkParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::Gitlink
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::GitSubmodule]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        paths
            .iter()
            .filter(|p| **p == GITMODULES)
            .map(|p| FileRequest {
                path: (*p).to_string(),
                kind: FileKind::Manifest,
            })
            .collect()
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let file = input.files.iter().find(|f| f.path == GITMODULES);
        let mut out = extract(
            file,
            input.gitlinks,
            input.superproject_url,
            input.limits.max_facts_per_file,
        );
        crate::published::annotate(input, &mut out);
        out
    }
}

/// One `key = value` of a section, with its 1-based line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Value {
    text: String,
    line: u32,
}

/// The `path` and `url` of one submodule name, merged across every
/// `[submodule "<name>"]` section that repeats it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entry {
    /// Line of the first section header naming it.
    header_line: u32,
    path: Option<Value>,
    url: Option<Value>,
    /// Keys given twice with different values (git warns and keeps the
    /// first; we keep no edge).
    conflicts: Vec<&'static str>,
}

/// A `.gitmodules` syntax error: git would refuse the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxError {
    line: u32,
    what: &'static str,
}

/// Parse git-config text into submodule entries, in first-seen order.
/// Sections other than `submodule` and keys other than `path` / `url` are
/// ignored. Bounded: one pass over the bytes, no recursion, no includes.
fn parse_config(text: &str) -> Result<Vec<(String, Entry)>, SyntaxError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, Entry> = HashMap::new();
    // The submodule name of the current section, or None for another section.
    let mut current: Option<String> = None;
    let mut in_section = false;
    let mut i = 0usize;
    while i < lines.len() {
        let lineno = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let mut rest = lines[i].trim_start_matches([' ', '\t', '\r']);
        i += 1;
        if rest.starts_with('[') {
            let (sect, sub, after) = parse_header(rest).ok_or(SyntaxError {
                line: lineno,
                what: "bad section header",
            })?;
            in_section = true;
            current = if sect.eq_ignore_ascii_case("submodule") {
                sub
            } else {
                None
            };
            if let Some(name) = &current {
                if !entries.contains_key(name) {
                    order.push(name.clone());
                    entries.insert(
                        name.clone(),
                        Entry {
                            header_line: lineno,
                            ..Entry::default()
                        },
                    );
                }
            }
            rest = after.trim_start_matches([' ', '\t', '\r']);
        }
        if rest.is_empty() || rest.starts_with(['#', ';']) {
            continue;
        }
        if !in_section {
            return Err(SyntaxError {
                line: lineno,
                what: "key outside a section",
            });
        }
        let key_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
            .count();
        let key = &rest[..key_len];
        if key.is_empty() || !key.as_bytes()[0].is_ascii_alphabetic() {
            return Err(SyntaxError {
                line: lineno,
                what: "bad key",
            });
        }
        let after_key = rest[key_len..].trim_start_matches([' ', '\t']);
        let value = if let Some(v) = after_key.strip_prefix('=') {
            let (value, used) = parse_value(v, &lines[i..]).ok_or(SyntaxError {
                line: lineno,
                what: "bad value (unterminated quote or escape)",
            })?;
            i += used;
            Some(value)
        } else if after_key.is_empty()
            || after_key.trim_end_matches('\r').is_empty()
            || after_key.starts_with(['#', ';'])
        {
            None // a bare boolean key
        } else {
            return Err(SyntaxError {
                line: lineno,
                what: "bad key",
            });
        };
        let (Some(name), Some(value)) = (&current, value) else {
            continue;
        };
        let Some(e) = entries.get_mut(name) else {
            continue;
        };
        let slot = if key.eq_ignore_ascii_case("path") {
            Some((&mut e.path, "path"))
        } else if key.eq_ignore_ascii_case("url") {
            Some((&mut e.url, "url"))
        } else {
            None
        };
        if let Some((slot, k)) = slot {
            match slot {
                None => {
                    *slot = Some(Value {
                        text: value,
                        line: lineno,
                    })
                }
                Some(old) if old.text == value => {}
                Some(_) => {
                    if !e.conflicts.contains(&k) {
                        e.conflicts.push(k);
                    }
                }
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|n| entries.remove(&n).map(|e| (n, e)))
        .collect())
}

/// `[section]`, `[section "sub"]` or the old `[section.sub]`: returns the
/// section name, the subsection (if any) and the rest of the line.
fn parse_header(s: &str) -> Option<(String, Option<String>, &str)> {
    let body = s.strip_prefix('[')?;
    let name_len = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        .count();
    let name = &body[..name_len];
    let mut rest = &body[name_len..];
    if name.is_empty() {
        return None;
    }
    if let Some(r) = rest.strip_prefix(']') {
        // `[section.sub]`: the subsection is lowercased by git.
        return Some(match name.split_once('.') {
            Some((sect, sub)) if !sub.is_empty() => {
                (sect.to_string(), Some(sub.to_ascii_lowercase()), r)
            }
            _ => (name.to_string(), None, r),
        });
    }
    if name.contains('.') {
        return None;
    }
    rest = rest.trim_start_matches([' ', '\t']);
    let mut chars = rest.strip_prefix('"')?.char_indices();
    let mut sub = String::new();
    loop {
        let (idx, c) = chars.next()?;
        match c {
            '"' => {
                let tail = &rest[1 + idx + 1..];
                let tail = tail.strip_prefix(']')?;
                return Some((name.to_string(), Some(sub), tail));
            }
            '\\' => {
                let (_, e) = chars.next()?;
                sub.push(e);
            }
            '\n' | '\r' => return None,
            c => sub.push(c),
        }
    }
}

/// A git-config value after `=`: quotes, escapes, comments, whitespace
/// folding, and `\` line continuations into `more`. Returns the value and
/// how many continuation lines it used.
fn parse_value(first: &str, more: &[&str]) -> Option<(String, usize)> {
    const MAX_CONTINUATIONS: usize = 64;
    let mut out = String::new();
    let mut quoted = false;
    let mut pending_space = false;
    let mut used = 0usize;
    let mut line = first.trim_end_matches('\r');
    'lines: loop {
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' if !quoted => {
                    pending_space = !out.is_empty();
                    continue;
                }
                '#' | ';' if !quoted => break 'lines,
                _ => {}
            }
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            match c {
                '"' => quoted = !quoted,
                '\\' => match chars.next() {
                    None => {
                        // Continuation: the value goes on on the next line.
                        if used >= MAX_CONTINUATIONS {
                            return None;
                        }
                        line = more.get(used)?.trim_end_matches('\r');
                        used += 1;
                        continue 'lines;
                    }
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\u{8}'),
                    Some(e @ ('"' | '\\')) => out.push(e),
                    Some(_) => return None,
                },
                c => out.push(c),
            }
        }
        break;
    }
    if quoted {
        return None;
    }
    Some((out, used))
}

/// Resolve a `.gitmodules` URL to a canonical clone URL
/// ([`canonical_git_url`]), relative URLs against `base` (the
/// superproject's clone URL). `Err` says why it names no remote repo.
pub fn resolve_url(raw: &str, base: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("empty submodule URL".into());
    }
    if url.starts_with("./") || url.starts_with("../") {
        return resolve_relative(url, base.trim());
    }
    remote(url)
}

/// The canonical form of an absolute URL, or why it is not a remote repo.
fn remote(url: &str) -> Result<String, String> {
    let local = || Err(format!("local path URL {url:?}: not a remote repo"));
    if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") || rest.starts_with('/') || rest.is_empty() {
            return local();
        }
    } else {
        // scp-like `[user@]host:path`: a `:` before any `/`.
        let scp = url.find(':').is_some_and(|c| !url[..c].contains('/'));
        if !scp {
            return local();
        }
    }
    let canon = canonical_git_url(url);
    match canon.split_once('/') {
        Some((host, path)) if !host.is_empty() && !path.is_empty() => Ok(canon),
        _ => Err(format!("URL {url:?} names a host but no repo")),
    }
}

/// git's relative submodule URL rule: each leading `../` strips one
/// component off the superproject URL (as written: `rpcs3.git` is one
/// component), `./` strips none, and the rest is appended.
fn resolve_relative(url: &str, base: &str) -> Result<String, String> {
    if base.is_empty() {
        return Err(format!(
            "relative URL {url:?} and no superproject URL to resolve it against"
        ));
    }
    // Split the base into its authority and its path components; `sep`
    // joins them back (`/` for a URL, `:` for scp-like `host:path`).
    let (authority, sep, path) = if let Some(i) = base.find("://") {
        let after = &base[i + 3..];
        match after.find('/') {
            Some(j) => (&base[..i + 3 + j], '/', &after[j + 1..]),
            None => (base, '/', ""),
        }
    } else {
        match base.find(':') {
            Some(c) if !base[..c].contains('/') => (&base[..c], ':', &base[c + 1..]),
            _ => {
                return Err(format!(
                    "relative URL {url:?} against local superproject URL {base:?}"
                ));
            }
        }
    };
    let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut rest = url;
    loop {
        if let Some(r) = rest.strip_prefix("../") {
            if segs.pop().is_none() {
                return Err(format!(
                    "relative URL {url:?} climbs above the host of {base:?}"
                ));
            }
            rest = r;
        } else if let Some(r) = rest.strip_prefix("./") {
            rest = r;
        } else {
            break;
        }
    }
    let rest = rest.trim_start_matches('/');
    if rest.is_empty() || rest.split('/').any(|s| s == "..") {
        return Err(format!("relative URL {url:?} names no repo"));
    }
    let mut tail: Vec<&str> = segs;
    tail.push(rest);
    remote(&format!("{authority}{sep}{}", tail.join("/")))
}

/// The role of a submodule checkout at `path`. A submodule is by
/// definition a pinned copy of another repo, so the `vendor/` /
/// `third_party/` rule (copies never publish) does not demote it: those
/// are the normal homes of a gitlink, and the edge is the point. Fixture,
/// example and build-logic paths keep their role, so test-data submodules
/// stay out of default queries.
pub fn submodule_role(path: &str) -> ModuleRole {
    match classify_role(&format!("{path}/{GITMODULES}")) {
        ModuleRole::Vendored => ModuleRole::Primary,
        r => r,
    }
}

/// Why git itself would not use a submodule name or URL, if it would not
/// (git's `check_submodule_name` / `check_submodule_url`).
fn git_rejects(name: &str, url: &str) -> Option<&'static str> {
    if name.is_empty() || name.split(['/', '\\']).any(|s| s == "..") {
        return Some("submodule name git refuses (empty or a `..` component)");
    }
    if url.trim_start().starts_with('-') {
        return Some("submodule URL git refuses (looks like a command-line option)");
    }
    if url.contains(['\n', '\r']) {
        return Some("submodule URL git refuses (contains a newline)");
    }
    None
}

fn unpaired(out: &mut ParseOutput, provenance: Provenance, severity: Severity, message: String) {
    out.diagnostics.push(Diagnostic {
        provenance,
        severity,
        code: DiagCode::UnpairedGitlink,
        message,
    });
}

/// Pair the root `.gitmodules` (if any) with the snapshot's gitlinks.
fn extract(
    file: Option<&SourceFile>,
    gitlinks: &[Gitlink],
    base: &str,
    max_facts: usize,
) -> ParseOutput {
    let mut out = ParseOutput::default();
    // A path that is not UTF-8 is known in part only ([`crate::parser::gitlinks`]),
    // so nothing pairs with it.
    let by_path: BTreeMap<&str, &str> = gitlinks
        .iter()
        .filter(|g| g.is_text)
        .map(|g| (g.path.as_str(), g.commit.as_str()))
        .collect();
    let orphans = |out: &mut ParseOutput, used: &dyn Fn(&str) -> bool| {
        for g in gitlinks.iter().filter(|g| !(g.is_text && used(&g.path))) {
            unpaired(
                out,
                Provenance {
                    path: g.path.clone(),
                    line: None,
                    blob_oid: g.commit.clone(),
                },
                Severity::Warn,
                format!(
                    "gitlink {} has no {GITMODULES} entry with that path; no edge",
                    g.path
                ),
            );
        }
    };
    let Some(file) = file else {
        orphans(&mut out, &|_| false);
        return out;
    };
    let Ok(text) = std::str::from_utf8(&file.bytes) else {
        out.diagnostics.push(Diagnostic {
            provenance: file.at(None),
            severity: Severity::Warn,
            code: DiagCode::NotUtf8,
            message: format!("{GITMODULES} is not UTF-8; no submodule edges"),
        });
        orphans(&mut out, &|_| false);
        return out;
    };
    let entries = match parse_config(text) {
        Ok(e) => e,
        Err(e) => {
            out.diagnostics.push(Diagnostic {
                provenance: file.at(Some(e.line)),
                severity: Severity::Warn,
                code: DiagCode::ParseError,
                message: format!(
                    "{}: git rejects this {GITMODULES}; no submodule edges",
                    e.what
                ),
            });
            orphans(&mut out, &|_| false);
            return out;
        }
    };

    // Which name claims each path (git looks a submodule up by its path).
    let mut claims: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, (_, e)) in entries.iter().enumerate() {
        if let Some(p) = &e.path {
            claims.entry(p.text.as_str()).or_default().push(i);
        }
    }
    let mut paired: HashSet<&str> = HashSet::new();
    let mut facts = 0usize;
    for (i, (name, e)) in entries.iter().enumerate() {
        let at_header = file.at(Some(e.header_line));
        let Some(path) = &e.path else {
            unpaired(
                &mut out,
                at_header,
                Severity::Info,
                format!("submodule {name:?} has no path; no edge"),
            );
            continue;
        };
        let Some(commit) = by_path.get(path.text.as_str()) else {
            unpaired(
                &mut out,
                file.at(Some(path.line)),
                Severity::Info,
                format!(
                    "submodule {name:?}: the tree has no gitlink at {:?}; no edge",
                    path.text
                ),
            );
            continue;
        };
        paired.insert(path.text.as_str());
        if !e.conflicts.is_empty() {
            unpaired(
                &mut out,
                at_header,
                Severity::Warn,
                format!(
                    "submodule {name:?} gives {} twice with different values; no edge",
                    e.conflicts.join(" and ")
                ),
            );
            continue;
        }
        if claims.get(path.text.as_str()).is_some_and(|c| c.len() > 1) {
            let first = claims[path.text.as_str()][0];
            if first == i {
                unpaired(
                    &mut out,
                    file.at(Some(path.line)),
                    Severity::Warn,
                    format!(
                        "{} submodule sections claim path {:?}; no edge",
                        claims[path.text.as_str()].len(),
                        path.text
                    ),
                );
            }
            continue;
        }
        let Some(url) = &e.url else {
            unpaired(
                &mut out,
                at_header,
                Severity::Warn,
                format!("submodule {name:?} has no url; no edge"),
            );
            continue;
        };
        if let Some(why) = git_rejects(name, &url.text) {
            unpaired(
                &mut out,
                file.at(Some(url.line)),
                Severity::Warn,
                format!("{why}: {name:?}; no edge"),
            );
            continue;
        }
        if facts + 2 > max_facts {
            out.diagnostics.push(Diagnostic {
                provenance: file.at(None),
                severity: Severity::Warn,
                code: DiagCode::CountCap,
                message: format!("more than {max_facts} facts in {GITMODULES}"),
            });
            return out;
        }
        facts += 2;
        let (coordinate, target) = match resolve_url(&url.text, base) {
            Ok(canon) => (
                Coordinate {
                    ecosystem: Ecosystem::GitSubmodule,
                    name: canon,
                },
                Resolution::Pending,
            ),
            Err(reason) => (
                Coordinate {
                    ecosystem: Ecosystem::GitSubmodule,
                    name: url.text.trim().to_string(),
                },
                Resolution::Unresolved { reason },
            ),
        };
        let module = ModuleIdx(u32::try_from(out.modules.len()).unwrap_or(u32::MAX));
        out.modules.push(Module {
            ecosystem: Ecosystem::GitSubmodule,
            build_system: BuildSystem::Git,
            path: path.text.clone(),
            manifest_path: GITMODULES.to_string(),
            name: Some(name.clone()),
            role: submodule_role(&path.text),
            parent: None,
            provenance: at_header,
        });
        out.dependencies.push(Dependency {
            use_unknown: false,
            published: None,
            module,
            coordinate,
            raw_name: url.text.clone(),
            constraint: None,
            locked_version: Some((*commit).to_string()),
            scope: Scope::Compile,
            source: DepSource::Gitlink,
            target,
            provenance: file.at(Some(url.line)),
        });
    }
    orphans(&mut out, &|p| paired.contains(&p));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotId;
    use crate::parser::Limits;

    const C1: &str = "1111111111111111111111111111111111111111";
    const C2: &str = "2222222222222222222222222222222222222222";

    fn links(spec: &[(&str, &str)]) -> Vec<Gitlink> {
        spec.iter()
            .map(|(p, c)| Gitlink {
                path: (*p).into(),
                is_text: true,
                commit: (*c).into(),
            })
            .collect()
    }

    fn run(text: Option<&str>, gitlinks: &[Gitlink], base: &str) -> ParseOutput {
        let snap = SnapshotId {
            repo_id: "github.com/o/super".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".into(),
        };
        let files: Vec<SourceFile> = text
            .map(|t| SourceFile {
                path: GITMODULES.into(),
                blob_oid: "b".into(),
                kind: FileKind::Manifest,
                bytes: t.as_bytes().to_vec(),
            })
            .into_iter()
            .collect();
        GitlinkParser.parse(&ParseInput {
            snapshot: &snap,
            files: &files,
            unread: &[],
            gitlinks,
            symlinks: &[],
            superproject_url: base,
            limits: &Limits::DEFAULT,
        })
    }

    const BASE: &str = "https://github.com/RPCS3/rpcs3.git";

    #[test]
    fn detects_only_the_root_gitmodules() {
        let got = GitlinkParser.detect(&[".gitmodules", "vendor/x/.gitmodules", "a.gitmodules"]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, ".gitmodules");
    }

    #[test]
    fn pairs_sections_with_gitlinks_by_path() {
        // leveldb's shape, plus KeyDB's declared-but-absent depot_tools.
        let text = "[submodule \"third_party/googletest\"]\n\
                    \tpath = third_party/googletest\n\
                    \turl = https://github.com/google/googletest.git\n\
                    [submodule \"third_party/benchmark\"]\n\
                    \tpath = third_party/benchmark\n\
                    \turl = https://github.com/google/benchmark\n\
                    [submodule \"deps/depot_tools\"]\n\
                    \tpath = deps/depot_tools\n\
                    \turl = https://chromium.googlesource.com/chromium/tools/depot_tools.git\n";
        let out = run(
            Some(text),
            &links(&[
                ("third_party/benchmark", C2),
                ("third_party/googletest", C1),
            ]),
            BASE,
        );
        assert_eq!(out.dependencies.len(), 2);
        let d = &out.dependencies[0];
        assert_eq!(d.coordinate.ecosystem, Ecosystem::GitSubmodule);
        assert_eq!(d.coordinate.name, "github.com/google/googletest");
        assert_eq!(d.raw_name, "https://github.com/google/googletest.git");
        assert_eq!(d.locked_version.as_deref(), Some(C1));
        assert_eq!(d.scope, Scope::Compile);
        assert_eq!(d.source, DepSource::Gitlink);
        assert!(!d.source.is_pin());
        assert_eq!(d.target, Resolution::Pending);
        assert_eq!(d.provenance.line, Some(3));
        let m = &out.modules[d.module.0 as usize];
        assert_eq!(m.path, "third_party/googletest");
        assert_eq!(m.manifest_path, ".gitmodules");
        assert_eq!(m.name.as_deref(), Some("third_party/googletest"));
        assert_eq!(m.role, ModuleRole::Primary, "third_party is not demoted");
        assert_eq!(m.provenance.line, Some(1));
        assert_eq!(out.dependencies[1].locked_version.as_deref(), Some(C2));
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, DiagCode::UnpairedGitlink);
        assert_eq!(out.diagnostics[0].provenance.line, Some(8));
        assert!(out.diagnostics[0].message.contains("depot_tools"));
    }

    #[test]
    fn joins_on_the_path_key_not_the_section_name() {
        let text = "[submodule \"3rdparty/curl\"]\n\tpath = 3rdparty/curl/curl\n\
                    \turl = ../../curl/curl.git\n\tignore = dirty\n";
        let out = run(Some(text), &links(&[("3rdparty/curl/curl", C1)]), BASE);
        assert_eq!(out.dependencies.len(), 1);
        assert_eq!(out.dependencies[0].coordinate.name, "github.com/curl/curl");
        assert_eq!(out.modules[0].path, "3rdparty/curl/curl");
        assert_eq!(out.modules[0].name.as_deref(), Some("3rdparty/curl"));
        // A gitlink at the section name's path is not the same submodule.
        let out = run(Some(text), &links(&[("3rdparty/curl", C1)]), BASE);
        assert!(out.dependencies.is_empty());
        assert_eq!(out.diagnostics.len(), 2, "{:?}", out.diagnostics);
    }

    /// Of a path that is not UTF-8 only a part is known, so no section is
    /// about it, not even one that is written the same.
    #[test]
    fn a_path_that_is_not_text_pairs_with_nothing() {
        let text = "[submodule \"x\"]\n\tpath = x\u{FFFD}\n\turl = https://h/o/x\n";
        let real = links(&[("x\u{FFFD}", C1)]);
        let part = vec![Gitlink {
            is_text: false,
            commit: C2.into(),
            ..real[0].clone()
        }];
        let about = |out: &ParseOutput| -> Vec<(String, String)> {
            let of = out.diagnostics.iter().map(|d| &d.provenance);
            of.map(|p| (p.path.clone(), p.blob_oid.clone())).collect()
        };
        let noted = ("x\u{FFFD}".to_string(), C2.to_string());
        let out = run(Some(text), &part, BASE);
        assert!(out.dependencies.is_empty() && out.modules.is_empty());
        assert_eq!(
            about(&out),
            [(GITMODULES.into(), "b".into()), noted.clone()]
        );

        // A U+FFFD that is in the path itself is text like any other.
        let out = run(Some(text), &real, BASE);
        assert_eq!(out.dependencies[0].locked_version.as_deref(), Some(C1));
        assert_eq!(about(&out), []);

        // Both in one tree: each is what it is.
        for both in [[&real[..], &part].concat(), [&part[..], &real].concat()] {
            let out = run(Some(text), &both, BASE);
            assert_eq!(out.dependencies.len(), 1);
            assert_eq!(out.dependencies[0].locked_version.as_deref(), Some(C1));
            assert_eq!(about(&out), std::slice::from_ref(&noted));
        }
    }

    #[test]
    fn one_sided_entries_are_diagnostics_not_edges() {
        // A gitlink with no .gitmodules at all, and a 0-byte .gitmodules.
        for text in [None, Some("")] {
            let out = run(text, &links(&[("ext/lib", C1)]), BASE);
            assert!(out.dependencies.is_empty());
            assert_eq!(out.diagnostics.len(), 1);
            assert_eq!(out.diagnostics[0].code, DiagCode::UnpairedGitlink);
            assert_eq!(out.diagnostics[0].provenance.path, "ext/lib");
        }
        // No url, no path.
        let out = run(
            Some("[submodule \"a\"]\n\tpath = a\n[submodule \"b\"]\n\turl = https://h/x/b\n"),
            &links(&[("a", C1)]),
            BASE,
        );
        assert!(out.dependencies.is_empty());
        assert_eq!(out.diagnostics.len(), 2);
        // Nothing at all: no output.
        assert_eq!(run(None, &[], BASE), ParseOutput::default());
    }

    #[test]
    fn conflicting_or_rejected_entries_make_no_edge() {
        let two_urls = "[submodule \"a\"]\n\tpath = a\n\turl = https://h/x/a\n\
                        [submodule \"a\"]\n\turl = https://h/y/a\n";
        let out = run(Some(two_urls), &links(&[("a", C1)]), BASE);
        assert!(out.dependencies.is_empty());
        assert!(out.diagnostics[0].message.contains("url twice"));
        // A repeated identical value is fine.
        let same = "[submodule \"a\"]\n\tpath = a\n\turl = https://h/x/a\n\
                    [submodule \"a\"]\n\turl = https://h/x/a\n";
        assert_eq!(
            run(Some(same), &links(&[("a", C1)]), BASE)
                .dependencies
                .len(),
            1
        );
        let shared_path = "[submodule \"a\"]\n\tpath = p\n\turl = https://h/x/a\n\
                           [submodule \"b\"]\n\tpath = p\n\turl = https://h/x/b\n";
        let out = run(Some(shared_path), &links(&[("p", C1)]), BASE);
        assert!(out.dependencies.is_empty());
        assert_eq!(out.diagnostics.len(), 1);
        for (name, url) in [("a", "-oProxyCommand=x"), ("../../x", "https://h/x/a")] {
            let t = format!("[submodule \"{name}\"]\n\tpath = a\n\turl = {url}\n");
            let out = run(Some(&t), &links(&[("a", C1)]), BASE);
            assert!(out.dependencies.is_empty(), "{t}");
            assert!(out.diagnostics[0].message.contains("git refuses"), "{t}");
        }
    }

    #[test]
    fn reads_git_config_syntax() {
        let text = "\u{feff}# comment\n; another\n[core]\n\tbare = false\n\
                    [Submodule \"q \\\"x\\\"\"] ; trailing comment\n\
                    \tPATH = \"sub dir\" # comment\n\
                    \tURL=git@GitHub.com:o/q.git\n\tshallow\n\
                    [submodule.old]\n\tpath = old\n\turl = https://h/o/\\\nold.git\n";
        let out = run(Some(text), &links(&[("sub dir", C1), ("old", C2)]), BASE);
        assert_eq!(out.dependencies.len(), 2, "{:?}", out.diagnostics);
        assert_eq!(out.modules[0].name.as_deref(), Some("q \"x\""));
        assert_eq!(out.modules[0].provenance.line, Some(5));
        assert_eq!(out.dependencies[0].coordinate.name, "github.com/o/q");
        assert_eq!(out.dependencies[0].raw_name, "git@GitHub.com:o/q.git");
        assert_eq!(out.dependencies[0].provenance.line, Some(7));
        assert_eq!(out.dependencies[1].coordinate.name, "h/o/old");
        assert_eq!(out.dependencies[1].provenance.line, Some(11));
    }

    #[test]
    fn a_file_git_rejects_yields_no_edges() {
        for text in [
            "[submodule \"a\"\n\tpath = a\n\turl = https://h/x/a\n",
            "path = a\n",
            "[submodule \"a\"]\n\tpath = \"a\n\turl = https://h/x/a\n",
            "[submodule \"a\"]\n\t9path = a\n",
            "[submodule \"a\"]\n\tpath = a\\q\n",
        ] {
            let out = run(Some(text), &links(&[("a", C1)]), BASE);
            assert!(out.dependencies.is_empty(), "{text}");
            assert_eq!(out.diagnostics[0].code, DiagCode::ParseError, "{text}");
            assert_eq!(out.diagnostics[1].code, DiagCode::UnpairedGitlink, "{text}");
        }
    }

    #[test]
    fn resolves_urls_without_network() {
        let ok = |u: &str, base: &str, want: &str| {
            assert_eq!(resolve_url(u, base).as_deref(), Ok(want), "{u} vs {base}");
        };
        let b = "https://github.com/RPCS3/rpcs3.git";
        ok(
            "https://github.com/google/googletest.git",
            b,
            "github.com/google/googletest",
        );
        ok(
            "git@github.com:google/googletest.git",
            b,
            "github.com/google/googletest",
        );
        ok(
            "ssh://git@github.com:22/google/googletest/",
            b,
            "github.com/google/googletest",
        );
        ok(
            "git://GitHub.com/google/googletest",
            b,
            "github.com/google/googletest",
        );
        ok("../../curl/curl.git", b, "github.com/curl/curl");
        ok("../ffmpeg-core.git", b, "github.com/RPCS3/ffmpeg-core");
        ok("./sub.git", b, "github.com/RPCS3/rpcs3.git/sub");
        ok("../../x/y", "git@gitlab.com:grp/proj.git", "gitlab.com/x/y");
        ok(
            "../sib",
            "https://codeberg.org/dnkl/foot/",
            "codeberg.org/dnkl/sib",
        );
        let err = |u: &str, base: &str| {
            assert!(
                resolve_url(u, base).is_err(),
                "{u} vs {base} should not resolve"
            );
        };
        err("../../../x.git", b);
        err("../x", "");
        err("../x", "/srv/git/super.git");
        err("../../..", b);
        err("/srv/git/lib.git", b);
        err("file:///srv/git/lib.git", b);
        err("lib", b);
        err("https://github.com", b);
        err("   ", b);
    }

    #[test]
    fn unresolvable_urls_keep_the_edge_with_a_reason() {
        let text = "[submodule \"a\"]\n\tpath = a\n\turl = ../../../a.git\n\
                    [submodule \"b\"]\n\tpath = b\n\turl = /srv/b\n";
        let out = run(Some(text), &links(&[("a", C1), ("b", C2)]), BASE);
        assert_eq!(out.dependencies.len(), 2);
        for d in &out.dependencies {
            assert!(
                matches!(&d.target, Resolution::Unresolved { reason } if !reason.is_empty()),
                "{d:?}"
            );
        }
        assert_eq!(out.dependencies[0].coordinate.name, "../../../a.git");
    }

    #[test]
    fn test_data_submodules_keep_their_role() {
        assert_eq!(
            submodule_role("third_party/googletest"),
            ModuleRole::Primary
        );
        assert_eq!(submodule_role("vendor/lib"), ModuleRole::Primary);
        assert_eq!(submodule_role("deps/rocksdb"), ModuleRole::Primary);
        assert_eq!(
            submodule_role("okhttp-hpacktests/src/test/resources/hpack-test-case"),
            ModuleRole::Fixture
        );
        assert_eq!(submodule_role("docs/themes/x"), ModuleRole::Example);
    }

    #[test]
    fn hostile_inputs_yield_diagnostics_not_panics() {
        let seed = "[submodule \"a\"]\n\tpath = a\n\turl = \"../../o/a.git\" ; c\n\
                    [submodule.b]\n\tpath = b\\\n\turl = git@h:o/b\n";
        let gl = links(&[("a", C1), ("b", C2)]);
        let bytes = seed.as_bytes();
        // Every truncation, and every single-byte substitution from a set of
        // syntax-significant bytes.
        for n in 0..=bytes.len() {
            let _ = run(std::str::from_utf8(&bytes[..n]).ok(), &gl, BASE);
        }
        for i in 0..bytes.len() {
            for b in [
                b'"', b'\\', b'[', b']', b'=', b'#', b'\n', b'.', b'/', b' ', 0u8,
            ] {
                let mut m = bytes.to_vec();
                m[i] = b;
                if let Ok(t) = std::str::from_utf8(&m) {
                    let _ = run(Some(t), &gl, BASE);
                }
            }
        }
        // Long continuations and many sections stay bounded.
        let long = format!("[submodule \"a\"]\n\turl = x{}\n", "\\\n".repeat(10_000));
        let out = run(Some(&long), &gl, BASE);
        assert!(out.dependencies.is_empty());
        let many: String = (0..5000)
            .map(|i| format!("[submodule \"s{i}\"]\n\tpath = s{i}\n\turl = https://h/o/s{i}\n"))
            .collect();
        let out = run(Some(&many), &[], BASE);
        assert_eq!(out.diagnostics.len(), 5000);
        let mut f = SourceFile {
            path: GITMODULES.into(),
            blob_oid: "b".into(),
            kind: FileKind::Manifest,
            bytes: b"[submodule \"a\"]\n\xff\xfe".to_vec(),
        };
        let out = extract(Some(&f), &gl, BASE, 100);
        assert_eq!(out.diagnostics[0].code, DiagCode::NotUtf8);
        f.bytes = many.into_bytes();
        let gl: Vec<Gitlink> = (0..5000)
            .map(|i| Gitlink {
                path: format!("s{i}"),
                is_text: true,
                commit: C1.into(),
            })
            .collect();
        let out = extract(Some(&f), &gl, BASE, 10);
        assert_eq!(out.dependencies.len(), 5);
        assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::CountCap));
    }
}
