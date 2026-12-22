//! From rg's flags to `search_code` requests (design §4), the paging loop
//! (§4.4), completeness and the exit code (§6).

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::auth::{self, Source};
use crate::cli::Cli;
use crate::escape::{Escaper, Mode as EscMode};
use crate::filter::PathFilter;
use crate::output::{JsonForm, Printer, RowKind};
use crate::transport::Transport;
use crate::whoami;
use crate::{EXIT_ERROR, EXIT_INCOMPLETE, EXIT_MATCH, EXIT_NO_MATCH, Sys, say};

/// The server's most context lines per side (`search_code::MAX_CONTEXT`).
const MAX_CONTEXT: usize = 5;
/// `-q` with a client-side filter, or `--files`: rows per page.
const QUIET_FILTERED_K: u64 = 100;
/// The glob tool's row limit (`search_code::MAX_K`).
const GLOB_K: u64 = 10_000;
/// At most this many pages in one run (audit L3): a server that always
/// names a next page cannot keep the client paging forever. Reached with a
/// cursor left, the run stops as incomplete (exit 3).
pub const MAX_PAGES: usize = 100_000;
/// At most this many `429` retries.
const MAX_RETRIES: u32 = 3;
/// The server's longest repository id (`canon::MAX_REPO_LEN`).
pub const MAX_REPO_LEN: usize = 1024;
/// The most segments a repository id has in practice (R99, design
/// decision): `canon::repo_id` sets no bound, and the deepest ids the
/// adapters build are GitLab's, the host id (one segment, `HostId`) and a
/// `path_with_namespace` of at most 21 segments (lanternfish-scm
/// `hosts/gitlab/wire.rs` `valid_path`: top group, up to 19 subgroups,
/// the project). Gerrit project names and plain-git paths have no depth
/// bound; a split past this depth is a shortfall, not silently skipped.
pub const MAX_REPO_SEGMENTS: usize = 22;
/// The server's hint for an `owner/name` shorthand that names more than
/// one visible repository (`core::lookup_repo`; pinned by the server's
/// `ambiguous_shorthand_hint_is_pinned_for_lfrg` test).
const AMBIGUOUS_HINT: &str = "ambiguous shorthand";
/// Printed when positional paths gave no rows (R99): fixed text, no
/// server data.
const POSITIONAL_NOTE: &str =
    "note: positional paths are paths inside each repository; choose repositories with --repo";

/// What to ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Matches,
    Files,
    Count,
    RepoCounts,
    ListFiles,
}

/// A parsed command line, ready to run.
#[derive(Debug)]
pub(crate) struct Plan {
    pub mode: Mode,
    /// The request without `cursor`.
    pub base: Map<String, Value>,
    pub filter: PathFilter,
    pub quiet: bool,
    pub why: bool,
    pub no_footer: bool,
    pub tty: bool,
    pub printer: Printer,
    pub refs_desc: String,
    pub notes: Vec<String>,
    /// Leg B (R99): a positional `REPO/PATH` read as a repository scope,
    /// one request per (candidate, rest), in argv order.
    pub legs: Vec<RepoLeg>,
    /// Positionals with more segments than [`MAX_REPO_SEGMENTS`].
    pub capped: Vec<String>,
    /// Positional paths were given.
    pub positional: bool,
}

/// One leg B request.
#[derive(Debug)]
pub(crate) struct RepoLeg {
    /// The request without `cursor`; `snapshot` is leg A's when unset.
    pub base: Map<String, Value>,
    /// The positional as given.
    pub positional: String,
}

/// Would the server accept `s` as a repository id (`canon::repo_id`)?
/// The client never sends a candidate it refuses: one `invalid_repo` fails
/// the whole request. Kept equal to the server's rule by the
/// `repo_id_mirror` test.
pub fn repo_id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_REPO_LEN
        && !s.bytes().any(lanternfish_core::glob::is_ctl)
        && !s.chars().any(char::is_whitespace)
        && !s.contains('\\')
        && !s.starts_with('/')
        && !s.ends_with('/')
        && s.split('/').all(|seg| !matches!(seg, "" | "." | ".."))
}

/// An uppercase letter outside a one-character escape (the fallback for
/// patterns regex-syntax cannot parse).
fn has_upper(p: &str) -> bool {
    let mut esc = false;
    for c in p.chars() {
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' {
            esc = true;
            continue;
        }
        if c.is_uppercase() {
            return true;
        }
    }
    false
}

/// rg's smart case (grep-regex's AST analysis): insensitive when the
/// patterns have at least one literal character and no uppercase one.
/// Literals are plain characters, escapes that name one (`\x41`) and the
/// ends of class ranges; class names (`\p{Lu}`, `[[:upper:]]`), group
/// names and flags are not. Under `-F` every character is a literal. A
/// pattern regex-syntax cannot parse falls back to a plain scan (the
/// server refuses it anyway).
fn smart_insensitive(patterns: &[String], fixed: bool) -> bool {
    use regex_syntax::ast::{self, Ast, ClassSetItem, Visitor};
    #[derive(Default)]
    struct Seen {
        literal: bool,
        upper: bool,
    }
    impl Seen {
        fn see(&mut self, c: char) {
            self.literal = true;
            self.upper |= c.is_uppercase();
        }
    }
    impl Visitor for &mut Seen {
        type Output = ();
        type Err = ();
        fn finish(self) -> Result<(), ()> {
            Ok(())
        }
        fn visit_pre(&mut self, a: &Ast) -> Result<(), ()> {
            if let Ast::Literal(l) = a {
                self.see(l.c);
            }
            Ok(())
        }
        fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), ()> {
            match item {
                ClassSetItem::Literal(l) => self.see(l.c),
                ClassSetItem::Range(r) => {
                    self.see(r.start.c);
                    self.see(r.end.c);
                }
                _ => {}
            }
            Ok(())
        }
    }
    let mut seen = Seen::default();
    for p in patterns {
        if fixed {
            p.chars().for_each(|c| seen.see(c));
            continue;
        }
        match ast::parse::Parser::new().parse(p) {
            Ok(a) => {
                let _ = ast::visit(&a, &mut seen);
            }
            Err(_) => {
                seen.literal = true;
                seen.upper |= has_upper(p);
            }
        }
    }
    seen.literal && !seen.upper
}

/// Does simple case folding (rg's `-i`, regex-syntax's tables) take any
/// of the characters `a..=b` outside ASCII?
fn range_folds_past_ascii(a: char, b: char) -> bool {
    use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
    let mut c = ClassUnicode::new([ClassUnicodeRange::new(a, b)]);
    // No tables: assume the worst, so the note is shown.
    c.try_case_fold_simple().is_err() || c.ranges().iter().any(|r| !r.end().is_ascii())
}

/// Would rg's `-i` match a non-ASCII form of a literal character of the
/// patterns (audit M3)? Literals as for [`smart_insensitive`]: plain
/// characters, escapes naming one and class ranges (by their whole range);
/// under `-F` every character. A pattern regex-syntax cannot parse is read
/// character by character.
fn folds_past_ascii(patterns: &[String], fixed: bool) -> bool {
    use regex_syntax::ast::{self, Ast, ClassSetItem, Visitor};
    #[derive(Default)]
    struct Seen(bool);
    impl Visitor for &mut Seen {
        type Output = ();
        type Err = ();
        fn finish(self) -> Result<(), ()> {
            Ok(())
        }
        fn visit_pre(&mut self, a: &Ast) -> Result<(), ()> {
            if let Ast::Literal(l) = a {
                self.0 |= range_folds_past_ascii(l.c, l.c);
            }
            Ok(())
        }
        fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), ()> {
            match item {
                ClassSetItem::Literal(l) => self.0 |= range_folds_past_ascii(l.c, l.c),
                ClassSetItem::Range(r) if r.start.c <= r.end.c => {
                    self.0 |= range_folds_past_ascii(r.start.c, r.end.c);
                }
                _ => {}
            }
            Ok(())
        }
    }
    let by_char = |p: &str| p.chars().any(|c| range_folds_past_ascii(c, c));
    patterns.iter().any(|p| {
        if fixed {
            return by_char(p);
        }
        match ast::parse::Parser::new().parse(p) {
            Ok(a) => {
                let mut seen = Seen::default();
                let _ = ast::visit(&a, &mut seen);
                seen.0
            }
            Err(_) => by_char(p),
        }
    })
}

/// Escape regex metacharacters with the escapes RE2 and Rust both accept.
fn re_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A positional without leading `./` and trailing `/`; `None` for the
/// whole repository (`.`, `./`, empty).
fn normalized(p: &str) -> Option<&str> {
    let mut s = p;
    while let Some(r) = s.strip_prefix("./") {
        s = r;
    }
    let s = s.trim_end_matches('/');
    (!s.is_empty() && s != ".").then_some(s)
}

fn alternatives_glob(s: &str) -> String {
    format!("{{{s},{s}/**}}")
}

/// A positional `REPO/PATH` as (candidate repository, rest of the path)
/// pairs (R99, design §4.1b): every split after segment k for k = 1 up
/// to [`MAX_REPO_SEGMENTS`], the last with no rest. Only the command line
/// decides them. Candidates the server would refuse are left out; `true`
/// when a deeper split was not tried.
fn splits(p: &str) -> (Vec<(String, Option<String>)>, bool) {
    let Some(s) = normalized(p).filter(|s| s.contains('/')) else {
        return (Vec::new(), false);
    };
    let segs: Vec<&str> = s.split('/').collect();
    let out = (1..=segs.len().min(MAX_REPO_SEGMENTS))
        .map(|k| {
            let rest = (k < segs.len()).then(|| segs[k..].join("/"));
            (segs[..k].join("/"), rest)
        })
        .filter(|(repo, _)| repo_id_ok(repo))
        .collect();
    (out, segs.len() > MAX_REPO_SEGMENTS)
}

/// A positional path as `scope.path` alternatives: the path itself (a
/// file) and everything under it (a directory).
fn path_alternatives(p: &str) -> Result<Option<[String; 2]>, String> {
    let Some(s) = normalized(p) else {
        return Ok(None);
    };
    if s.starts_with('/')
        || s.split('/')
            .any(|seg| seg == ".." || seg == "." || seg.is_empty())
    {
        return Err(format!(
            "path `{p}`: give a path inside each repository (no leading /, no .. or empty segments)"
        ));
    }
    if s.contains(['*', '?', '[', ']', '{', '}', '\\']) {
        return Err(format!("path `{p}` has glob characters; use -g for globs"));
    }
    // Audit H1: `scope.path` joins alternatives with `,` and the server's
    // globs have no escape, so a comma would split the path in two and
    // silently narrow the search. Refused; -g filters on the client.
    if s.contains(',') {
        return Err(format!(
            "path `{p}` has a comma, which the server's path scope cannot carry; use -g '/{s}' for a file or -g '/{s}/**' for a directory (filtered on the client)"
        ));
    }
    Ok(Some([s.to_string(), format!("{s}/**")]))
}

impl Plan {
    pub fn new(cli: &Cli, tty: bool) -> Result<Plan, String> {
        let mut notes = Vec::new();
        if cli.raw && tty {
            return Err(
                "--raw writes control characters as they are; it is refused on a terminal".into(),
            );
        }
        if cli.hidden || cli.no_ignore || cli.unrestricted > 0 {
            notes.push(
                "note: --hidden, --no-ignore and -u have no effect; the server searches committed content under its own rules"
                    .to_string(),
            );
        }
        if cli.order == "rank" && cli.sort.as_deref() == Some("path") {
            return Err("--sort path and --order rank disagree; pick one".into());
        }
        let modes = [
            cli.files_with_matches,
            cli.count,
            cli.count_by_repo,
            cli.files,
        ];
        if modes.iter().filter(|m| **m).count() > 1 {
            return Err("pick one of -l, -c, --count-by-repo and --files".into());
        }
        let mode = if cli.files {
            Mode::ListFiles
        } else if cli.count_by_repo {
            Mode::RepoCounts
        } else if cli.count {
            Mode::Count
        } else if cli.files_with_matches {
            Mode::Files
        } else {
            Mode::Matches
        };
        let json = match cli.json.as_deref() {
            None => None,
            Some("envelope") => Some(JsonForm::Envelope),
            Some(_) => Some(JsonForm::Rg),
        };
        if json == Some(JsonForm::Rg) && mode != Mode::Matches {
            return Err("--json prints matches; it cannot be used with -l, -c, --count-by-repo or --files (use --json=envelope)".into());
        }

        // Patterns and positional paths.
        let mut args = cli.pattern_and_paths.clone();
        let patterns: Vec<String> = if cli.regexp.is_empty() {
            if mode == Mode::ListFiles {
                Vec::new()
            } else {
                if args.is_empty() {
                    return Err("no pattern given (lfrg PATTERN [PATH...], or -e PATTERN)".into());
                }
                vec![args.remove(0)]
            }
        } else {
            cli.regexp.clone()
        };
        if mode == Mode::ListFiles && !cli.regexp.is_empty() {
            return Err("--files takes no pattern".into());
        }
        let paths = args;
        if patterns.iter().any(String::is_empty) {
            return Err("an empty pattern matches every line; the server refuses it".into());
        }

        // Case.
        let case_sensitive = if cli.ignore_case {
            false
        } else if cli.smart_case {
            !smart_insensitive(&patterns, cli.fixed)
        } else {
            true
        };
        // D3: the server folds ASCII letters only. Noted when the pattern
        // is not ASCII, or (audit M3) holds a letter rg would also match
        // in a non-ASCII form (`s` and U+017F, `k` and U+212A). Not under
        // -q, which prints nothing.
        if !case_sensitive
            && !cli.quiet
            && (patterns.iter().any(|p| !p.is_ascii()) || folds_past_ascii(&patterns, cli.fixed))
        {
            notes.push("note: case-insensitive matching folds ASCII letters only (D3)".to_string());
        }

        // The query.
        let (query, regex) = if patterns.len() == 1 && !cli.word {
            if cli.fixed {
                (patterns[0].clone(), false)
            } else {
                (patterns[0].clone(), true)
            }
        } else if patterns.is_empty() {
            (String::new(), true)
        } else {
            let parts: Vec<String> = patterns
                .iter()
                .map(|p| {
                    let p = if cli.fixed { re_escape(p) } else { p.clone() };
                    format!("(?:{p})")
                })
                .collect();
            let core = parts.join("|");
            if cli.word {
                (format!(r"(?:^|\W)(?:{core})(?:\W|$)"), true)
            } else {
                (core, true)
            }
        };

        // Context.
        let after = cli.after.or(cli.context).unwrap_or(0);
        let before = cli.before.or(cli.context).unwrap_or(0);
        if after > MAX_CONTEXT || before > MAX_CONTEXT {
            return Err(format!(
                "at most {MAX_CONTEXT} lines of context per side (the server's limit)"
            ));
        }
        if (after > 0 || before > 0) && mode != Mode::Matches {
            return Err("context (-A, -B, -C) applies to matching lines only".into());
        }

        // Filters and scope.
        let filter = PathFilter::new(&cli.glob, &cli.types, &cli.types_not).map_err(|e| e.0)?;
        let mut alts = Vec::new();
        for p in &paths {
            if let Some(a) = path_alternatives(p)? {
                alts.extend(a);
            }
        }
        let scope_path = if !alts.is_empty() {
            Some(format!("{{{}}}", alts.join(",")))
        } else {
            filter.server_glob()
        };
        if mode == Mode::RepoCounts && !filter.is_empty() && filter.server_glob().is_none() {
            return Err("--count-by-repo has no per-file rows to filter: use only positive -g globs (or one -t), without positional paths".into());
        }
        if mode == Mode::RepoCounts && !alts.is_empty() && !filter.is_empty() {
            return Err("--count-by-repo cannot combine positional paths with -g or -t".into());
        }

        let mut refs: Vec<String> = cli.refs.clone();
        if cli.all_refs {
            refs.push("refs/**".to_string());
        }
        let refs_on = !refs.is_empty();
        let refs_desc = if cli.all_refs {
            "all refs".to_string()
        } else if refs_on {
            format!("refs {}", refs.join(", "))
        } else {
            "default branches".to_string()
        };

        let mut base = Map::new();
        if mode == Mode::ListFiles {
            base.insert(
                "pattern".into(),
                json!(scope_path.clone().unwrap_or_else(|| "**".into())),
            );
            base.insert("k".into(), json!(GLOB_K));
            if !cli.repo.is_empty() {
                base.insert("scope".into(), json!({"repos": cli.repo}));
            }
        } else {
            base.insert("query".into(), json!(query));
            base.insert("regex".into(), json!(regex));
            base.insert("case_sensitive".into(), json!(case_sensitive));
            let wire_mode = match (mode, cli.quiet) {
                (_, true) => "files",
                (Mode::Matches, _) => "matches",
                (Mode::RepoCounts, _) => "repo_counts",
                _ => "files",
            };
            base.insert("mode".into(), json!(wire_mode));
            if mode != Mode::RepoCounts {
                base.insert("order".into(), json!(cli.order));
            }
            let k = if cli.quiet {
                if filter.is_empty() {
                    json!(1)
                } else {
                    json!(QUIET_FILTERED_K)
                }
            } else {
                Value::Null
            };
            if mode != Mode::RepoCounts {
                base.insert("k".into(), k);
            }
            if wire_mode == "matches" {
                base.insert("spans".into(), json!(true));
                let ctx = after.max(before);
                if ctx > 0 {
                    base.insert("context".into(), json!(ctx));
                }
                if let Some(m) = cli.max_count {
                    if m == 0 {
                        return Err("-m 0 shows nothing; leave it out or use -c".into());
                    }
                    base.insert("lines_per_file".into(), json!(m));
                }
            }
            let mut scope = Map::new();
            if !cli.repo.is_empty() {
                scope.insert("repos".into(), json!(cli.repo));
            }
            if let Some(p) = &scope_path {
                scope.insert("path".into(), json!(p));
            }
            if !scope.is_empty() {
                base.insert("scope".into(), Value::Object(scope));
            }
        }
        if refs_on {
            base.insert("refs".into(), json!(refs));
        }
        if let Some(s) = &cli.snapshot {
            base.insert("snapshot".into(), json!(s));
        }

        // Leg B (R99): each positional `REPO/PATH` also as a repository
        // scope, unless --repo chose the repositories. One candidate per
        // request: the server keeps unknown_ref skips first when it cuts
        // `skipped[]`, so a list of candidates could hide an ambiguous one
        // behind an overflow.
        let mut legs = Vec::new();
        let mut capped = Vec::new();
        if cli.repo.is_empty() {
            let mut asked = BTreeSet::new();
            for p in &paths {
                let (pairs, over) = splits(p);
                if over {
                    capped.push(p.clone());
                }
                for (repo, rest) in pairs {
                    if !asked.insert((repo.clone(), rest.clone())) {
                        continue;
                    }
                    let path = rest
                        .as_deref()
                        .map(alternatives_glob)
                        .or_else(|| filter.server_glob());
                    let mut b = base.clone();
                    if mode == Mode::ListFiles {
                        b.insert("pattern".into(), json!(path.unwrap_or_else(|| "**".into())));
                        b.insert("scope".into(), json!({"repos": [repo]}));
                    } else {
                        let mut scope = Map::new();
                        scope.insert("repos".into(), json!([repo]));
                        if let Some(path) = path {
                            scope.insert("path".into(), json!(path));
                        }
                        b.insert("scope".into(), Value::Object(scope));
                    }
                    legs.push(RepoLeg {
                        base: b,
                        positional: p.clone(),
                    });
                }
            }
        }

        let esc_mode = match (cli.raw, cli.escape.as_str(), tty) {
            (true, _, _) => EscMode::Raw,
            (false, "strict", true) => EscMode::StrictTty,
            (false, "strict", false) => EscMode::Strict,
            (false, _, true) => EscMode::Tty,
            (false, _, false) => EscMode::Pipe,
        };
        let color = match cli.color.as_str() {
            "always" | "ansi" => true,
            "never" => false,
            _ => tty && !cli.raw,
        };
        let heading = if cli.vimgrep || cli.heading == cli.no_heading {
            tty && !cli.vimgrep
        } else {
            cli.heading
        };
        let line_numbers = if cli.vimgrep || cli.column {
            true
        } else if cli.line_number || cli.no_line_number {
            cli.line_number
        } else {
            tty
        };
        let word_trim = if cli.word && !patterns.is_empty() {
            let core: Vec<String> = patterns
                .iter()
                .map(|p| {
                    let p = if cli.fixed { re_escape(p) } else { p.clone() };
                    format!("(?:{p})")
                })
                .collect();
            let flags = if case_sensitive { "" } else { "(?i)" };
            // rg's own -w form with the pattern as group 1: display
            // spans are found on the line the server selected (§4.1).
            regex::Regex::new(&format!(r"{flags}(?:^|\W)((?:{}))(?:\W|$)", core.join("|"))).ok()
        } else {
            None
        };
        let printer = Printer::new(crate::output::Style {
            esc: Escaper::new(esc_mode),
            color,
            heading,
            line_numbers,
            null: cli.null,
            only_matching: cli.only_matching,
            column: cli.column,
            vimgrep: cli.vimgrep,
            refs_on,
            before,
            after,
            json,
            kind: match mode {
                Mode::Matches => RowKind::Matches,
                Mode::Files => RowKind::Files,
                Mode::Count => RowKind::Count,
                Mode::RepoCounts => RowKind::RepoCounts,
                Mode::ListFiles => RowKind::ListFiles,
            },
            word_trim,
        });
        Ok(Plan {
            mode,
            base,
            filter,
            quiet: cli.quiet,
            why: cli.why,
            no_footer: cli.no_footer || cli.quiet,
            tty,
            printer,
            refs_desc,
            notes,
            legs,
            capped,
            positional: !paths.is_empty(),
        })
    }
}

/// How one exchange ended.
enum Got {
    Page(Value),
    /// The exchange failed: what to say (display-safe), then exit 2.
    Failed(String),
    /// `409 snapshot_expired`.
    Expired,
    /// `422 incomplete` (R92): the server's `[serve.tools] on_incomplete`
    /// is `"error"` and it refused a partial answer. The error object.
    Refused(Value),
}

struct Auth {
    token: String,
    source: Source,
    refreshed: bool,
}

fn exchange(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    url: &str,
    body: &Value,
    auth: &mut Auth,
    server: &str,
) -> Got {
    let esc = Escaper::for_stderr(sys.err_is_tty());
    let bytes = serde_json::to_vec(body).expect("a request serializes");
    let mut retries = 0;
    loop {
        let r = t.request(
            "POST",
            url,
            &[
                ("authorization", format!("Bearer {}", auth.token)),
                ("content-type", "application/json".into()),
                ("accept", "application/json".into()),
            ],
            Some(&bytes),
        );
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                return Got::Failed(esc.text(&format!("{server}: {e}")));
            }
        };
        match r.status {
            200 => {
                return match serde_json::from_slice::<Value>(&r.body) {
                    Ok(v) if v.is_object() => Got::Page(v),
                    _ => Got::Failed("the server's answer is not a JSON object".into()),
                };
            }
            401 => {
                if let (Source::Saved(s), false) = (&auth.source, auth.refreshed) {
                    auth.refreshed = true;
                    if let Some((n, warn)) = auth::refresh_saved(sys, t, server, s) {
                        if let Some(w) = warn {
                            say(sys, &esc.text(&w));
                        }
                        auth.token = n.access_token.clone();
                        auth.source = Source::Saved(n);
                        continue;
                    }
                }
                return Got::Failed(auth::refused_message(401, &auth.token, &auth.source));
            }
            429 if retries < MAX_RETRIES => {
                retries += 1;
                let wait = r
                    .header("retry-after")
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(Duration::from_secs)
                    .or_else(|| {
                        serde_json::from_slice::<Value>(&r.body)
                            .ok()
                            .and_then(|v| v["error"]["retry_after_ms"].as_u64())
                            .map(Duration::from_millis)
                    })
                    .unwrap_or(Duration::from_secs(1))
                    .min(Duration::from_secs(30));
                sys.sleep(wait);
                continue;
            }
            _ => {}
        }
        let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        let code = v["error"]["code"].as_str().unwrap_or("");
        if r.status == 409 && code == "snapshot_expired" {
            return Got::Expired;
        }
        if r.status == 422 && code == "incomplete" {
            return Got::Refused(v["error"].clone());
        }
        if code.is_empty() {
            return Got::Failed(format!("HTTP {} from the server", r.status));
        }
        let mut m = code.to_string();
        if let Some(d) = v["error"]["detail"].as_str() {
            m.push_str(": ");
            m.push_str(d);
        }
        if let Some(h) = v["error"]["hint"].as_str() {
            m.push_str(" (");
            m.push_str(h);
            m.push(')');
        }
        return Got::Failed(esc.text(&m));
    }
}

/// `--why`'s line for one `skipped[]` entry.
fn skip_line(s: &Value) -> String {
    let mut m = format!("skipped: {}", s["reason"].as_str().unwrap_or("?"));
    if let Some(r) = s["scope"]["repo"].as_str() {
        m.push(' ');
        m.push_str(r);
        if let Some(rf) = s["scope"]["ref"].as_str() {
            m.push('@');
            m.push_str(rf);
        }
    } else if let Some(rf) = s["scope"]["ref"].as_str() {
        m.push(' ');
        m.push_str(rf);
    }
    if let Some(h) = s["suggested"]["hint"].as_str() {
        m.push_str(": ");
        m.push_str(h);
    }
    m
}

/// A `422 incomplete` (R92 review LOW 2): the server refuses partial
/// answers (`[serve.tools] on_incomplete = "error"`), so nothing of this
/// page was printed. Say what was short, from the error's own
/// `skipped[]` and `truncation`, as the incomplete footer does (exit 3).
/// The server's hint names an argument lfrg does not send, so it is not
/// repeated.
fn refused(sys: &mut dyn Sys, e: &Value, why: bool) {
    let esc = Escaper::for_stderr(sys.err_is_tty());
    let skipped: Vec<&Value> = e["skipped"].as_array().into_iter().flatten().collect();
    if why {
        for s in &skipped {
            say(sys, &esc.text(&skip_line(s)));
        }
    }
    let mut parts = Vec::new();
    if let Some(k) = e["truncation"].as_str() {
        parts.push(
            match k {
                "k_limit" => "row limit",
                "budget" => "budget cut",
                "cap" => "response cap",
                "repo_cap" => "per-repository cap",
                other => other,
            }
            .to_string(),
        );
    }
    let mut by_reason: std::collections::BTreeMap<&str, usize> = Default::default();
    for s in &skipped {
        *by_reason
            .entry(s["reason"].as_str().unwrap_or("?"))
            .or_default() += 1;
    }
    for (r, n) in by_reason {
        parts.push(format!("{n} {r}"));
    }
    if parts.is_empty() {
        parts.push("the server marked the answer incomplete".into());
    }
    say(
        sys,
        &esc.text(&format!(
            "INCOMPLETE (exit 3): {} · the server refuses partial answers ([serve.tools] on_incomplete = \"error\"); narrow the scope or retry later · rerun with --why",
            parts.join(", ")
        )),
    );
}

/// Is this page's shortfall only "there is a next page"?
fn only_next_page(page: &Value) -> bool {
    let has_cursor = page["cursor"].as_str().is_some_and(|c| !c.is_empty());
    let kind = page["truncation_reason"]["kind"].as_str();
    has_cursor && matches!(kind, Some("k_limit") | Some("cap")) && no_other_shortfall(page)
}

/// Does every span of every row lie on its line: a pair of numbers
/// `a <= b <= len`, both on character boundaries? (Review LOW 1: the
/// server clips spans at boundaries, so anything else is a broken or
/// hostile server; refuse it rather than slice into it.)
fn spans_ok(page: &Value) -> bool {
    page["results"].as_array().into_iter().flatten().all(|row| {
        let Some(spans) = row.get("spans").filter(|v| !v.is_null()) else {
            return true;
        };
        let Some(spans) = spans.as_array() else {
            return false;
        };
        let lines = row["lines"].as_array().map_or(&[][..], Vec::as_slice);
        spans.len() <= lines.len()
            && spans.iter().zip(lines).all(|(sp, line)| {
                let Some(text) = line[1].as_str() else {
                    return false;
                };
                sp.as_array().is_some_and(|sp| {
                    sp.iter().all(|pair| {
                        let (Some(a), Some(b), 2) = (
                            pair[0].as_u64(),
                            pair[1].as_u64(),
                            pair.as_array().map_or(0, Vec::len),
                        ) else {
                            return false;
                        };
                        let (a, b) = (a as usize, b as usize);
                        a <= b
                            && b <= text.len()
                            && text.is_char_boundary(a)
                            && text.is_char_boundary(b)
                    })
                })
            })
    })
}

/// `[number, text]` entries (`lines`, `context`), or absent.
fn numbered_lines_ok(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.iter().all(|l| {
            l.as_array()
                .is_some_and(|l| l.len() == 2 && l[0].is_u64() && l[1].is_string())
        }),
        _ => false,
    }
}

/// Is the page's `results` a list of rows the client can read (audit L1,
/// L2)? Every row an object with a string `repo` (and `path`, but for
/// `--count-by-repo`), its `lines` and `context` `[number, text]` pairs.
/// Anything else is a broken or hostile server: exit 2, never "none".
/// Checked before [`spans_ok`], which pairs spans with these lines.
fn rows_ok(page: &Value, counts: bool) -> bool {
    page["results"].as_array().is_some_and(|rows| {
        rows.iter().all(|r| {
            r.is_object()
                && r["repo"].is_string()
                && (counts || r["path"].is_string())
                && numbered_lines_ok(&r["lines"])
                && numbered_lines_ok(&r["context"])
        })
    })
}

/// `-q`'s own stop (ruling 1): the row limit and nothing else, with or
/// without a cursor (a backend that pages nothing returns none).
fn own_quiet_stop(page: &Value) -> bool {
    page["truncation_reason"]["kind"] == "k_limit" && no_other_shortfall(page)
}

fn no_other_shortfall(page: &Value) -> bool {
    page["truncation_reason"]["also"]
        .as_array()
        .is_none_or(|a| a.is_empty())
        && !skip_shortfall(page)
}

/// Skip reasons that describe the scope without making the answer short
/// (review M1, design decision): the server's path-only reasons (files
/// whose content is never searched; `meta::PATH_ONLY_REASONS`), a
/// repository the code host serves nothing of (`repo_unavailable`), and a
/// visible repository whose default branch is not visible
/// (`no_visible_default`). They are listed in the footer.
/// The reasons the server keeps last when it cuts `skipped[]` to make
/// room for an `overflow` entry (`meta::finish_skipped`, `meta::is_kept_last`:
/// its path-only and informational classes, less `refs_unnameable`, R121).
/// Only these can show that an overflow hides nothing but more of them
/// (re-read HIGH R1).
pub const KEPT_LAST: [&str; 9] = [
    "file_too_large",
    "excluded_by_config",
    "binary",
    "lfs_pointer",
    "symlink",
    "submodule",
    "unsupported_mode",
    "unclassified",
    "repo_unavailable",
];

/// The stderr notes for path-only counts (R114 stage B): one per
/// `(repo, ref)` and reason for files over the content limit
/// (`file_too_large`) and files the operator's configuration excludes
/// (`excluded_by_config`); and one when the answer says path-only files
/// were not counted (`skipped_hint`, a generation without counts).
pub fn path_only_notes(skipped: &[Value], uncounted: bool) -> Vec<String> {
    let mut out = Vec::new();
    for s in skipped {
        let what = match s["reason"].as_str() {
            Some("file_too_large") => "over the content size limit",
            Some("excluded_by_config") => {
                "excluded from content search by the server's configuration"
            }
            _ => continue,
        };
        let (Some(repo), Some(rf), Some(n)) = (
            s["scope"]["repo"].as_str(),
            s["scope"]["ref"].as_str(),
            s["count"].as_u64(),
        ) else {
            continue;
        };
        let (files, were) = if n == 1 {
            ("file", "was")
        } else {
            ("files", "were")
        };
        out.push(format!(
            "note: {n} {files} in {repo}@{rf} {what} {were} not searched"
        ));
    }
    if uncounted {
        out.push(
            "note: files whose content is never searched (binary, too large, ...) were not \
             counted for this index; glob(...) lists them"
                .to_owned(),
        );
    }
    out
}

pub const INFORMATIONAL: [&str; 10] = [
    "file_too_large",
    "excluded_by_config",
    "binary",
    "lfs_pointer",
    "symlink",
    "submodule",
    "unsupported_mode",
    "unclassified",
    "repo_unavailable",
    "no_visible_default",
];

/// Reasons that are informational on an answer that found rows and a
/// shortfall on one that found nothing (R121, design decision on R117
/// review M1; `meta::ABSENCE_SHORTFALL_REASONS`): branches or tags a ref
/// glob could select that were never searched, so "not found" is not
/// definite (exit 3, never 1).
pub const ABSENCE_SHORTFALL: [&str; 1] = ["refs_unnameable"];

/// Informational on a page that found rows: listed in the footer.
fn informational(s: &Value) -> bool {
    s["reason"]
        .as_str()
        .is_some_and(|r| INFORMATIONAL.contains(&r) || ABSENCE_SHORTFALL.contains(&r))
}

/// Did the answer find nothing, on this page or before it (`before`, the
/// rows of the earlier pages)?
fn page_absent(page: &Value) -> bool {
    page["results"].as_array().is_none_or(|a| a.is_empty())
        && page["before"].as_u64().unwrap_or(0) == 0
}

/// Is `s` an [`ABSENCE_SHORTFALL`] entry?
fn absence_entry(s: &Value) -> bool {
    s["reason"]
        .as_str()
        .is_some_and(|r| ABSENCE_SHORTFALL.contains(&r))
}

/// Does the page's `skipped[]` hold a shortfall? Every reason that is not
/// informational counts, one the client does not know included (fail
/// closed). An [`ABSENCE_SHORTFALL`] reason is informational here: whether
/// the run found nothing is decided once, on the rows the client kept
/// (R121 review HIGH 3, M1). An `overflow` entry counts unless the page
/// also lists an entry of a [`KEPT_LAST`] reason: the server keeps every
/// other reason (`no_visible_default` and `refs_unnameable` included)
/// before those when it cuts the list, so the overflow then hides only
/// more of them.
fn skip_shortfall(page: &Value) -> bool {
    let list: Vec<&Value> = page["skipped"].as_array().into_iter().flatten().collect();
    let any_info = list
        .iter()
        .any(|s| s["reason"].as_str().is_some_and(|r| KEPT_LAST.contains(&r)));
    list.iter()
        .any(|s| !informational(s) && !(s["reason"] == "overflow" && any_info))
}

/// Is the page incomplete only because the server judged it an absence
/// over an [`ABSENCE_SHORTFALL`] entry (R121): no truncation, no other
/// shortfall entry, and such an entry present? The run decides that once,
/// on what the client kept, so the page's own `complete: false` is not a
/// shortfall here. Without such an entry the page stays incomplete (fail
/// closed).
fn absence_only(page: &Value) -> bool {
    // Only a page the server itself judged empty (R121 review round 2 LOW):
    // a future `complete: false` with no skip entry on a page with rows
    // must never be waived.
    page_absent(page)
        && page["complete"] != json!(true)
        && page["truncation_reason"].is_null()
        && !skip_shortfall(page)
        && page["skipped"]
            .as_array()
            .is_some_and(|a| a.iter().any(absence_entry))
}

/// Leg B's own noise and shortfalls (R99), taken out of a page before the
/// rest of the client sees it. An `unknown_ref` on the candidate means
/// "no visible repository has that id", as for a hidden or absent one:
/// dropped, so the run answers as if leg B had not asked. One whose hint
/// is the server's ambiguous-shorthand hint is returned: the rows behind
/// it are what the user asked for (a shortfall, not noise).
///
/// Only leg B's own entry is dropped: `unknown_ref` scoped to exactly
/// `candidate` (the one repository this request named) and to no ref.
/// Any other `unknown_ref` (a `--refs` or `rev:` name no visible
/// repository has) is the user's own and stays (R122 review).
///
/// The server makes a page with an `unknown_ref` entry `complete: false`
/// (R122). A page left with no truncation and no shortfall entry once the
/// candidate's entry is dropped is complete again, so leg B's question
/// alone never makes the run incomplete; a page that still holds any
/// shortfall, the user's own `unknown_ref` included, stays incomplete.
fn clean_leg_b(page: &mut Value, candidate: &str) -> Vec<Value> {
    let mut ambiguous = Vec::new();
    let mut dropped = false;
    if let Some(list) = page.get_mut("skipped").and_then(Value::as_array_mut) {
        list.retain(|s| {
            let own = s["reason"] == "unknown_ref"
                && s["scope"]["repo"].as_str() == Some(candidate)
                && s["scope"]["ref"].is_null();
            if !own {
                return true;
            }
            dropped = true;
            if s["suggested"]["hint"]
                .as_str()
                .is_some_and(|h| h.starts_with(AMBIGUOUS_HINT))
            {
                ambiguous.push(s.clone());
            }
            false
        });
    }
    // A page that found nothing beside an [`ABSENCE_SHORTFALL`] entry
    // keeps the server's `complete: false` (R121); the run decides it.
    let absence = page_absent(page)
        && page["skipped"]
            .as_array()
            .is_some_and(|a| a.iter().any(absence_entry));
    if dropped
        && ambiguous.is_empty()
        && page["complete"] == json!(false)
        && page["truncation_reason"].is_null()
        && !skip_shortfall(page)
        && !absence
    {
        page["complete"] = json!(true);
    }
    ambiguous
}

/// The identity a printed row is deduplicated on: repository, ref and
/// path, and for a matching line its number and spans.
fn row_key(row: &Value) -> String {
    json!([row["repo"], row["ref"], row["path"]]).to_string()
}

/// Record `row`'s identities; for leg B, `row` without what is already
/// printed (`None` when nothing is new). Rows of matching lines
/// (`by_line`) keep only their new lines, so a second distinct line in a
/// file still prints; other rows go by repository, ref and path.
fn fold_row(row: &Value, by_line: bool, seen: &mut BTreeSet<String>, leg_b: bool) -> Option<Value> {
    if !by_line {
        let new = seen.insert(row_key(row));
        return (new || !leg_b).then(|| row.clone());
    }
    let key = row_key(row);
    let lines = row["lines"].as_array().cloned().unwrap_or_default();
    let spans = row["spans"].as_array().cloned();
    let mut keep = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let sp = spans.as_ref().and_then(|s| s.get(i)).cloned();
        if seen.insert(format!("{key}{}", json!([l[0], sp]))) {
            keep.push(i);
        }
    }
    if !leg_b {
        return Some(row.clone());
    }
    if keep.is_empty() {
        return None;
    }
    let mut out = row.clone();
    out["lines"] = Value::Array(keep.iter().map(|&i| lines[i].clone()).collect());
    if let Some(sp) = &spans {
        out["spans"] = Value::Array(keep.iter().filter_map(|&i| sp.get(i).cloned()).collect());
    }
    Some(out)
}

/// `--count-by-repo` across requests: a repository (and ref) counted
/// nonzero by more than one (leg A and a leg B reading, or two leg B
/// readings) gets the larger count, marked not exact (the union lies
/// between the larger and the sum). Returns `true` for such an overlap.
fn merge_count(counts: &mut Vec<Value>, row: &Value) -> bool {
    let n = row["match_count"].as_u64().unwrap_or(0);
    let same = |c: &&mut Value| c["repo"] == row["repo"] && c["ref"] == row["ref"];
    match counts.iter_mut().find(|c| same(c)) {
        None => {
            counts.push(row.clone());
            false
        }
        Some(c) => {
            let m = c["match_count"].as_u64().unwrap_or(0);
            if n == 0 {
                false
            } else if m == 0 {
                *c = row.clone();
                false
            } else {
                c["match_count"] = json!(m.max(n));
                c["exact"] = json!(false);
                true
            }
        }
    }
}

/// The names `--repo` gave (`requested`) whose repository came back
/// `no_visible_default`: a skipped repository is that id or, for an
/// `owner/name` shorthand, ends in `/owner/name` (the server's own rule,
/// `canon::repo_shorthand_suffix`), so two spellings of one repository
/// count once (re-read R2). In `requested` order, the user's spelling.
fn named_unsearched<'a>(requested: &BTreeSet<&'a str>, skipped: &[Value]) -> Vec<&'a str> {
    let hidden: Vec<&str> = skipped
        .iter()
        .filter(|s| s["reason"] == "no_visible_default")
        .filter_map(|s| s["scope"]["repo"].as_str())
        .collect();
    requested
        .iter()
        .copied()
        .filter(|r| {
            hidden
                .iter()
                .any(|n| *n == *r || (r.split('/').count() == 2 && n.ends_with(&format!("/{r}"))))
        })
        .collect()
}

/// The notes on the pages `printer` printed, and on the query (`last`: the
/// last page of leg A). `-q` prints nothing and says nothing.
fn say_notes(sys: &mut dyn Sys, plan: &Plan, printer: &Printer, last: &Value) {
    let esc = Escaper::for_stderr(sys.err_is_tty());
    for n in printer.notes() {
        say(sys, &n);
    }
    if !plan.quiet
        && let Some(n) = last["query_note"].as_str()
    {
        say(sys, &esc.text(&format!("note: {n}")));
    }
}

/// Run the plan.
pub(crate) fn execute(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    server: &str,
    token: String,
    source: Source,
    plan: &Plan,
) -> i32 {
    let esc = Escaper::for_stderr(sys.err_is_tty());
    for n in &plan.notes {
        say(sys, n);
    }
    let tool = if plan.mode == Mode::ListFiles {
        "glob"
    } else {
        "search_code"
    };
    let url = format!("{server}/v1/tools/{tool}");
    let mut auth = Auth {
        token,
        source,
        refreshed: false,
    };
    let envelope = plan.printer.envelope();
    // A terminal buffers until the last page, so a snapshot expiry can
    // restart cleanly; a pipe and --json stream. --count-by-repo with leg
    // B holds its rows until both legs have counted (R99).
    let buffered = plan.tty && !plan.quiet;
    let count_legs = plan.mode == Mode::RepoCounts && !plan.legs.is_empty() && !plan.quiet;
    let hold_counts = count_legs && !envelope;
    // Rows of matching lines: the wire mode is `matches` (not under -q).
    let by_line = plan.mode == Mode::Matches && !plan.quiet;
    let legs: Vec<(&Map<String, Value>, Option<&RepoLeg>)> = std::iter::once((&plan.base, None))
        .chain(plan.legs.iter().map(|l| (&l.base, Some(l))))
        .collect();
    // The repositories --repo named (empty without --repo).
    let requested: BTreeSet<&str> = plan
        .base
        .get("scope")
        .and_then(|sc| sc["repos"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // Before a failure on a later page: what is on stdout already (rows
    // streamed to a pipe) still gets its notes. A terminal's rows were held
    // and are not printed, so there is nothing to note.
    let owed = |sys: &mut dyn Sys, printer: &Printer, last: &Value, streamed: bool| {
        if streamed {
            say_notes(sys, plan, printer, last);
        }
    };
    let mut restarted = false;
    'attempt: loop {
        let mut printer = plan.printer.clone();
        let mut buf: Vec<u8> = Vec::new();
        let mut streamed = false;
        let mut first: Option<(Value, Value)> = None;
        let mut incomplete = false;
        let mut found = false;
        let mut skipped: Vec<Value> = Vec::new();
        let mut short_skips = false;
        let mut seen_skips = BTreeSet::new();
        let mut last = Value::Null;
        let mut last_shortfall = Value::Null;
        let mut pin: Option<Value> = None;
        let mut seen_rows = BTreeSet::new();
        let mut counts: Vec<Value> = Vec::new();
        let mut overlap = false;
        let mut ambiguous: Vec<Value> = Vec::new();
        // Leg B candidates that resolved to a visible repository whose
        // default branch is hidden (review M1).
        let mut unsearched: Vec<String> = Vec::new();
        let mut pages = 0usize;
        let mut page_capped = false;
        'legs: for (base, leg_b) in &legs {
            // -q stops at the first kept row, in either leg.
            if plan.quiet && found {
                break;
            }
            let mut cursor: Option<String> = None;
            loop {
                let mut body = Value::Object((*base).clone());
                if leg_b.is_some() && body.get("snapshot").is_none() {
                    if let Some(s) = &pin {
                        body["snapshot"] = s.clone();
                    }
                }
                if let Some(c) = &cursor {
                    body["cursor"] = json!(c);
                }
                let mut page = match exchange(sys, t, &url, &body, &mut auth, server) {
                    Got::Page(p) => p,
                    Got::Failed(m) => {
                        owed(sys, &printer, &last, streamed);
                        say(sys, &m);
                        return EXIT_ERROR;
                    }
                    Got::Refused(e) => {
                        owed(sys, &printer, &last, streamed);
                        refused(sys, &e, plan.why);
                        return EXIT_INCOMPLETE;
                    }
                    Got::Expired => {
                        if cursor.is_none() && leg_b.is_none() {
                            say(
                                sys,
                                "snapshot_expired: the pinned snapshot is gone; run again without --snapshot",
                            );
                            return EXIT_ERROR;
                        }
                        if !streamed && !restarted {
                            restarted = true;
                            continue 'attempt;
                        }
                        owed(sys, &printer, &last, streamed);
                        say(
                            sys,
                            "the index moved on while paging (snapshot_expired); output above is from an older state; run again",
                        );
                        return EXIT_ERROR;
                    }
                };
                // Every page, of either leg, must come from the first
                // page's state; leg B asks for it by its snapshot.
                let state = (page["generation"].clone(), page["snapshot"].clone());
                match &first {
                    None => first = Some(state),
                    Some(f) if *f != state => {
                        owed(sys, &printer, &last, streamed);
                        say(sys, "pages came from two index states; run again");
                        return EXIT_ERROR;
                    }
                    _ => {}
                }
                if pin.is_none() {
                    pin = page["snapshot"].as_str().map(|s| json!(s));
                }
                if !rows_ok(&page, plan.mode == Mode::RepoCounts) {
                    owed(sys, &printer, &last, streamed);
                    say(
                        sys,
                        "the server sent a malformed answer (results missing or not rows); nothing more is printed",
                    );
                    return EXIT_ERROR;
                }
                if !spans_ok(&page) {
                    owed(sys, &printer, &last, streamed);
                    say(
                        sys,
                        "the server sent malformed spans (outside their line); nothing more is printed",
                    );
                    return EXIT_ERROR;
                }
                if leg_b.is_some() {
                    let no_default = page["skipped"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|x| x["reason"] == "no_visible_default"));
                    let candidate = base
                        .get("scope")
                        .and_then(|sc| sc["repos"][0].as_str())
                        .unwrap_or("?")
                        .to_string();
                    if no_default && !unsearched.contains(&candidate) {
                        unsearched.push(candidate.clone());
                    }
                    for a in clean_leg_b(&mut page, &candidate) {
                        if !ambiguous.iter().any(|x| x["scope"] == a["scope"]) {
                            ambiguous.push(a);
                        }
                    }
                }
                short_skips |= skip_shortfall(&page);
                for s in page["skipped"].as_array().into_iter().flatten() {
                    if seen_skips.insert(s.to_string()) {
                        skipped.push(s.clone());
                    }
                }
                let rows: Vec<Value> = page["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|r| {
                        plan.mode == Mode::RepoCounts
                            || plan.filter.keep(r["path"].as_str().unwrap_or(""))
                    })
                    .filter_map(|r| {
                        if plan.mode == Mode::RepoCounts {
                            if count_legs {
                                overlap |= merge_count(&mut counts, r);
                            }
                            return (leg_b.is_none() || r["match_count"].as_u64().unwrap_or(0) > 0)
                                .then(|| r.clone());
                        }
                        fold_row(r, by_line, &mut seen_rows, leg_b.is_some())
                    })
                    .collect();
                if plan.mode == Mode::RepoCounts {
                    found |= rows
                        .iter()
                        .any(|r| r["match_count"].as_u64().unwrap_or(0) > 0);
                } else {
                    found |= !rows.is_empty();
                }
                // A page whose only shortfall is "there is a next page" (or,
                // for -q, its own stop after a kept row) is not a shortfall.
                if page["complete"] != json!(true)
                    && !absence_only(&page)
                    && !only_next_page(&page)
                    && !(plan.quiet && found && own_quiet_stop(&page))
                {
                    incomplete = true;
                    last_shortfall = page.clone();
                }
                // Envelope: leg B pages print only when they add something,
                // with only their new rows and the positional they read.
                let print_page = match leg_b {
                    Some(l) if envelope => {
                        let adds = !rows.is_empty()
                            || page["complete"] != json!(true)
                            || page["skipped"].as_array().is_some_and(|a| !a.is_empty());
                        adds.then(|| {
                            let mut p = page.clone();
                            p["results"] = Value::Array(rows.clone());
                            p["lfrg"] = json!({"leg": "repo", "positional": l.positional});
                            p
                        })
                    }
                    // Audit M1: leg A's envelope shows the rows the client
                    // filter kept, the rows the exit code counts.
                    _ => {
                        let mut p = page.clone();
                        p["results"] = Value::Array(rows.clone());
                        Some(p)
                    }
                };
                if !plan.quiet && !hold_counts {
                    if let Some(pp) = print_page {
                        let mut chunk = Vec::new();
                        let refs: Vec<&Value> = rows.iter().collect();
                        printer.page(&pp, &refs, &mut chunk);
                        if buffered {
                            buf.extend_from_slice(&chunk);
                        } else if !chunk.is_empty() {
                            if sys.out().write_all(&chunk).is_err() {
                                // The reader is gone (`lfrg X | head`): fetch
                                // no more pages and print nothing more. A row
                                // was printed, so a match exists; it is a
                                // certain 0 only when nothing else fell short
                                // so far (the -q rule, §6.1), else 3.
                                return if found
                                    && !incomplete
                                    && !short_skips
                                    && ambiguous.is_empty()
                                    && plan.capped.is_empty()
                                    && named_unsearched(&requested, &skipped).is_empty()
                                    && unsearched.is_empty()
                                {
                                    EXIT_MATCH
                                } else {
                                    EXIT_INCOMPLETE
                                };
                            }
                            streamed = true;
                        }
                    }
                }
                cursor = page["cursor"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .map(str::to_string);
                if leg_b.is_none() {
                    last = page;
                }
                if cursor.is_none() || (plan.quiet && found) {
                    break;
                }
                pages += 1;
                if pages >= MAX_PAGES {
                    page_capped = true;
                    incomplete = true;
                    break 'legs;
                }
            }
        }
        // R121 (review HIGH 3, M1): absence is decided once for the run,
        // on the rows the client kept after its own filters. A run that
        // kept nothing, over an `ABSENCE_SHORTFALL` entry of any page of
        // either leg, never searched those refs: incomplete (3, never 1).
        // A run that kept a row keeps the entry informational.
        short_skips |= !found && skipped.iter().any(absence_entry);
        if hold_counts && !plan.quiet {
            let mut chunk = Vec::new();
            let refs: Vec<&Value> = counts.iter().collect();
            printer.page(&last, &refs, &mut chunk);
            buf.extend_from_slice(&chunk);
        }
        // Leg B's shortfalls: an ambiguous candidate, and a positional
        // deeper than any repository id tried (moot once -q has a row).
        let capped = !(plan.quiet && found) && !plan.capped.is_empty();
        // The design decision on review M1, widened by R113 review M-1: a
        // candidate that resolved but whose default branch is hidden went
        // unsearched. The user named that repository in the positional, as
        // with --repo (M2), so the run is incomplete (3, not 2: leg A
        // searched), with a row or without: incomplete beats a hit (D95).
        let unsearched_short = !unsearched.is_empty();
        // Design decision: a no_visible_default skip on every requested
        // repository leaves nothing searched, which must not pass an
        // absence check as 1: exit 2, as OQ8 does for unknown_ref. (Each
        // --repo names one repository; without --repo the scope is every
        // visible repository and the skip stays informational.)
        let no_default: Vec<&Value> = skipped
            .iter()
            .filter(|s| s["reason"] == "no_visible_default")
            .collect();
        let named = named_unsearched(&requested, &skipped);
        let nothing_searched = !found && !requested.is_empty() && named.len() == requested.len();
        // Audit M2 (design decision): some, not all, of the named
        // repositories went unsearched: the run is incomplete (3), with a
        // row or without, under -q too.
        let named_short = !nothing_searched && !named.is_empty();
        let leg_b_short =
            !ambiguous.is_empty() || capped || overlap || unsearched_short || named_short;
        if !plan.quiet {
            let mut chunk = Vec::new();
            // An unknown_ref (exit 2) is a shortfall skip too: never "complete".
            printer.finish(
                &last,
                incomplete || short_skips || nothing_searched || leg_b_short,
                &skipped,
                &mut chunk,
            );
            buf.extend_from_slice(&chunk);
            let _ = sys.out().write_all(&buf);
        }

        // Unmatched repo or ref entries (OQ8): the server marks the answer
        // complete, but a mistyped name must not pass as "no match".
        let mut unknown = false;
        for s in &skipped {
            if s["reason"] == "unknown_ref" {
                unknown = true;
                let what = s["scope"]["ref"]
                    .as_str()
                    .or_else(|| s["scope"]["repo"].as_str())
                    .unwrap_or("?");
                let mut m = format!("nothing visible matches `{what}`");
                if let Some(h) = s["suggested"]["hint"].as_str() {
                    m.push_str(" (");
                    m.push_str(h);
                    m.push(')');
                }
                say(sys, &esc.text(&m));
            }
        }
        if plan.why {
            for s in &skipped {
                say(sys, &esc.text(&skip_line(s)));
            }
            if let Some(h) = last["skipped_hint"].as_str() {
                say(sys, &esc.text(&format!("note: {h}")));
            }
            if let Some(s) = last["snapshot"].as_str() {
                say(
                    sys,
                    &esc.text(&format!("snapshot {s} (pin it with --snapshot)")),
                );
            }
        }
        // R133: an empty, incomplete answer says why when the cause is the
        // principal's permissions not being probed yet. Host text, escaped;
        // only the hint of the host-level entry (it names no repository).
        // `--why` already lists the entries.
        if !found && !plan.why && !plan.quiet {
            let mut seen = BTreeSet::new();
            // R175: so does `setup_skipped` (directories the quick start's
            // scan skipped; the hint names none).
            for s in skipped
                .iter()
                .filter(|s| s["reason"] == "perm_stale" || s["reason"] == "setup_skipped")
            {
                if let Some(h) = s["suggested"]["hint"].as_str()
                    && seen.insert(h.to_string())
                {
                    say(sys, &esc.text(&format!("note: {h}")));
                }
            }
        }
        for a in &ambiguous {
            let mut m = format!(
                "`{}` names more than one repository; pass the full id with --repo",
                a["scope"]["repo"].as_str().unwrap_or("?")
            );
            if let Some(h) = a["suggested"]["hint"].as_str() {
                m.push_str(&format!(" ({h})"));
            }
            say(sys, &esc.text(&m));
        }
        if named_short {
            // The user's own --repo spelling: nothing the server said.
            for c in &named {
                say(
                    sys,
                    &esc.text(&format!(
                        "`{c}` resolved to a repository whose default branch you cannot see; not searched"
                    )),
                );
            }
        }
        if unsearched_short {
            for c in &unsearched {
                say(
                    sys,
                    &esc.text(&format!(
                        "`{c}` resolved to a repository whose default branch you cannot see; not searched"
                    )),
                );
            }
        }
        say_notes(sys, plan, &printer, &last);
        // R114 stage B (design decision O-3): files left out for size or
        // by the operator's configuration get one note per ref, and a
        // generation without counts one note; neither changes the exit
        // code (D2, D16). `--why` lists every entry already; `-q` is
        // silent.
        if !plan.quiet && !plan.why {
            for n in path_only_notes(&skipped, last["skipped_hint"].is_string()) {
                say(sys, &esc.text(&n));
            }
        }
        if unknown {
            return EXIT_ERROR;
        }
        if nothing_searched {
            for s in &no_default {
                let mut m = format!(
                    "nothing searched: {} has no visible default branch",
                    s["scope"]["repo"].as_str().unwrap_or("?")
                );
                if let Some(h) = s["suggested"]["hint"].as_str() {
                    m.push_str(&format!(" ({h})"));
                }
                say(sys, &esc.text(&m));
            }
            return EXIT_ERROR;
        }
        if plan.positional && !found && !plan.quiet {
            say(sys, POSITIONAL_NOTE);
        }
        let quiet_certain = plan.quiet && found && !incomplete && !short_skips && !leg_b_short;
        if quiet_certain {
            return EXIT_MATCH;
        }
        if incomplete || short_skips || leg_b_short {
            let mut parts = Vec::new();
            if let Some(k) = last_shortfall["truncation_reason"]["kind"].as_str() {
                let mut p = match k {
                    "k_limit" => "row limit".to_string(),
                    "budget" => "budget cut".to_string(),
                    "cap" => "response cap".to_string(),
                    "repo_cap" => "per-repository cap".to_string(),
                    other => other.to_string(),
                };
                for a in last_shortfall["truncation_reason"]["also"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    p.push('+');
                    p.push_str(a);
                }
                parts.push(p);
            }
            let mut by_reason: std::collections::BTreeMap<&str, usize> = Default::default();
            for s in &skipped {
                *by_reason
                    .entry(s["reason"].as_str().unwrap_or("?"))
                    .or_default() += 1;
            }
            for (r, n) in by_reason {
                parts.push(format!("{n} {r}"));
            }
            if !ambiguous.is_empty() {
                let n = ambiguous.len();
                let s = if n == 1 { "" } else { "s" };
                parts.push(format!("{n} ambiguous repository shorthand{s}"));
            }
            if overlap {
                parts.push("repositories counted by more than one reading (~: at least)".into());
            }
            if capped {
                for p in &plan.capped {
                    parts.push(format!(
                        "`{p}` read as REPO/PATH only for repository ids of up to {MAX_REPO_SEGMENTS} segments"
                    ));
                }
            }
            if page_capped {
                parts.push(format!("stopped after {MAX_PAGES} pages"));
            }
            if parts.is_empty() {
                parts.push("the server marked the answer incomplete".into());
            }
            let who = whoami::footer_suffix(sys, t, server, &auth.token, &auth.source, &esc);
            say(
                sys,
                &esc.text(&format!(
                    "INCOMPLETE (exit 3): {} · rerun with --why{who}",
                    parts.join(", ")
                )),
            );
            return EXIT_INCOMPLETE;
        }
        if !plan.no_footer {
            let mut m = format!("complete · {}", plan.refs_desc);
            if let Some(l) = last["index_lag_s"].as_f64() {
                m.push_str(&format!(" · index lag {l} s"));
            }
            if let Some(p) = last["perm_as_of"].as_str() {
                m.push_str(&format!(" · permissions as of {p}"));
            }
            let mut info: std::collections::BTreeMap<&str, usize> = Default::default();
            for s in skipped.iter().filter(|s| informational(s)) {
                *info.entry(s["reason"].as_str().unwrap_or("?")).or_default() += 1;
            }
            if !info.is_empty() {
                let list: Vec<String> = info.iter().map(|(r, n)| format!("{n} {r}")).collect();
                m.push_str(&format!(
                    " · not searched: {} (--why lists them)",
                    list.join(", ")
                ));
            }
            m.push_str(&whoami::footer_suffix(
                sys,
                t,
                server,
                &auth.token,
                &auth.source,
                &esc,
            ));
            say(sys, &esc.text(&m));
        }
        return if found { EXIT_MATCH } else { EXIT_NO_MATCH };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R114 stage B (O-3): too-large and excluded counts give one note per
    /// ref; other path-only reasons none; a generation without counts one
    /// note.
    #[test]
    fn lfrg_notes_counts_and_unknown() {
        let skipped = vec![
            serde_json::json!({"reason": "file_too_large", "scope": {"repo": "h/r", "ref": "refs/heads/main"}, "count": 1}),
            serde_json::json!({"reason": "excluded_by_config", "scope": {"repo": "h/r", "ref": "refs/heads/main"}, "count": 3}),
            serde_json::json!({"reason": "binary", "scope": {"repo": "h/r", "ref": "refs/heads/main"}, "count": 9}),
        ];
        let n = path_only_notes(&skipped, false);
        assert_eq!(
            n,
            [
                "note: 1 file in h/r@refs/heads/main over the content size limit was not searched",
                "note: 3 files in h/r@refs/heads/main excluded from content search by the server's configuration were not searched",
            ]
        );
        let n = path_only_notes(&[], true);
        assert_eq!(n.len(), 1);
        assert!(n[0].contains("not counted"), "{n:?}");
    }

    /// rg 16's smart case, probed with `rg -S -c` and `rg -s -c` over
    /// `abc ABC αβγ x X name`: insensitive (true) or not.
    #[test]
    fn smart_case_follows_rg() {
        for (p, insensitive) in [
            ("x", true),
            ("X", false),
            ("(?P<Name>x)", true),
            (r"\p{Greek}x", true),
            (r"\p{Lu}", false),
            ("[A-Z]", false),
            (r"\x41", false),
            (r"a\x41", false),
            ("[[:upper:]]", false),
            (r"\S", false),
            (r"\bX", false),
            ("é", true),
            ("É", false),
        ] {
            assert_eq!(
                smart_insensitive(&[p.to_string()], false),
                insensitive,
                "{p}"
            );
        }
        // -F: every character is a literal (rg -F -S: 1 and 2 lines).
        assert!(!smart_insensitive(&["(?P<Name>x".to_string()], true));
        assert!(smart_insensitive(&["a.b".to_string()], true));
        assert!(!smart_insensitive(
            &["x".to_string(), "Y".to_string()],
            false
        ));
    }

    /// Audit M3: the ASCII letters whose simple case folding leaves ASCII
    /// are exactly k, K (U+212A) and s, S (U+017F).
    #[test]
    fn ascii_letters_that_fold_past_ascii() {
        let got: String = (' '..='~')
            .filter(|&c| range_folds_past_ascii(c, c))
            .collect();
        assert_eq!(got, "KSks");
        let p = |s: &str| vec![s.to_string()];
        assert!(folds_past_ascii(&p("[a-z]"), false));
        assert!(!folds_past_ascii(&p("[a-j]"), false));
        assert!(folds_past_ascii(&p(r"\x73"), false));
        assert!(!folds_past_ascii(&p(r"\s\d"), false));
        // Unparseable: read character by character.
        assert!(folds_past_ascii(&p("(s"), false));
        assert!(!folds_past_ascii(&p("(a"), false));
    }

    /// R122 review: leg B drops only its own candidate entry (`unknown_ref`
    /// scoped to exactly the candidate repository and no ref) and then
    /// marks the page complete only if nothing else is short. The user's
    /// own `unknown_ref` stays, and so does the page's shortfall.
    #[test]
    fn leg_b_drops_only_its_own_candidate_entry() {
        let own = json!({"reason": "unknown_ref", "scope": {"repo": "acme/x"},
            "suggested": {"param": "scope", "hint": "no visible repo with that id"}});
        let page = |skipped: Vec<Value>| {
            json!({"complete": false, "truncation_reason": null, "results": [],
                "skipped": skipped})
        };
        // Alone: dropped, and the page is complete again.
        let mut p = page(vec![own.clone()]);
        assert!(clean_leg_b(&mut p, "acme/x").is_empty());
        assert_eq!(p["skipped"], json!([]));
        assert_eq!(p["complete"], json!(true));
        // Beside the user's own unknown ref (or repo, or a ref scoped to
        // the candidate): those stay, and the page stays incomplete.
        for other in [
            json!({"reason": "unknown_ref", "scope": {"ref": "refs/heads/nosuch"}}),
            json!({"reason": "unknown_ref", "scope": {"repo": "acme/y"}}),
            json!({"reason": "unknown_ref", "scope": {"repo": "acme/x", "ref": "nosuch"}}),
            json!({"reason": "unknown_ref", "scope": {"repo": "acme/xx"}}),
        ] {
            let mut p = page(vec![own.clone(), other.clone()]);
            clean_leg_b(&mut p, "acme/x");
            assert_eq!(p["skipped"], json!([other.clone()]), "{other}");
            assert_eq!(p["complete"], json!(false), "{other}");
            assert!(skip_shortfall(&p), "{other}");
        }
        // Another request's candidate is not this one's: kept.
        let mut p = page(vec![own.clone()]);
        clean_leg_b(&mut p, "acme/y");
        assert_eq!(p["skipped"], json!([own.clone()]));
        assert_eq!(p["complete"], json!(false));
        // A truncation keeps the page incomplete.
        let mut p = page(vec![own.clone()]);
        p["truncation_reason"] = json!({"kind": "budget"});
        clean_leg_b(&mut p, "acme/x");
        assert_eq!(p["complete"], json!(false));
        // The ambiguous shorthand is returned, never made complete.
        let mut amb = own.clone();
        amb["suggested"]["hint"] = json!(format!("{AMBIGUOUS_HINT}: acme/x/1, acme/x/2"));
        let mut p = page(vec![amb.clone()]);
        assert_eq!(clean_leg_b(&mut p, "acme/x"), vec![amb]);
        assert_eq!(p["complete"], json!(false));
    }

    /// R121 guard: leg B's own `unknown_ref` beside a `refs_unnameable`
    /// entry on an answer that found rows is dropped, and the page is
    /// complete again (the entry is informational there). On a page that
    /// found nothing the server's `complete: false` stays: the page is
    /// not a shortfall of its own (`absence_only`), and the run decides
    /// the absence once, on the rows it kept (R121 review HIGH 3, M1).
    #[test]
    fn leg_b_unnameable_is_a_shortfall_only_on_an_absence() {
        let own = json!({"reason": "unknown_ref", "scope": {"repo": "acme/x"},
            "suggested": {"param": "scope", "hint": "no visible repo with that id"}});
        let un = json!({"reason": "refs_unnameable", "scope": {"repo": "acme/y"}, "count": 2,
            "suggested": {"param": "refs", "hint": "h"}});
        let row = json!({"repo": "acme/y", "ref": "refs/heads/main", "path": "a"});
        let page = |rows: Vec<Value>| {
            json!({"complete": false, "truncation_reason": null, "results": rows,
                "skipped": [own.clone(), un.clone()]})
        };
        let mut p = page(vec![row.clone()]);
        assert!(clean_leg_b(&mut p, "acme/x").is_empty());
        assert_eq!(p["skipped"], json!([un.clone()]));
        assert!(!skip_shortfall(&p), "{p}");
        assert_eq!(p["complete"], json!(true), "{p}");
        let mut p = page(vec![]);
        assert!(clean_leg_b(&mut p, "acme/x").is_empty());
        assert_eq!(p["skipped"], json!([un.clone()]));
        assert!(!skip_shortfall(&p), "{p}");
        assert_eq!(p["complete"], json!(false), "{p}");
        assert!(absence_only(&p), "{p}");
        // A later page of an answer with rows before it is not an absence.
        let mut p = page(vec![]);
        p["before"] = json!(4);
        clean_leg_b(&mut p, "acme/x");
        assert_eq!(p["complete"], json!(true), "{p}");
        // Any other shortfall, or a truncation, is never waived.
        let mut p = page(vec![]);
        p["skipped"] = json!([un.clone(), {"reason": "sync_error", "scope": {"repo": "acme/y"},
            "suggested": {"param": "scope", "hint": "h"}}]);
        assert!(!absence_only(&p), "{p}");
        let mut p = page(vec![]);
        p["skipped"] = json!([un.clone()]);
        p["truncation_reason"] = json!({"kind": "budget"});
        assert!(!absence_only(&p), "{p}");
        // No absence entry: the server's word stands (fail closed).
        let mut p = page(vec![]);
        p["skipped"] = json!([]);
        assert!(!absence_only(&p), "{p}");
    }
}
