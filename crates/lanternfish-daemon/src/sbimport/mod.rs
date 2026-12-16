//! Importer of a Sourcebot configuration file (v3 schema), design
//! `docs/design/sb-import.md`. [`plan`] is the pure core: it reads the
//! input bytes and an [`Answers`] value and returns a [`Plan`] (the
//! lanternfish hosts and branch policies to emit, and one [`Item`] per
//! input item with its class), with no I/O, no environment and no network.
//! [`command`] is `lanternfish-daemon import-sourcebot`: it reads the input
//! and the answers file ([`answers`]), plans, and writes the config, the
//! policy files and the report ([`emit`], [`report`]) after a self-check.
//!
//! The overriding rules hold here: nothing the source did not clearly
//! index is indexed (selections narrow, exclusions widen, unknown filters
//! refuse), nobody reads more (no principals, no grants, permissions
//! always enforced), every loss is an `Item` of class `FalseNegative`, and
//! no input value reaches an error, a pointer or an item unless it passed
//! a validator for its slot.

pub mod answers;
pub mod emit;
pub mod glob;
pub mod letters_table;
pub mod model;
pub mod out;
pub mod read;
pub mod report;
pub mod schema;
mod schema_table;
pub mod sections;
pub mod walk;

mod map_ado;
mod map_bitbucket;
mod map_gerrit;
mod map_git;
mod map_gitea;
mod map_github;
mod map_gitlab;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::http::origin_of;
use lanternfish_scm::policy::{Glob, PolicyDoc, PolicySet};
use serde_json::Value;

use glob::{Flags, PGlob, Pat};

use crate::config::{BbcHostConfig, HostConfig, SyncIdentity};
use crate::github::{GitHubDeployment, GitHubHostConfig, GitHubOrgConfig};

pub use model::{
    Class, ConnOutcome, ConnStatus, Disposition, HostPlan, Item, Need, Plan, WIDENINGS, Widening,
    disposition,
};
use walk::{Node, TokenShape};

// ---- errors -----------------------------------------------------------------

/// What made the whole import fail (exit 1, nothing written).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    TooLarge,
    Bound,
    Syntax,
    Duplicate,
    Version,
    Shape,
    Options,
    /// The file fails Sourcebot's own schema validation (§3.4).
    Schema,
    /// A file-wide widening whose disposition is `Refused` ([`WIDENINGS`]).
    Widening,
    /// The answers file (§9).
    Answers,
}

/// A file-level import error. Its text is fixed text plus sanitised
/// pointers, line and column numbers, or validated version tags (§8.4).
#[derive(Clone, PartialEq, Eq)]
pub struct ImportError {
    kind: ErrorKind,
    msg: String,
}

impl ImportError {
    pub(crate) fn new(kind: ErrorKind, msg: String) -> Self {
        Self { kind, msg }
    }
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl fmt::Debug for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImportError({:?}: {})", self.kind, self.msg)
    }
}

impl std::error::Error for ImportError {}

// ---- options and answers ----------------------------------------------------

/// Where the generated config will point (§2.1).
#[derive(Debug, Clone)]
pub struct Opts {
    /// Absolute: every `file:` secret handle is `<secrets_dir>/<host>.sync`.
    pub secrets_dir: PathBuf,
    /// Absolute: the daemon's `data_dir`.
    pub data_dir: PathBuf,
}

impl Opts {
    pub fn new(secrets_dir: impl Into<PathBuf>) -> Self {
        Self {
            secrets_dir: secrets_dir.into(),
            data_dir: PathBuf::from("/var/lib/lanternfish"),
        }
    }
}

/// Operator-written facts for one connection (§9). Slice 1 builds them in
/// Rust; the TOML reader is slice 2. Every value is checked before use.
#[derive(Debug, Clone, Default)]
pub struct ConnAnswers {
    /// GitHub: organisation login → numeric id.
    pub orgs: BTreeMap<String, i64>,
    /// GitHub: repo owners that are user accounts.
    pub user_owners: Vec<String>,
    /// GitHub: `pat` (default), `fine_grained_pat` or `github_app`.
    pub cred_kind: Option<String>,
    /// GitHub: the App id when no matching `apps[]` entry exists.
    pub app_id: Option<String>,
    /// OD6: consent to the wider listing of the sync identity.
    pub accept_wider_listing: bool,
    /// Gerrit: the account lanternfish signs in as.
    pub username: Option<String>,
    /// Gitea: `gitea` (default) or `forgejo`.
    pub kind: Option<String>,
}

/// All answers, keyed by source type and connection name.
#[derive(Debug, Clone, Default)]
pub struct Answers {
    conns: BTreeMap<(String, String), ConnAnswers>,
}

impl Answers {
    pub fn get(&self, source_type: &str, name: &str) -> Option<&ConnAnswers> {
        self.conns.get(&(source_type.to_string(), name.to_string()))
    }
    /// The answers of one connection, created empty when absent.
    pub fn conn(&mut self, source_type: &str, name: &str) -> &mut ConnAnswers {
        self.conns
            .entry((source_type.to_string(), name.to_string()))
            .or_default()
    }
}

/// `username` and `app_id` answers (§9): at most 256 bytes and a valid
/// [`out::Field::Login`] (printable ASCII, no space; so no control, format,
/// bidirectional or invisible character, §10.4).
pub(crate) fn answer_ok(s: &str) -> bool {
    s.len() <= 256 && out::check_str(out::Field::Login, s).is_ok()
}

/// A GitHub App id (answer or `apps[].id`): at most 256 bytes and a valid
/// [`out::Field::Ident`] (ASCII letters, digits, `_ - . :`).
pub(crate) fn app_id_ok(s: &str) -> bool {
    s.len() <= 256 && out::check_str(out::Field::Ident, s).is_ok()
}

// ---- fixed texts ------------------------------------------------------------

pub(crate) const INLINE_SECRET: &str = "an inline credential is present here; it was not read into \
     any output; rotate it, because it has been stored in a configuration file";
pub(crate) const EMPTY_SELECTION: &str = "the connection selects nothing lanternfish can express \
     (every selection item was dropped, or there was none); an emptied selection is not \
     \"everything\", so the connection is refused";
pub(crate) const UNKNOWN_KEY: &str = "a key this build does not know; it could narrow the \
     connection, so the connection is refused";
pub(crate) const WIDER: &str = "may index more repositories of the same organisation, group or \
     instance than before (lanternfish lists what its sync identity sees); each is still readable \
     only by the people the host lets read it";
pub(crate) const WIDER_WHY: &str = "set accept_wider_listing = true to let lanternfish list every \
     repository its sync identity can see there, which can be more than the source indexed; each \
     stays readable only by the people the host lets read it";
pub(crate) const FORKS_REFUSED: &str = "exclude.forks: lanternfish's adapter for this host kind does \
     not mark forks in its listing, so match.forks = false would exclude nothing and every fork \
     the source excluded would be indexed; the connection is refused (OD24). Remove the key to \
     index forks, or wait for the adapter change";
pub(crate) const TOPICS_REFUSED: &str = "a topic filter has no lanternfish equivalent; dropping it \
     would widen the selection, so the connection is refused";

pub(crate) const NAME_REFUSED: &str = "a name with a character a policy glob cannot hold \
     literally (a glob character, a control, format or other invisible character); it is not \
     indexed";

/// The source types this build reads.
pub(crate) const SOURCE_TYPES: &[&str] = &[
    "github",
    "gitlab",
    "gitea",
    "gerrit",
    "bitbucket",
    "azuredevops",
    "git",
];

// ---- per-connection context -------------------------------------------------

/// The state of one connection while it is mapped.
pub(crate) struct Cx<'a> {
    /// The checked name or `<connection #n>`.
    pub label: String,
    pub ptr: String,
    pub source_type: &'static str,
    pub items: Vec<Item>,
    pub needs: Vec<Need>,
    pub refused: bool,
    pub answers: Option<&'a ConnAnswers>,
    pub apps: &'a [sections::App],
    pub apps_used: BTreeSet<usize>,
    /// Policy patterns generated so far by the whole import (§3.1), shared
    /// by every connection.
    pub work: &'a Cell<usize>,
}

impl<'a> Cx<'a> {
    /// Count `n` policy patterns against the overall bound (§3.1) before
    /// they are built. `false`: the bound is passed; the caller stops, and
    /// `plan` fails the import with a bound error (nothing is written, so
    /// stopping early loses nothing silently).
    pub fn charge(&self, n: usize) -> bool {
        self.work.set(self.work.get().saturating_add(n));
        self.work.get() <= MAX_TOTAL_GLOBS
    }
    fn push(&mut self, ptr: &str, class: Class, text: impl Into<String>) {
        self.items.push(Item {
            conn: Some(self.label.clone()),
            pointer: ptr.to_string(),
            class,
            text: with_direction(class, text.into()),
        });
    }
    pub fn push_class(&mut self, ptr: &str, class: Class, text: impl Into<String>) {
        self.push(ptr, class, text);
    }
    pub fn ok(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::Translated, text);
    }
    pub fn differs(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::Differs, text);
    }
    pub fn not_tr(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::NotTranslated, text);
    }
    pub fn fneg(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::FalseNegative, text);
    }
    pub fn residual(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::Residual, text);
    }
    /// A connection-scoped widening, as [`WIDENINGS`] disposes of it.
    pub fn widening(&mut self, w: Widening, ptr: &str, text: &str) {
        match disposition(w) {
            Disposition::Listed(class) => self.push(ptr, class, text),
            Disposition::Refused => self.refuse(
                ptr,
                format!("{text}; refused (the importer does not write a known widening)"),
            ),
        }
    }
    pub fn secret(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::Secret, text);
    }
    pub fn refuse(&mut self, ptr: &str, text: impl Into<String>) {
        self.push(ptr, Class::Refused, text);
        self.refused = true;
    }
    /// Raise the item at `idx` of this connection's items (an exclusion's
    /// own item, recorded when it was pushed) to `class` when that is more
    /// severe, and append `text`, so the input item still ends in exactly
    /// one class (§4). O(1): the list is never searched. Refused refuses
    /// the connection.
    pub fn raise(&mut self, idx: usize, class: Class, text: &str) {
        let rank = |c: Class| match c {
            Class::Refused => 3,
            Class::FalseNegative => 2,
            Class::PossibleFalseNegative => 1,
            _ => 0,
        };
        let it = &mut self.items[idx];
        if rank(class) > rank(it.class) {
            it.class = class;
        }
        it.text.push_str("; ");
        it.text.push_str(text);
        if class == Class::Refused {
            self.refused = true;
        }
    }
    /// Record a missing answer; the connection is held.
    pub fn need(&mut self, key: String, why: &'static str) {
        if !self.needs.iter().any(|n| n.key == key) {
            self.needs.push(Need {
                conn: self.label.clone(),
                source_type: self.source_type,
                key,
                why,
            });
        }
    }
    /// OD6: a selection the source bounded by its reader token.
    pub fn wider(&mut self, ptr: &str) {
        if self.answers.is_some_and(|a| a.accept_wider_listing) {
            self.differs(ptr, WIDER);
        } else {
            self.need("accept_wider_listing".into(), WIDER_WHY);
        }
    }
    /// Refuse every key of `n` outside `allowed`.
    pub fn unknown(&mut self, n: &Node<'a>, allowed: &[&str]) {
        for p in n.unknown_keys(allowed) {
            self.refuse(&p, UNKNOWN_KEY);
        }
    }
    /// A list of strings; a wrong type refuses the connection.
    pub fn strs(&mut self, n: Option<Node<'a>>) -> Vec<(String, &'a str)> {
        let Some(n) = n else {
            return Vec::new();
        };
        let Some(arr) = n.arr() else {
            self.refuse(&n.ptr, "expected a list of strings");
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in arr {
            match e.str() {
                // Refused with the source's reaction by `empty_entries`.
                Some("") => {}
                Some(s) => out.push((e.ptr.clone(), s)),
                None => self.refuse(&e.ptr, "expected a string"),
            }
        }
        out
    }
    /// A boolean (absent: false); a wrong type refuses the connection.
    pub fn flag(&mut self, n: Option<Node<'a>>) -> bool {
        match n {
            None => false,
            Some(n) => n.bool().unwrap_or_else(|| {
                self.refuse(&n.ptr, "expected true or false");
                false
            }),
        }
    }
    /// An object whose keys are all in `allowed`; a wrong type or an
    /// unknown key refuses the connection.
    pub fn sub(&mut self, n: Option<Node<'a>>, allowed: &[&str]) -> Option<Node<'a>> {
        let n = n?;
        if n.obj().is_none() {
            self.refuse(&n.ptr, "expected an object");
            return None;
        }
        self.unknown(&n, allowed);
        Some(n)
    }
}

// ---- names, URLs, tokens ----------------------------------------------------

/// One path segment of the conservative charset `[A-Za-z0-9._-]` (§5.1.1).
pub(crate) fn plain_seg(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A `/`-separated path of [`plain_seg`] segments.
pub(crate) fn plain_path(s: &str) -> bool {
    s.len() <= 512 && s.split('/').all(plain_seg)
}

/// Case-insensitive grouping keeping the first spelling met (§5.1.1).
pub(crate) fn group(list: &mut Vec<String>, s: &str) -> String {
    if let Some(x) = list.iter().find(|x| x.eq_ignore_ascii_case(s)) {
        return x.clone();
    }
    list.push(s.to_string());
    s.to_string()
}

/// A parsed https URL (§5.1.2).
pub(crate) struct Url {
    /// `https://host[:port]`, lowercased (from `origin_of`).
    pub origin: String,
    /// `host[:port]`, lowercased.
    pub authority: String,
    /// The path without a trailing `/` (`""` for none); not yet validated.
    pub path: String,
}

impl Url {
    /// The authority, and the hostname without a port when there is one
    /// (used for the GitHub App `deploymentHostname` match).
    pub fn hosts(&self) -> Vec<String> {
        let mut v = vec![self.authority.clone()];
        if let Some((h, _)) = self.authority.rsplit_once(':')
            && !h.contains(']')
        {
            v.push(h.to_string());
        }
        v
    }
    /// The hostname without a port.
    pub fn hostname(&self) -> String {
        self.hosts().last().cloned().unwrap_or_default()
    }
}

/// Where a URL string may carry a credential (§5.1.2, §8.3): userinfo
/// before the host, or a query string. Any scheme. Reads the string only
/// to find the separators; never returns or echoes any part of it.
fn url_credential(s: &str) -> Option<&'static str> {
    let (_, rest) = s.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        Some("a URL with userinfo (a credential) is refused")
    } else if tail.contains('?') {
        Some("a URL with a query string is refused (it may carry a credential)")
    } else {
        None
    }
}

/// Report a credential-bearing URL at `n` as an inline secret by location
/// (§8.3) and return the refusal text for it; `None` when the value is not
/// a string or carries no credential. The value is never echoed.
pub(crate) fn url_secret(cx: &mut Cx<'_>, n: &Node<'_>) -> Option<&'static str> {
    let why = url_credential(n.str()?)?;
    cx.secret(&n.ptr, INLINE_SECRET);
    Some(why)
}

/// Parse an `https://` URL. Userinfo or a query is an inline secret by
/// location, whatever the scheme; it, `http://`, a fragment, an invalid
/// host or (unless `allow_path`) a path refuse the connection. Never
/// echoes the input.
pub(crate) fn https_url(cx: &mut Cx<'_>, n: &Node<'_>, allow_path: bool) -> Option<Url> {
    let Some(s) = n.str() else {
        cx.refuse(&n.ptr, "expected a URL string");
        return None;
    };
    if let Some(why) = url_secret(cx, n) {
        cx.refuse(&n.ptr, why);
        return None;
    }
    if s.len() > 2048 || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        cx.refuse(
            &n.ptr,
            "the URL is too long or contains spaces or control characters",
        );
        return None;
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        cx.refuse(&n.ptr, "not a URL");
        return None;
    };
    if scheme.eq_ignore_ascii_case("http") {
        cx.refuse(
            &n.ptr,
            "plain http is refused (lanternfish talks to hosts over https only); use the \
             instance's https origin if it serves one",
        );
        return None;
    }
    if !scheme.eq_ignore_ascii_case("https") {
        cx.refuse(&n.ptr, "not an https URL");
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let tail = &rest[end..];
    if tail.contains('#') {
        cx.refuse(&n.ptr, "a URL with a fragment is refused");
        return None;
    }
    let Some(origin) = origin_of(s).filter(|o| o.starts_with("https://")) else {
        cx.refuse(&n.ptr, "the URL's host is not valid");
        return None;
    };
    let path = tail.trim_end_matches('/').to_string();
    if !allow_path && !path.is_empty() {
        cx.refuse(
            &n.ptr,
            "a URL with a path is not supported for this connection type (give the bare origin)",
        );
        return None;
    }
    let authority = origin["https://".len()..].to_string();
    Some(Url {
        origin,
        authority,
        path,
    })
}

/// Describe a Token reference without reading it (§8.2); an inline value
/// is a Secret item by location (§8.3).
pub(crate) fn token(cx: &mut Cx<'_>, n: Option<Node<'_>>) -> (String, String) {
    let Some(n) = n else {
        return (
            "none (the source read public repositories only)".into(),
            cx.ptr.clone(),
        );
    };
    let desc = match walk::token_shape(&n) {
        TokenShape::Env(Some(name)) => format!("environment variable {name}"),
        TokenShape::Env(None) => "an environment variable (its name is not shown)".into(),
        TokenShape::Gcp(Some(r)) => format!("Google Cloud secret {r}"),
        TokenShape::Gcp(None) => "a Google Cloud secret (its name is not shown)".into(),
        TokenShape::Inline => {
            cx.secret(&n.ptr, INLINE_SECRET);
            "an inline credential (not read)".into()
        }
    };
    (desc, n.ptr.clone())
}

/// What the source matches a host kind's exclusion patterns against, and
/// how lanternfish's repository path relates to it (§5.1.5, "Verified
/// dialect"; measured and read for Sourcebot v5.1.16 only). The source is
/// case-sensitive everywhere; the policy ignores case only where
/// lanternfish's path may be spelled in another case than the string the
/// source compares:
/// - GitHub (`full_name`): lanternfish's owner is the configured login,
///   which may differ in case from the canonical one; ignore case;
/// - Gitea and Forgejo (`full_name`), GitLab (`path_with_namespace`),
///   Gerrit (the project name), Azure DevOps (`project/repo`): lanternfish
///   takes the path from the same API field; case kept;
/// - Bitbucket Cloud (`workspace/PROJECTKEY/slug`): lanternfish's
///   workspace is the configured slug and it has no project key; ignore
///   case and drop the key.
///
/// Azure DevOps project patterns use [`ado_project_target`].
pub(crate) fn target(kind: &str) -> glob::Target {
    let base = glob::Target {
        depth: Some(2),
        min: 1,
        max: None,
        drop_middle: false,
        project: false,
        ignore_case: false,
        dot_names: true,
    };
    match kind {
        "github" => glob::Target {
            ignore_case: true,
            ..base
        },
        "gitlab" => glob::Target {
            depth: None,
            min: 2,
            max: Some(21),
            ..base
        },
        "gerrit" => glob::Target {
            depth: None,
            ..base
        },
        "bbc" => glob::Target {
            depth: Some(3),
            drop_middle: true,
            ignore_case: true,
            ..base
        },
        "ado_services" | "ado_server" => glob::Target {
            dot_names: false,
            ..base
        },
        // Gitea, Forgejo.
        _ => base,
    }
}

/// An Azure DevOps `exclude.projects` pattern: matched against the project
/// name alone; every repository of a matching project is excluded.
pub(crate) fn ado_project_target() -> glob::Target {
    glob::Target {
        depth: Some(1),
        project: true,
        ..target("ado_services")
    }
}

/// Fixed text of an EXACT exclusion's item.
pub(crate) const EXCL_EXACT: &str = "exclusion translated exactly: the policy globs match the same \
     repositories as the pattern does in the source (the dialect measured for Sourcebot v5.1.16)";
/// Fixed text of an exclusion that is inexact only through letter case.
pub(crate) const EXCL_CASE: &str = "exclusion translated exactly except for letter case: the policy \
     ignores case because lanternfish's name may be spelled in another case than the host's \
     canonical name; it is listed in the connection's letter-case possible false negative";
/// Fixed text of an exclusion that is inexact only through dot names.
pub(crate) const EXCL_DOT: &str = "exclusion translated exactly except for names starting with a \
     dot: a wildcard at the start of a segment also matches them, which the source's does not; it \
     is listed in the connection's dot-name possible false negative";
/// Fixed text of an exclusion that is inexact only through letter case and
/// dot names.
pub(crate) const EXCL_CASE_DOT: &str = "exclusion translated exactly except for letter case and \
     names starting with a dot; it is listed in the connection's letter-case and dot-name possible \
     false negatives";
/// Fixed text of an INEXACT exclusion's item until its host is finalized.
pub(crate) const EXCL_INEXACT: &str =
    "exclusion translated to cover every repository the pattern matches in the source";
/// Fixed text of a dead exclusion (§5.1.5): nothing is emitted for it.
pub(crate) const EXCL_DEAD: &str = "dead pattern: it can never match the name the source compares \
     on this host kind (for example a hostname or organization prefix, or a segment count the \
     names never have), so the source excluded nothing with it and nothing is excluded here; \
     check whether the pattern meant something else";

/// The refusal text of a pattern outside the grammar (§5.1.5): names the
/// construct, never the pattern.
pub(crate) fn grammar_refusal(why: &str) -> String {
    format!(
        "an exclusion pattern uses {why}, which this importer does not translate (it accepts only \
         the pattern grammar of design 5.1.5); dropping it would index what the source excluded"
    )
}

/// Whether an exclusion's only reasons to be inexact are letter case and
/// dot names, which are reported once per host, not per exclusion.
pub(crate) fn host_level_only(reasons: &[&str]) -> bool {
    !reasons.is_empty()
        && reasons
            .iter()
            .all(|r| *r == glob::R_CASE || *r == glob::R_DOT)
}

/// The item text of a translated exclusion by its reasons.
pub(crate) fn excl_text(reasons: &[&str]) -> &'static str {
    if reasons.is_empty() {
        EXCL_EXACT
    } else if host_level_only(reasons) {
        match (
            reasons.contains(&glob::R_CASE),
            reasons.contains(&glob::R_DOT),
        ) {
            (true, true) => EXCL_CASE_DOT,
            (true, false) => EXCL_CASE,
            _ => EXCL_DOT,
        }
    } else {
        EXCL_INEXACT
    }
}

/// Exclusion patterns, translated (§5.1.5) into `d.excl`, each recorded in
/// `d.excl_src` with its exactness; an uncoverable one refuses the
/// connection, a dead one is named and emits nothing. The item is Differs
/// here; an INEXACT one becomes a possible false negative when its host is
/// finalized ([`exclusion_report`]).
pub(crate) fn exclusions(
    cx: &mut Cx<'_>,
    pats: &[(String, &str)],
    t: &glob::Target,
    d: &mut Draft,
) {
    let mut out = BTreeSet::new();
    for (p, s) in pats {
        // Past the overall bound (§3.1) no further work is done.
        if !cx.charge(0) {
            return;
        }
        let pat = match Pat::check(s) {
            Ok(pat) => pat,
            Err(why) => {
                cx.refuse(p, grammar_refusal(why));
                continue;
            }
        };
        // The overall bound (§3.1): one pattern before fitting, counted
        // before the translation.
        let alts = 1;
        if !cx.charge(alts) {
            return;
        }
        match glob::exclusion(&pat, t) {
            Ok(gs) if gs.is_empty() => cx.not_tr(p, EXCL_DEAD),
            Ok(gs) => {
                if !cx.charge(gs.len().saturating_sub(alts)) {
                    return;
                }
                let reasons = glob::inexact_reasons(&pat, t);
                cx.differs(p, excl_text(&reasons));
                d.excl_src.push(ExclSrc {
                    item: cx.items.len() - 1,
                    globs: gs.clone(),
                    written: vec![pat],
                    fold: t.ignore_case,
                    unit: None,
                    unknown_key: false,
                    reasons,
                });
                out.extend(gs);
            }
            Err(why) => cx.refuse(
                p,
                format!(
                    "an exclusion pattern cannot be covered by a policy glob ({why}); dropping it \
                     would index what the source excluded"
                ),
            ),
        }
    }
    d.excl.extend(out);
    d.excl.sort();
    d.excl.dedup();
}

/// One exclusion pattern as it applies to one host (§5.1.5), kept to tell
/// what its translation excludes beyond the pattern in the source.
#[derive(Debug, Clone)]
pub(crate) struct ExclSrc {
    /// The index of the pattern's one item in the connection's items.
    pub item: usize,
    /// Its globs on this host.
    pub globs: Vec<PGlob>,
    /// The source's pattern.
    pub written: Vec<Pat>,
    /// Bitbucket Cloud: the source's string is `workspace/KEY/slug` and
    /// lanternfish's path lacks the key, so the path is read with a key no
    /// literal or class of the pattern matches (only `*`, `?` and
    /// `**` do). A pattern naming a project then intends no repository of
    /// the workspace for certain: a loss through the dropped key is a
    /// definite one, and a whole workspace lost this way refuses the
    /// connection, as an emptied selection does.
    pub unknown_key: bool,
    /// Compare with ASCII case folded: lanternfish's path may be spelled
    /// in another case than the source's string ([`glob::Target`]).
    pub fold: bool,
    /// How many leading segments of a repo path the pattern names (an
    /// Azure DevOps project 1, a repo 2); `None`: the whole path.
    pub unit: Option<usize>,
    /// Why its globs may match more than the pattern
    /// ([`glob::inexact_reasons`]); empty: EXACT.
    pub reasons: Vec<&'static str>,
}

/// The project key read into a Bitbucket Cloud path ([`ExclSrc::unknown_key`]):
/// a control character, which no grammar-valid literal or class matches.
const BBC_KEY: &str = "\u{1}";

impl ExclSrc {
    /// Whether the source's pattern matches the repo path (the measured
    /// dialect, [`glob::source_matches`]).
    fn intends(&self, path: &str) -> bool {
        let mut name = match self.unit {
            Some(n) => path.split('/').take(n).collect::<Vec<_>>().join("/"),
            None => path.to_string(),
        };
        if self.unknown_key
            && let Some((ws, rest)) = name.split_once('/')
        {
            name = format!("{ws}/{BBC_KEY}/{rest}");
        }
        self.written
            .iter()
            .any(|w| glob::source_matches(w, &name, self.fold))
    }
}

// ---- revisions --------------------------------------------------------------

/// The translated `revisions` of a connection: its `refs.include` and
/// `refs.max_refs`.
#[derive(Debug, Clone)]
pub(crate) struct Revs {
    pub conn: Vec<PGlob>,
    pub max_refs: Option<usize>,
}

impl Default for Revs {
    fn default() -> Self {
        Self {
            conn: vec![PGlob::default_ref()],
            max_refs: None,
        }
    }
}

/// The source's cap on the revisions of one repository (v5.1.16): the
/// default branch, matching branches and matching tags together.
pub(crate) const SOURCE_MAX_REVISIONS: usize = 64;

/// Fixed text: the 64-revision cut with branch patterns only.
pub(crate) const CAP_BRANCHES: &str = "the source indexes at most 64 revisions per repository: \
     the default branch, then the matching branches newest first by committer date; the generated \
     policy keeps 64 the same way (refs.max_refs = 64: the default branch, then the newest by tip \
     commit time). They differ only where lanternfish's tip time is not git's committer date, or \
     on equal dates";
/// Fixed text: the 64-revision cut with tag patterns.
pub(crate) const CAP_TAGS: &str = "likely widening (OD8, owner decision pending): the source \
     indexes at most 64 revisions per repository and fills them in order (the default branch, the \
     matching branches newest committer date first, then the matching tags newest creator date \
     first), so tags are dropped first. The generated policy also keeps 64 (refs.max_refs = 64) \
     but orders branches and tags together by tip time, so in any repository where more than 64 \
     refs match (for example more than about 63 tags matching v*) it is likely to index tags the \
     source dropped in place of older branches the source kept. A policy file cannot order \
     branches before tags; to match the source exactly, index tags in a separate policy by hand";
/// Fixed text: the 64-revision cut where the generated policy cannot keep
/// it (Gerrit, D78: a ref cap is refused on a host with per-ref read).
pub(crate) const CAP_REFUSED: &str = "indexes more than the source: 64-revision cut: the \
     source indexes at most 64 revisions per repository (the default branch, the matching \
     branches newest committer date first, then the matching tags newest creator date first). \
     The generated policy has no cap, because a ref cap is refused on a gerrit host (a reader may \
     see only some of a repository's refs, and a cap counts every ref; threat model P24), so in \
     any repository where more than 64 refs match it indexes every matching ref, more than the \
     source. Who can read each ref is unchanged. To bound the index, narrow the branch and tag \
     patterns or set refs.active_within by hand";
/// Fixed text: ambiguous short names.
pub(crate) const AMBIGUOUS_REFS: &str = "possible widening: the source matches its patterns \
     against git's short ref names, and git lengthens a short name that would be ambiguous: a \
     branch and a tag both named X become heads/X and tags/X, and a branch named tags/X next to a \
     tag X becomes heads/tags/X (the tag stays X; measured with git 2.56.1). A branch pattern \
     written for the plain name (X, *, tags/*) then does not match that branch in the source, and \
     a tag pattern X does not match tags/X, while the generated policy matches refs/heads/X, \
     refs/tags/X and refs/heads/tags/X and indexes them. A policy cannot see whether the other ref exists; rename \
     one of the refs to make them agree";

/// Translate branch and tag patterns into `refs.include` (the source's
/// short-name match, measured for v5.1.16). Each source pattern is
/// reported once (memoised).
struct RefTr {
    memo: BTreeMap<(bool, String), Vec<PGlob>>,
}

impl RefTr {
    fn one(&mut self, cx: &mut Cx<'_>, tag: bool, ptr: &str, p: &str) -> Vec<PGlob> {
        if let Some(v) = self.memo.get(&(tag, p.to_string())) {
            return v.clone();
        }
        let prefix = if tag { "refs/tags/" } else { "refs/heads/" };
        // A pattern outside the grammar is dropped and named: dropping a
        // ref pattern only narrows (rule 2), and the item names it (rule 1).
        let v = match Pat::check(p).and_then(|pat| glob::ref_glob(prefix, &pat)) {
            Ok(v) => {
                cx.ok(
                    ptr,
                    "revision pattern -> refs.include (the source matches the short ref name, \
                     the policy the same name under refs/heads/ or refs/tags/)",
                );
                v
            }
            Err(why) => {
                cx.fneg(
                    ptr,
                    format!(
                        "revision pattern not translated ({why}); the refs it matches are not \
                         indexed"
                    ),
                );
                Vec::new()
            }
        };
        self.memo.insert((tag, p.to_string()), v.clone());
        v
    }

    fn include(
        &mut self,
        cx: &mut Cx<'_>,
        branches: &[(String, &str)],
        tags: &[(String, &str)],
    ) -> Vec<PGlob> {
        let mut v = vec![PGlob::default_ref()];
        for (tag, list) in [(false, branches), (true, tags)] {
            for (p, s) in list {
                for g in self.one(cx, tag, p, s) {
                    if !v.contains(&g) {
                        v.push(g);
                    }
                }
            }
        }
        v
    }
}

/// The refusal of a feature this importer version does not translate
/// (design §1, "Version 1 scope").
pub(crate) const V1_UNSUPPORTED: &str = "not supported by this importer version; write this rule \
     by hand in the generated policy file";

/// Read `revisions` (§5.1.4): the connection's branch and tag filters.
/// Per-repository `overrides`, in every mode, refuse the connection
/// (version 1 scope): skipping one could both lose refs the source indexed
/// and give a repository refs the source never gave it, and a partial
/// translation would do the same.
///
/// `kind` is the host kind the connection becomes: where a ref cap is not
/// allowed (`!policy::ref_caps_apply(kind)`, Gerrit, D78) the source's
/// 64-revision cut is not kept and is named as a widening instead.
pub(crate) fn revisions<'a>(
    cx: &mut Cx<'a>,
    n: Option<Node<'a>>,
    kind: lanternfish_scm::caps::HostKind,
) -> Revs {
    let mut revs = Revs::default();
    let Some(n) = cx.sub(n, &["branches", "tags", "overrides"]) else {
        cx.ok(
            &cx.ptr.clone(),
            "no revisions: the default branch only, as the source; one policy line \
             (refs.include = []) turns on every branch and tag (OD7)",
        );
        return revs;
    };
    let mut tr = RefTr {
        memo: BTreeMap::new(),
    };
    let cb = cx.strs(n.get("branches"));
    let ct = cx.strs(n.get("tags"));
    revs.conn = tr.include(cx, &cb, &ct);
    // The source's 64-revision cut (§5.1.4): kept as a count; reproduced
    // exactly only with branch patterns. Not kept where a cap is refused
    // (D78): every matching ref is indexed, a named widening.
    if revs.conn.len() > 1 {
        let tags = tr.memo.iter().any(|((tag, _), v)| *tag && !v.is_empty());
        if !lanternfish_scm::policy::ref_caps_apply(kind) {
            cx.widening(Widening::UncappedRevisions, &n.ptr, CAP_REFUSED);
        } else if tags {
            revs.max_refs = Some(SOURCE_MAX_REVISIONS);
            cx.widening(Widening::TagCut, &n.ptr, CAP_TAGS);
        } else {
            revs.max_refs = Some(SOURCE_MAX_REVISIONS);
            cx.residual(&n.ptr, CAP_BRANCHES);
        }
        cx.widening(Widening::AmbiguousRefs, &n.ptr, AMBIGUOUS_REFS);
    }
    if let Some(o) = n.get("overrides") {
        match o.arr() {
            Some(list) if list.is_empty() => {
                cx.ok(&o.ptr, "no overrides");
            }
            Some(list) => {
                for e in list {
                    cx.refuse(
                        &e.ptr,
                        format!("a per-repository revision override is {V1_UNSUPPORTED}"),
                    );
                }
            }
            None => cx.refuse(&o.ptr, format!("revisions.overrides is {V1_UNSUPPORTED}")),
        }
    }
    revs
}

// ---- drafts and policies ----------------------------------------------------

/// A sync identity to emit (§5.1.3).
#[derive(Debug, Clone)]
pub(crate) struct Cred {
    pub cred_kind: String,
    pub username: Option<String>,
    pub scopes: Vec<String>,
    /// What lanternfish needs (fixed text, `OG§2.2`).
    pub need_text: &'static str,
    /// The source's reference, described (§8.2).
    pub desc: String,
    pub ptr: String,
}

/// GitHub specifics.
#[derive(Debug, Clone)]
pub(crate) struct GhDraft {
    pub server: bool,
    pub orgs: Vec<(String, i64)>,
    pub app_id: Option<String>,
}

/// A host before its id is allocated.
#[derive(Debug, Clone)]
pub(crate) struct Draft {
    pub base_id: String,
    pub kind: &'static str,
    pub base_url: String,
    pub cred: Option<Cred>,
    pub github: Option<GhDraft>,
    pub bbc_workspaces: Option<Vec<String>>,
    /// `None`: everything (an explicit source statement, §5.1.1).
    pub sel: Option<Vec<PGlob>>,
    pub excl: Vec<PGlob>,
    /// Each exclusion pattern behind `excl`, for [`exclusion_report`].
    pub excl_src: Vec<ExclSrc>,
    pub forks_excl: bool,
    pub archived_excl: bool,
    pub revs: Revs,
}

impl Draft {
    pub fn new(base_id: String, kind: &'static str, base_url: String) -> Self {
        Self {
            base_id,
            kind,
            base_url,
            cred: None,
            github: None,
            bbc_workspaces: None,
            sel: None,
            excl: Vec::new(),
            excl_src: Vec::new(),
            forks_excl: false,
            archived_excl: false,
            revs: Revs::default(),
        }
    }
}

/// Generated policies per host **[T]**.
pub const MAX_POLICIES: usize = 20_000;

/// Policy patterns (globs) the whole import may generate, across every
/// host **[T]** (§3.1). Checked before the work from a lower bound, again
/// after each connection, and on the finished plan.
pub const MAX_TOTAL_GLOBS: usize = 200_000;

/// Bytes of policy patterns the whole import may generate **[T]** (§3.1).
pub const MAX_TOTAL_GLOB_BYTES: usize = 16 << 20;

fn total_bound(what: String) -> ImportError {
    ImportError::new(
        ErrorKind::Bound,
        format!(
            "{what}; the bound is {MAX_TOTAL_GLOBS} patterns and {MAX_TOTAL_GLOB_BYTES} bytes \
             across all hosts. Nothing was written: split the configuration, or narrow its \
             exclusions (on Azure DevOps every exclusion applies to every organization)"
        ),
    )
}

/// An estimate of the policy patterns the input's exclusions generate
/// (§3.1): one pattern per host it applies to; on Azure DevOps every exclusion applies to every selected
/// organization (the source's string has no organization part). Computed
/// from the input alone, before any translation; a pattern that turns out
/// dead yields nothing, so the work count is the bound that decides.
fn glob_lower_bound(conns: &Node<'_>) -> usize {
    let mut total: usize = 0;
    for (_, _, c) in conns.entries() {
        let strs = |n: Option<Node<'_>>| -> Vec<String> {
            n.and_then(|n| n.arr())
                .unwrap_or_default()
                .iter()
                .filter_map(|x| x.str().map(str::to_string))
                .collect()
        };
        let ty = c.get("type").and_then(|t| t.str());
        let ado = ty == Some("azuredevops");
        let orgs: BTreeSet<String> = if ado {
            let mut o: BTreeSet<String> = strs(c.get("orgs"))
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            for k in [strs(c.get("projects")), strs(c.get("repos"))] {
                o.extend(
                    k.iter()
                        .filter_map(|s| s.split('/').next())
                        .map(str::to_ascii_lowercase),
                );
            }
            o
        } else {
            BTreeSet::new()
        };
        let Some(e) = c.get("exclude") else { continue };
        for (_, _, list) in e.entries() {
            let factor = if ado { orgs.len().max(1) } else { 1 };
            let n = strs(Some(list)).len();
            total = total.saturating_add(n.saturating_mul(factor));
        }
    }
    total
}

/// Patterns and bytes of policy patterns in drafts (selection and
/// exclusions; refs are bounded per connection).
fn draft_globs(drafts: &[Draft]) -> (usize, usize) {
    let mut n = 0;
    let mut b = 0;
    for d in drafts {
        for g in d.sel.iter().flatten().chain(&d.excl).chain(&d.revs.conn) {
            n += 1;
            b += g.len();
        }
    }
    (n, b)
}

fn default_only() -> Vec<PGlob> {
    vec![PGlob::default_ref()]
}

/// The policy document of one host (§5.1.4).
pub(crate) fn build_policy(host: &str, d: &Draft) -> PolicyDoc {
    let all = vec![PGlob::all()];
    let (forks, archived) = (!d.forks_excl, !d.archived_excl);
    let fl = |forks, archived, ignore_case, skip_repo| Flags {
        forks,
        archived,
        ignore_case,
        skip_repo,
        max_refs: None,
    };
    let mut p = Vec::new();
    if let Some(sel) = &d.sel {
        p.push(glob::policy_spec(
            "sb-not-selected".into(),
            host,
            &all,
            sel,
            fl(true, true, false, true),
            &default_only(),
        ));
    }
    if !d.excl.is_empty() {
        p.push(glob::policy_spec(
            "sb-excluded".into(),
            host,
            &d.excl,
            &[],
            fl(true, true, target(d.kind).ignore_case, true),
            &default_only(),
        ));
    }
    p.push(glob::policy_spec(
        "sb-selected".into(),
        host,
        &all,
        &[],
        Flags {
            max_refs: d.revs.max_refs,
            ..fl(forks, archived, false, false)
        },
        &d.revs.conn,
    ));
    p.push(glob::policy_spec(
        "sb-rest".into(),
        host,
        &all,
        &[],
        fl(true, true, false, true),
        &default_only(),
    ));
    glob::policy_doc(p)
}

/// Host ids (§5.1.1): lowercased, `[a-z0-9_-]` only, at most 64 bytes
/// (55 bytes, `-`, 8 hex digits of BLAKE3 when longer), unique with
/// `-2`, `-3`, … in allocation order.
#[derive(Debug, Default)]
pub(crate) struct Ids {
    used: BTreeSet<String>,
}

impl Ids {
    pub fn alloc(&mut self, base: &str) -> String {
        let mut b: String = base
            .bytes()
            .map(|c| {
                let c = c.to_ascii_lowercase();
                if c.is_ascii_alphanumeric() || c == b'-' || c == b'_' {
                    c as char
                } else {
                    '-'
                }
            })
            .collect();
        if b.is_empty() {
            b = "host".into();
        }
        if b.len() > 64 {
            let h = blake3::hash(base.as_bytes()).to_hex();
            b = format!("{}-{}", &b[..55], &h.as_str()[..8]);
        }
        let mut id = b.clone();
        let mut k = 2;
        while self.used.contains(&id) {
            let suf = format!("-{k}");
            id = format!("{}{suf}", &b[..b.len().min(64 - suf.len())]);
            k += 1;
        }
        self.used.insert(id.clone());
        id
    }
}

/// The secret file of a host.
pub(crate) fn secret_path(opts: &Opts, id: &str) -> PathBuf {
    opts.secrets_dir.join(format!("{id}.sync"))
}

/// "Every repository" of a host selected whole, as the path shapes of its
/// kind (§0): projects nest on GitLab and Gerrit.
fn everything(kind: &str) -> Vec<PGlob> {
    let depths: &[usize] = match kind {
        "gitlab" => &[2, 3, 4],
        "gerrit" => &[1, 2, 3],
        _ => &[2],
    };
    depths.iter().map(|&n| PGlob::stars(n)).collect()
}

/// A path segment made of one character that no exclusion glob or pattern
/// of the draft contains (ASCII case folded), so a glob segment matches it
/// only where the segment is all wildcards.
fn fresh_segment(d: &Draft) -> String {
    let used: BTreeSet<char> = d
        .excl_src
        .iter()
        .flat_map(|e| {
            e.globs
                .iter()
                .map(|g| &**g)
                .chain(e.written.iter().map(Pat::as_str))
        })
        .flat_map(|s| s.chars())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let c = "qzxjkvwy0123456789_"
        .chars()
        .find(|c| !used.contains(c))
        .unwrap_or('q');
    std::iter::repeat_n(c, 9).collect()
}

/// A selection glob as one concrete path standing for all its repos: each
/// segment with a `*` (and each `**`) becomes [`fresh_segment`] text.
fn fresh_probe(sel: &str, fresh: &str) -> String {
    sel.split('/')
        .map(|s| if s.contains('*') { fresh } else { s })
        .collect::<Vec<_>>()
        .join("/")
}

/// Config-derived text for a report item (§8.4): `host:name` when both
/// pass `walk::echo_safe` (with `*` the only character added), else a
/// fixed placeholder.
fn shown_name(id: &str, name: &str) -> String {
    let safe = |s: &str| walk::echo_safe(&s.replace('*', "x"));
    if safe(id) && safe(name) {
        format!("{id}:{name}")
    } else {
        "(a name not shown: it holds characters the report does not echo)".into()
    }
}

/// Names listed per report item; the rest are counted.
const NAMES_SHOWN: usize = 10;
/// Exclusions checked per selection item for a reading as written before
/// a loss is no longer called definite (it stays a possible one).
const WRITTEN_CHECKS: usize = 16;

/// Fixed text: what an exclusion's translation adds (§5.1.5).
const WIDENED: &str = "as translated (? and [ ] as *, a Bitbucket project part dropped, letter case ignored where lanternfish's name may be \
     spelled differently, a leading wildcard also matching dot names)";

fn listed(names: &[String], total: usize) -> String {
    let mut t = names.join(", ");
    if total > names.len() {
        t.push_str(&format!(" and {} more", total - names.len()));
    }
    t
}

/// The report of a host's exclusions (§5.1.5), sound by construction:
///
/// - Every INEXACT exclusion ([`glob::inexact_reasons`]) becomes a False
///   negative that says the generated config may exclude more than the
///   source, shows its generated globs and names the selection items it
///   could affect: those whose first segment equals (ASCII case folded) a
///   glob's literal first segment, every item whose own first segment is a
///   wildcard, and every item when a glob starts with a wildcard.
/// - Definite losses are named where a keyed lookup proves them: a
///   selection item equal (folded) to an exclusion glob, or every item when
///   a glob covers the whole host (it matches the host's [`everything`]
///   shapes as fresh text), that no exclusion as written matches (checked
///   against the covering exclusion and at most [`WRITTEN_CHECKS`] others
///   sharing the item's first segment; past that, the loss stays a possible
///   one). When every selection item of the host is lost this way, the item
///   is Refused and the connection with it, as an emptied selection is
///   (§5.1.1).
///
/// Work is linear in the size of the config: with `S` selection items, `E`
/// exclusions and at most 64 globs per exclusion, the maps take `O(S + 64E)`
/// entries, each selection item does one lookup and at most
/// `1 + WRITTEN_CHECKS` source-reading matches, and each exclusion does at most
/// 64 bucket lookups and lists at most [`NAMES_SHOWN`] names per list. Each
/// match is `O(|pattern| * |name|)` with both bounded by the 512-byte glob
/// limit ([`glob::source_matches`]); the policy matcher only ever sees the
/// short fresh-text shapes. Returns whether the connection was refused.
fn exclusion_report(cx: &mut Cx<'_>, d: &Draft, id: &str) -> bool {
    if d.excl_src.is_empty() {
        return false;
    }
    let fresh = fresh_segment(d);
    let first = |g: &str| g.split('/').next().unwrap_or_default().to_ascii_lowercase();
    let sel: Vec<String> = d
        .sel
        .clone()
        .unwrap_or_else(|| everything(d.kind))
        .iter()
        .map(|g| g.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // Selection items by folded first segment; those whose first segment
    // is a wildcard.
    let mut bucket: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut wild_items: Vec<usize> = Vec::new();
    for (i, s) in sel.iter().enumerate() {
        let f = first(s);
        if f.contains('*') {
            wild_items.push(i);
        } else {
            bucket.entry(f).or_default().push(i);
        }
    }
    // Exclusion globs (folded where the policy ignores case) to the
    // exclusions that produced them; the
    // exclusions whose as-written first segment is literal, by it, and
    // those whose is not.
    let fold = target(d.kind).ignore_case;
    let key = |g: &str| {
        if fold {
            g.to_ascii_lowercase()
        } else {
            g.to_string()
        }
    };
    let mut by_glob: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut written_by_first: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut written_wild: Vec<usize> = Vec::new();
    for (k, e) in d.excl_src.iter().enumerate() {
        for g in &e.globs {
            by_glob.entry(key(g)).or_default().push(k);
        }
        for w in e.written.iter().map(Pat::as_str) {
            let f = first(w);
            if f.contains(['*', '?', '[', '{']) {
                written_wild.push(k);
                continue;
            }
            written_by_first.entry(f).or_default().push(k);
        }
    }
    // A glob that covers the whole host: it matches every shape of the
    // kind with fresh text in every segment (so every segment is all
    // wildcards, and a `**` makes it unbounded).
    let shapes: Vec<String> = everything(d.kind)
        .iter()
        .map(|s| fresh_probe(s, &fresh))
        .collect();
    let covers_host = |g: &str| {
        Glob::parse(&g.to_ascii_lowercase()).is_ok_and(|g| shapes.iter().all(|p| g.matches(p)))
    };
    let whole_host: Vec<usize> = (0..d.excl_src.len())
        .filter(|&k| d.excl_src[k].globs.iter().any(|g| covers_host(g)))
        .collect();
    // If some such exclusion as written covers the whole host too, the
    // source excluded everything as well: nothing is lost through it.
    let host_loss = if whole_host
        .iter()
        .any(|&k| shapes.iter().all(|p| d.excl_src[k].intends(p)))
    {
        None
    } else {
        whole_host.first().copied()
    };
    // Whether some exclusion as written matches `probe` (a bounded check:
    // `None` when the bound is reached).
    let written_miss = |probe: &str, by: usize| -> bool {
        if d.excl_src[by].intends(probe) {
            return false;
        }
        let f = first(probe);
        let mut others = written_wild
            .iter()
            .chain(written_by_first.get(&f).into_iter().flatten());
        let mut n = 0;
        for &k in others.by_ref() {
            n += 1;
            if n > WRITTEN_CHECKS || d.excl_src[k].intends(probe) {
                return false;
            }
        }
        true
    };
    // Definite whole-item losses, per exclusion.
    let mut whole: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut n_lost = 0;
    for (i, s) in sel.iter().enumerate() {
        let probe = fresh_probe(s, &fresh);
        let by = host_loss
            .into_iter()
            .chain(by_glob.get(&key(s)).into_iter().flatten().copied());
        let mut lost = false;
        for k in by {
            if written_miss(&probe, k) {
                whole.entry(k).or_default().push(i);
                lost = true;
                break;
            }
        }
        n_lost += usize::from(lost);
    }
    let total = n_lost == sel.len();
    // The selection items an exclusion's globs could affect: every item
    // when a glob's first segment is a wildcard, else the items under the
    // globs' first segments, plus the wildcard-first items. Never fewer
    // than the policy could exclude (the cap is on names, not the count).
    let affected = |globs: &mut dyn Iterator<Item = &PGlob>| -> String {
        let mut all = !wild_items.is_empty() && wild_items.len() == sel.len();
        let mut firsts = BTreeSet::new();
        for g in globs {
            let f = first(g);
            if f.contains(['*', '?', '[']) {
                all = true;
            } else {
                firsts.insert(f);
            }
        }
        if all {
            return format!(
                "every selection item of host {id} ({}): {}",
                sel.len(),
                listed(
                    &sel.iter()
                        .take(NAMES_SHOWN)
                        .map(|s| shown_name(id, s))
                        .collect::<Vec<_>>(),
                    sel.len()
                )
            );
        }
        let mut hit: BTreeSet<usize> = wild_items.iter().take(NAMES_SHOWN).copied().collect();
        let mut count = wild_items.len();
        for f in &firsts {
            if let Some(b) = bucket.get(f) {
                count += b.len();
                hit.extend(b.iter().take(NAMES_SHOWN).copied());
            }
        }
        if count == 0 {
            format!(
                "no selection item of host {id} as configured now (a repository it matches \
                 would need another selection)"
            )
        } else {
            let names: Vec<String> = hit
                .iter()
                .take(NAMES_SHOWN)
                .map(|&i| shown_name(id, &sel[i]))
                .collect();
            listed(&names, count)
        }
    };
    // One raise per exclusion item (ADO keeps one source per org host).
    // Possible losses are `PossibleFalseNegative`, definite ones
    // `FalseNegative`, a host left with nothing `Refused` (design §5.1.5,
    // "Report").
    let mut texts: BTreeMap<usize, (Class, Vec<String>)> = BTreeMap::new();
    // Exclusions inexact only through letter case and dot names: one item
    // for the host per reason.
    let mut case_items: BTreeSet<usize> = BTreeSet::new();
    let mut case_globs: Vec<&PGlob> = Vec::new();
    let mut dot_items: BTreeSet<usize> = BTreeSet::new();
    let mut dot_globs: Vec<&PGlob> = Vec::new();
    for (k, e) in d.excl_src.iter().enumerate() {
        let entry = texts
            .entry(e.item)
            .or_insert((Class::PossibleFalseNegative, Vec::new()));
        if host_level_only(&e.reasons) {
            if e.reasons.contains(&glob::R_CASE) {
                case_items.insert(e.item);
                case_globs.extend(&e.globs);
            }
            if e.reasons.contains(&glob::R_DOT) {
                dot_items.insert(e.item);
                dot_globs.extend(&e.globs);
            }
        } else if !e.reasons.is_empty() {
            let globs: Vec<String> = e
                .globs
                .iter()
                .take(NAMES_SHOWN)
                .map(|g| shown_name(id, g))
                .collect();
            entry.1.push(format!(
                "{POSSIBLE} On host {id} this pattern is translated to {}, which can match names \
                 the pattern does not in the source because {}. Selection items it could affect: \
                 {}. To keep such repositories, write the exclusion with literal names (and * \
                 only after a literal prefix, within one segment)",
                listed(&globs, e.globs.len()),
                e.reasons.join("; and "),
                affected(&mut e.globs.iter())
            ));
        }
        if let Some(items) = whole.get(&k) {
            let names: Vec<String> = items
                .iter()
                .take(NAMES_SHOWN)
                .map(|&i| shown_name(id, &sel[i]))
                .collect();
            let names = listed(&names, items.len());
            if total {
                entry.0 = Class::Refused;
                entry.1.insert(
                    0,
                    format!(
                        "{WIDENED} it excludes every repository this connection selects on host \
                         {id}, which the pattern as written does not match: {names}; a host left \
                         with nothing to index is refused, as an emptied selection is. Narrow the \
                         pattern (start it with a literal name, not a wildcard) to import this \
                         connection"
                    ),
                );
            } else {
                if entry.0 != Class::Refused {
                    entry.0 = Class::FalseNegative;
                }
                entry.1.insert(
                    0,
                    format!(
                        "definite false negative: {WIDENED} it also excludes selected \
                         repositories the pattern as written does not match: {names}; the source \
                         may have indexed them and lanternfish skips them. Narrow the pattern \
                         (start it with a literal name, not a wildcard) to keep them"
                    ),
                );
            }
        }
    }
    for (idx, (class, t)) in texts {
        if !t.is_empty() {
            cx.raise(idx, class, &t.join("; "));
        }
    }
    if !case_items.is_empty() {
        let ptrs: Vec<String> = case_items
            .iter()
            .map(|&i| cx.items[i].pointer.clone())
            .collect();
        let at = format!("{}/exclude", cx.ptr);
        cx.push(
            &at,
            Class::PossibleFalseNegative,
            format!(
                "{POSSIBLE} On host {id} the generated policy ignores letter case, because \
                 lanternfish's name for a repository may be spelled in another case than the \
                 host's canonical name, which the source compares case-sensitively; so these {} \
                 exclusions also exclude a repository whose canonical name differs from the \
                 pattern only in letter case: {}. Selection items they could affect: {}",
                ptrs.len(),
                ptrs.join(", "),
                affected(&mut case_globs.into_iter())
            ),
        );
    }
    if !dot_items.is_empty() {
        let ptrs: Vec<String> = dot_items
            .iter()
            .map(|&i| cx.items[i].pointer.clone())
            .collect();
        let at = format!("{}/exclude", cx.ptr);
        cx.push(
            &at,
            Class::PossibleFalseNegative,
            format!(
                "{POSSIBLE} On host {id} a wildcard at the start of a segment of the generated \
                 policy also matches a name segment that starts with a dot, which the source's \
                 does not (for example acme/* and acme/.github); so these {} exclusions may also \
                 exclude such repositories: {}. Selection items they could affect: {}. To keep \
                 them, start the segment with a literal prefix",
                ptrs.len(),
                ptrs.join(", "),
                affected(&mut dot_globs.into_iter())
            ),
        );
    }
    total
}

/// The opening of every possible-false-negative text.
const POSSIBLE: &str = "possible false negative: the generated config may exclude more \
     repositories than the source did.";

/// Give a draft its config and compiled-checked policy under its id.
fn finalize(cx: &mut Cx<'_>, d: Draft, id: String, opts: &Opts) -> Option<HostPlan> {
    if exclusion_report(cx, &d, &id) {
        return None;
    }
    let path = secret_path(opts, &id);
    let mut secrets = Vec::new();
    let sync_identity = d.cred.as_ref().map(|c| {
        secrets.push((path.clone(), "sync_identity"));
        SyncIdentity {
            cred_kind: c.cred_kind.clone(),
            secret: SecretRef::File(path.clone()),
            username: c.username.clone(),
            scopes: c.scopes.clone(),
            expires_at: None,
        }
    });
    if let Some(c) = &d.cred {
        cx.secret(
            &c.ptr,
            format!(
                "host {id}: the source used {}; lanternfish needs {}; put it in {} (mode 0600, \
                 owned by the daemon's user)",
                c.desc,
                c.need_text,
                path.display()
            ),
        );
    }
    let github = d.github.as_ref().map(|g| GitHubHostConfig {
        app_id: g.app_id.clone(),
        deployment: g.server.then_some(GitHubDeployment::Server),
        git_base: None,
        internal_audience: None,
        rest_per_hour: None,
        downscope_token: None,
        user_listing_denies: false,
        user_calls_per_hour: None,
        page_len: None,
        hooks_identity: None,
        orgs: g
            .orgs
            .iter()
            .map(|(login, oid)| GitHubOrgConfig {
                login: login.clone(),
                id: Some(*oid),
            })
            .collect(),
        user_tokens: Vec::new(),
    });
    let bbc = d.bbc_workspaces.as_ref().map(|w| BbcHostConfig {
        workspaces: w.clone(),
        workspace_uuids: BTreeMap::new(),
        git_base: None,
        inventory_identity: None,
        hooks_identity: None,
        scaled_rest_per_hour: None,
        perms_rest_per_hour: None,
        user_listing_denies: true,
        user_calls_per_hour: None,
        page_len: None,
        user_tokens: Vec::new(),
    });
    let policy = build_policy(&id, &d);
    if policy.policy.len() > MAX_POLICIES {
        cx.refuse(
            &cx.ptr.clone(),
            "more branch policies than the bound allows",
        );
        return None;
    }
    // The daemon's own load checks (D78: no ref cap on a host with
    // per-ref read), so a written config always loads.
    if PolicySet::compile(&policy).is_err() {
        cx.refuse(
            &cx.ptr.clone(),
            "internal: the generated branch policy did not compile; please report this",
        );
        return None;
    }
    let loads = lanternfish_scm::caps::HostKind::parse(d.kind)
        .is_some_and(|k| crate::config::refuse_ref_caps(&id, k, &policy).is_ok());
    if !loads {
        cx.refuse(
            &cx.ptr.clone(),
            "internal: the generated branch policy sets a ref cap (refs.max_refs or \
             refs.max_tags) that this host kind does not allow, so the daemon would not \
             load it; please report this",
        );
        return None;
    }
    let config = HostConfig {
        id,
        kind: d.kind.to_string(),
        display: None,
        base_url: d.base_url.clone(),
        ca_file: None,
        sync_identity,
        policy_file: None,
        webhooks: false,
        max_staleness_s: None,
        anonymous_public: None,
        ado: None,
        repos: Vec::new(),
        bbc,
        github,
        gitlab: None,
        // Fail closed (TM-G8, TM-G11): no git:// and no downgraded checks.
        allow_insecure_git_protocol: false,
        fsck_skip: Vec::new(),
    };
    // The output-string choke point (§10.4): a value that cannot be written
    // safely refuses the connection; the value is never echoed.
    let checked = out::check_host(config).and_then(|c| Ok((c, out::check_policy(policy)?)));
    let (config, policy) = match checked {
        Ok(v) => v,
        Err(why) => {
            cx.refuse(
                &cx.ptr.clone(),
                format!("a generated value cannot be written safely: {why}"),
            );
            return None;
        }
    };
    Some(HostPlan {
        config,
        policy,
        secrets,
        conns: vec![cx.label.clone()],
    })
}

// ---- the import -------------------------------------------------------------

/// Plan-wide state.
pub(crate) struct State {
    pub items: Vec<Item>,
    pub hosts: Vec<HostPlan>,
    pub conns: Vec<ConnOutcome>,
    pub needs: Vec<Need>,
    pub public_visible_to_all: bool,
    pub ids: Ids,
    pub git: map_git::Acc,
}

/// The pure core (§2.3): input bytes and answers → [`Plan`]. `Err` is the
/// exit-1 class: nothing can be written.
pub fn plan(input: &[u8], answers: &Answers, opts: &Opts) -> Result<Plan, ImportError> {
    if !opts.secrets_dir.is_absolute() || opts.secrets_dir.to_str().is_none() {
        return Err(ImportError::new(
            ErrorKind::Options,
            "the secrets directory must be an absolute UTF-8 path".into(),
        ));
    }
    let stripped = read::strip(input)?;
    let v = read::parse(&stripped)?;
    read::gate(&v)?;
    schema::validate(&v).map_err(|at| {
        let at = if at.is_empty() {
            "the top level".to_string()
        } else {
            at
        };
        ImportError::new(
            ErrorKind::Schema,
            format!(
                "the value at {at} does not satisfy Sourcebot's configuration schema; Sourcebot \
                 rejects such a file whole and indexes nothing, so nothing is written (fix the \
                 file, check it against the schema, and run the importer again)"
            ),
        )
    })?;
    let root = Node::root(&v);
    let mut st = State {
        items: Vec::new(),
        hosts: Vec::new(),
        conns: Vec::new(),
        needs: Vec::new(),
        public_visible_to_all: true,
        ids: Ids::default(),
        git: map_git::Acc::default(),
    };
    let mut content = model::ContentPlan::default();
    let (psync, env_refused) = sections::environment_overrides(
        &mut st.items,
        root.get("environmentOverrides"),
        &mut content,
    );
    if let Some(why) = env_refused {
        return Err(ImportError::new(ErrorKind::Widening, why));
    }
    if let Some(why) = sections::settings(&mut st.items, root.get("settings"), &mut content) {
        return Err(ImportError::new(ErrorKind::Widening, why));
    }
    sections::contexts(&mut st.items, root.get("contexts"));
    sections::models(&mut st.items, root.get("models"));
    sections::identity_providers(&mut st.items, root.get("identityProviders"));
    let apps = sections::apps(&mut st.items, root.get("apps"));
    let work = Cell::new(0usize);
    let mut apps_used = BTreeSet::new();
    if let Some(c) = root.get("connections") {
        // The overall bound (§3.1), before any translation work.
        let lower = glob_lower_bound(&c);
        if lower > MAX_TOTAL_GLOBS {
            return Err(total_bound(format!(
                "the exclusions would generate at least {lower} policy patterns"
            )));
        }
        let clashes = revision_clashes(&c);
        let mut pending: Vec<Pending<'_>> = Vec::new();
        let (mut globs, mut bytes) = (0usize, 0usize);
        for (n, key, node) in c.entries() {
            let clash = clashes.get(key).map(String::as_str);
            let p = map_connection(&mut st, answers, &apps, &work, psync, n, key, node, clash);
            if work.get() > MAX_TOTAL_GLOBS {
                return Err(total_bound(format!(
                    "the exclusions up to {} would generate more than {MAX_TOTAL_GLOBS} policy \
                     patterns",
                    p.ptr
                )));
            }
            let (g, b) = draft_globs(&p.drafts);
            globs += g;
            bytes += b;
            if globs > MAX_TOTAL_GLOBS || bytes > MAX_TOTAL_GLOB_BYTES {
                return Err(total_bound(format!(
                    "the connections up to {} generate more policy patterns than the bound",
                    p.ptr
                )));
            }
            pending.push(p);
        }
        // Host ids (§5.1.1) in one pass over every connection in document
        // order, held and refused ones included, so answering a held
        // connection never moves an id another host already has.
        let mut git_ids: BTreeMap<String, String> = BTreeMap::new();
        for p in &mut pending {
            p.ids = p.drafts.iter().map(|d| st.ids.alloc(&d.base_id)).collect();
            if let Some(g) = &p.git {
                git_ids
                    .entry(g.origin().to_string())
                    .or_insert_with(|| st.ids.alloc(&g.host_base()));
            }
        }
        for p in pending {
            settle(&mut st, opts, &mut apps_used, &git_ids, p);
        }
    }
    map_git::finish(&mut st);
    // The overall bound on the finished plan (§3.1).
    let (mut globs, mut bytes) = (0usize, 0usize);
    for h in &st.hosts {
        for spec in &h.policy.policy {
            for g in spec
                .matcher
                .repos
                .iter()
                .chain(&spec.matcher.exclude_repos)
                .chain(&spec.refs.include)
                .chain(&spec.refs.exclude)
            {
                globs += 1;
                bytes += g.len();
            }
        }
    }
    if globs > MAX_TOTAL_GLOBS || bytes > MAX_TOTAL_GLOB_BYTES {
        return Err(total_bound(format!(
            "the plan holds {globs} policy patterns ({bytes} bytes)"
        )));
    }
    overlaps(&mut st);
    sections::apps_unused(&mut st.items, &apps, &apps_used);
    sections::global_classes(
        &mut st.items,
        &sections::GlobalFacts::of(root.get("connections")),
    );
    Ok(Plan {
        hosts: st.hosts,
        items: st.items,
        conns: st.conns,
        needs: st.needs,
        public_visible_to_all: st.public_visible_to_all,
        content,
    })
}

/// Two connections to one instance stay two hosts (§5.1.1, OD10): one
/// Differs item per overlapping pair, on the later connection.
fn overlaps(st: &mut State) {
    let mut seen: Vec<(&str, &str, &str)> = Vec::new();
    let mut found: Vec<(String, String)> = Vec::new();
    for h in &st.hosts {
        if h.config.kind == "plain_git" {
            continue;
        }
        let Some(conn) = h.conns.first() else {
            continue;
        };
        for (url, id, c) in &seen {
            if canon_url(url) == canon_url(&h.config.base_url) && *c != conn.as_str() {
                found.push((
                    conn.clone(),
                    format!(
                        "this connection reaches the same instance as connection {c} (hosts {id} \
                         and {}): their repositories are mirrored and searched twice and both \
                         spend the instance's rate limit; merging them is left to you (OD10)",
                        h.config.id
                    ),
                ));
            }
        }
        seen.push((&h.config.base_url, &h.config.id, conn));
    }
    for (conn, text) in found {
        st.items.push(Item {
            conn: Some(conn.clone()),
            pointer: format!("/connections/{conn}"),
            class: Class::Differs,
            text,
        });
        for o in &mut st.conns {
            if o.label == conn && o.status == ConnStatus::Translated {
                o.status = ConnStatus::Differs;
            }
        }
    }
}

/// `enforcePermissions` and `enforcePermissionsForPublicRepos` (§5.1.6).
fn perms_flags(cx: &mut Cx<'_>, n: &Node<'_>, psync: Option<bool>, public: &mut bool) {
    let ep = match n.get("enforcePermissions") {
        None => psync.unwrap_or(false),
        Some(e) => match e.bool() {
            Some(b) => b,
            None => {
                cx.refuse(&e.ptr, "expected true or false");
                return;
            }
        },
    };
    let ptr = n
        .get("enforcePermissions")
        .map_or_else(|| cx.ptr.clone(), |e| e.ptr);
    if ep {
        cx.ok(
            &ptr,
            "permissions were enforced; lanternfish enforces the host's permissions for every user",
        );
    } else {
        cx.differs(
            &ptr,
            "every signed-in user saw every repository of this connection; in lanternfish each \
             user sees only what the host grants their linked account",
        );
    }
    if let Some(e) = n.get("enforcePermissionsForPublicRepos") {
        match e.bool() {
            Some(true) => {
                *public = false;
                cx.differs(
                    &e.ptr,
                    "public repositories were readable only by users the host lets read them; \
                     lanternfish sets perms.public_visible_to_all = false, which applies to every \
                     host",
                );
            }
            Some(false) => cx.ok(
                &e.ptr,
                "public repositories visible to every signed-in user",
            ),
            None => cx.refuse(&e.ptr, "expected true or false"),
        }
    }
}

/// Name every selection item of a refused connection (§11.4).
fn refusal_false_negatives(cx: &mut Cx<'_>, n: &Node<'_>) {
    cx.fneg(
        &cx.ptr.clone(),
        "every repository this connection selected is not indexed (the connection is refused)",
    );
    for key in ["orgs", "repos", "users", "groups", "projects", "workspaces"] {
        let Some(arr) = n.get(key).and_then(|a| a.arr()) else {
            continue;
        };
        for e in arr {
            let text = match e.str() {
                Some(s) if walk::echo_safe(s) => {
                    format!("selection item {s} is not indexed (the connection is refused)")
                }
                _ => "this selection item is not indexed (the connection is refused)".into(),
            };
            cx.fneg(&e.ptr, text);
        }
    }
    if let Some(u) = n.get("url")
        && n.get("type").and_then(|t| t.str()) == Some("git")
    {
        cx.fneg(&u.ptr, "this repository is not indexed (refused)");
    }
}

/// One connection, mapped but not yet given host ids.
struct Pending<'a> {
    cx: Cx<'a>,
    node: Node<'a>,
    label: String,
    ptr: String,
    stype: Option<&'static str>,
    drafts: Vec<Draft>,
    git: Option<map_git::GitRepo>,
    /// One host id per draft, allocated for every connection (§5.1.1).
    ids: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn map_connection<'a>(
    st: &mut State,
    answers: &'a Answers,
    apps: &'a [sections::App],
    work: &'a Cell<usize>,
    psync: Option<bool>,
    n: usize,
    key: &str,
    node: Node<'a>,
    clash: Option<&str>,
) -> Pending<'a> {
    let named = walk::valid_conn_name(key);
    let label = if named {
        key.to_string()
    } else {
        format!("<connection #{n}>")
    };
    let ptr = format!("/connections/{label}");
    let node = Node {
        v: node.v,
        ptr: ptr.clone(),
    };
    let stype: Option<&'static str> = node
        .get("type")
        .and_then(|t| t.str())
        .and_then(|t| SOURCE_TYPES.iter().find(|s| **s == t).copied());
    let mut cx = Cx {
        label: label.clone(),
        ptr: ptr.clone(),
        source_type: stype.unwrap_or("unknown"),
        items: Vec::new(),
        needs: Vec::new(),
        refused: false,
        answers: match (named, stype) {
            (true, Some(t)) => answers.get(t, key),
            _ => None,
        },
        apps,
        apps_used: BTreeSet::new(),
        work,
    };
    let mut drafts = Vec::new();
    let mut git = None;
    if !named {
        cx.refuse(
            &ptr,
            "the connection name is not 1-128 characters of A-Z, a-z, 0-9, _ and -",
        );
    } else if node.obj().is_none() {
        cx.refuse(&ptr, "the connection is not an object");
    } else {
        empty_entries(&mut cx, stype, node.v, &ptr, &[]);
        if let Some(other) = clash {
            cx.refuse(
                &ptr,
                format!(
                    "this connection and connection {other} reach the same instance and may \
                     select the same repository (their owners meet, or one selects the whole \
                     instance), with different revisions. Sourcebot keeps one \
                     copy of such a repository, indexed with the branches and tags of whichever \
                     connection synced last; lanternfish would index each connection's set, \
                     wider than the source's. Both connections are refused: give them the same \
                     revisions, or write the policy by hand (§5.1.1)"
                ),
            );
        }
        match stype {
            Some("github") => drafts = map_github::map(&mut cx, &node),
            Some("gitlab") => drafts = map_gitlab::map(&mut cx, &node),
            Some("gitea") => drafts = map_gitea::map(&mut cx, &node),
            Some("gerrit") => drafts = map_gerrit::map(&mut cx, &node),
            Some("bitbucket") => drafts = map_bitbucket::map(&mut cx, &node),
            Some("azuredevops") => drafts = map_ado::map(&mut cx, &node),
            Some("git") => git = map_git::map(&mut cx, &node),
            _ => cx.refuse(
                &format!("{ptr}/type"),
                "the connection type is missing or not one this build reads",
            ),
        }
        if stype.is_some() && stype != Some("git") {
            perms_flags(&mut cx, &node, psync, &mut st.public_visible_to_all);
        }
    }
    Pending {
        cx,
        node,
        label,
        ptr,
        stype,
        drafts,
        git,
        ids: Vec::new(),
    }
}

/// A URL's identity for overlap detection (§5.1.1): scheme and host
/// lowercased, userinfo and the default port dropped, trailing slashes
/// removed. The path is lowercased too: merging two connections that are
/// in fact different only refuses them (a named loss), never widens.
pub(crate) fn canon_url(u: &str) -> String {
    let t = u.trim().to_ascii_lowercase();
    let Some((scheme, rest)) = t.split_once("://") else {
        return t.trim_end_matches('/').to_string();
    };
    let (auth, path) = match rest.find(['/', '?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let auth = match (scheme, auth.rsplit_once(':')) {
        ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h,
        _ => auth,
    };
    format!("{scheme}://{auth}{}", path.trim_end_matches('/'))
}

/// The instances a connection reaches, as canonical keys: two connections
/// that share one may select the same repository.
fn instance_keys(n: &Node<'_>) -> Vec<String> {
    let s = |k: &'static str| n.get(k).and_then(|x| x.str().map(str::to_string));
    let list = |k: &'static str| -> Vec<String> {
        n.get(k)
            .and_then(|a| a.arr())
            .unwrap_or_default()
            .iter()
            .filter_map(|x| x.str().map(str::to_string))
            .collect()
    };
    let url = |default: &str| canon_url(&s("url").unwrap_or_else(|| default.to_string()));
    let ty = s("type").unwrap_or_default();
    match ty.as_str() {
        "github" => vec![format!("github {}", url("https://github.com"))],
        "gitlab" => vec![format!("gitlab {}", url("https://gitlab.com"))],
        "gitea" => vec![format!("gitea {}", url("https://gitea.com"))],
        "gerrit" => vec![format!("gerrit {}", url(""))],
        "bitbucket" if s("deploymentType").as_deref() == Some("server") => {
            vec![format!("bitbucket {}", url(""))]
        }
        "bitbucket" => vec!["bitbucket cloud".to_string()],
        "azuredevops" => {
            let base = if s("deploymentType").as_deref() == Some("server") {
                url("")
            } else {
                "https://dev.azure.com".to_string()
            };
            let mut orgs: BTreeSet<String> = list("orgs").into_iter().collect();
            for x in list("projects").into_iter().chain(list("repos")) {
                orgs.insert(x.split('/').next().unwrap_or("").to_string());
            }
            orgs.into_iter()
                .map(|o| format!("azuredevops {base}/{}", o.to_ascii_lowercase()))
                .collect()
        }
        "git" => {
            let u = url("");
            vec![format!("git {}", u.strip_suffix(".git").unwrap_or(&u))]
        }
        _ => Vec::new(),
    }
}

/// The owners a connection selects from, case folded (organisations,
/// users, groups' top namespaces, workspaces, Gerrit projects), or `None`
/// when it may select anything on its instance key (GitLab `all`, Gerrit
/// without `projects`, Azure DevOps, which is keyed per organisation
/// already, plain git, keyed per repository, or a name holding a glob
/// character). Two connections with disjoint owner sets cannot select the
/// same repository: a repository has one owner.
fn owner_scope(n: &Node<'_>) -> Option<BTreeSet<String>> {
    let ty = n.get("type").and_then(|t| t.str()).unwrap_or("");
    let list = |k: &'static str| -> Vec<String> {
        n.get(k)
            .and_then(|a| a.arr())
            .unwrap_or_default()
            .iter()
            .filter_map(|x| x.str().map(str::to_string))
            .collect()
    };
    let first = |x: &str| x.split('/').next().unwrap_or("").to_ascii_lowercase();
    let mut out = BTreeSet::new();
    match ty {
        "github" | "gitea" => {
            out.extend(list("orgs").iter().chain(&list("users")).map(|x| first(x)));
            out.extend(list("repos").iter().map(|x| first(x)));
        }
        "gitlab" => {
            if n.get("all").and_then(|a| a.v.as_bool()) == Some(true) {
                return None;
            }
            for k in ["groups", "users", "projects"] {
                out.extend(list(k).iter().map(|x| first(x)));
            }
        }
        "gerrit" => {
            n.get("projects")?;
            out.extend(list("projects").iter().map(|x| x.to_string()));
        }
        "bitbucket" => {
            for k in ["workspaces", "projects", "repos"] {
                out.extend(list(k).iter().map(|x| first(x)));
            }
        }
        _ => return None,
    }
    let glob = |x: &String| x.contains(['*', '?', '[', ']', '{', '}', '!', '(', '@', '+']);
    (!out.iter().any(glob)).then_some(out)
}

/// A connection's revisions as compared for overlap: branch and tag lists
/// as sets (absent, `{}` and empty lists all mean the default branch
/// only), overrides as written.
fn revision_key(n: &Node<'_>) -> String {
    let r = n.get("revisions");
    let set = |k: &'static str| -> BTreeSet<String> {
        r.as_ref()
            .and_then(|r| r.get(k))
            .and_then(|a| a.arr())
            .unwrap_or_default()
            .iter()
            .filter_map(|x| x.str().map(str::to_string))
            .collect()
    };
    let ov = r
        .as_ref()
        .and_then(|r| r.get("overrides"))
        .filter(|o| o.arr().is_none_or(|a| !a.is_empty()))
        .map_or(String::new(), |o| o.v.to_string());
    format!("{:?}|{:?}|{ov}", set("branches"), set("tags"))
}

/// Connections that reach a shared instance and may select a shared
/// repository (owner sets that meet, or one side unbounded), with different
/// revisions (§5.1.1): each mapped to the first other connection it
/// clashes with.
/// Sourcebot keeps one repository row per repository, so a repository two
/// connections select is indexed with the revisions of whichever synced
/// last; lanternfish would index both sets.
fn revision_clashes(conns: &Node<'_>) -> BTreeMap<String, String> {
    type Conn<'a> = (&'a str, Vec<String>, String, Option<BTreeSet<String>>);
    let all: Vec<Conn<'_>> = conns
        .entries()
        .into_iter()
        .filter(|(_, k, _)| walk::valid_conn_name(k))
        .map(|(_, k, n)| (k, instance_keys(&n), revision_key(&n), owner_scope(&n)))
        .collect();
    let mut out = BTreeMap::new();
    for (i, (a, ka, ra, oa)) in all.iter().enumerate() {
        for (j, (b, kb, rb, ob)) in all.iter().enumerate() {
            let shared = match (oa, ob) {
                (Some(x), Some(y)) => !x.is_disjoint(y),
                _ => true,
            };
            if i != j && ra != rb && shared && ka.iter().any(|x| kb.contains(x)) {
                out.entry(a.to_string()).or_insert_with(|| b.to_string());
            }
        }
    }
    out
}

/// Every Not translated item states its direction (round 7, review 6 item
/// 2): the class means "no effect on what is indexed", and the text says
/// so where it does not already.
pub(crate) fn with_direction(class: Class, text: String) -> String {
    if class == Class::NotTranslated && !text.contains("what is indexed") {
        format!("{text}; no effect on what is indexed")
    } else {
        text
    }
}

/// Fixed text: an empty branch pattern (§3.5).
pub(crate) const EMPTY_BRANCH: &str = "an empty string in revisions.branches: Sourcebot's matcher \
     (micromatch 4.0.8) throws on an empty pattern for the whole list, and the branch filter runs \
     outside the indexing job's error handling, so every repository of this connection failed to \
     index, with no fallback to the default branch: the source indexed nothing from it. The \
     connection is refused";
/// Fixed text: an empty tag pattern (§3.5).
pub(crate) const EMPTY_TAG: &str = "an empty string in revisions.tags: Sourcebot's matcher \
     (micromatch 4.0.8) throws on an empty pattern for the whole list, so every repository of \
     this connection that has at least one tag failed to index, while repositories without tags \
     were indexed. A policy cannot tell the two apart, so the connection is refused, and the \
     repositories without tags that the source indexed are not indexed either";
/// Fixed text: an empty pattern in a list the connection's sync matches.
pub(crate) const EMPTY_GLOB: &str = "an empty string in this pattern list: Sourcebot's matcher \
     (micromatch 4.0.8) throws on an empty pattern for the whole list, the connection's sync \
     fails, and the source indexed no repository of this connection. The connection is refused";
/// Fixed text: an empty name in a selection list sent to the host.
pub(crate) const EMPTY_NAME: &str = "an empty name in this selection list: Sourcebot asks the host \
     for it, and whether the host's answer skips the item or fails the whole sync (the source \
     skips only a not-found answer) is not known. The connection is refused";

/// The source-failure rule (§3.5): an empty string in any list of the
/// connection is not dropped (dropping assumes the source tolerated it,
/// which it does not); it refuses the connection with the source's
/// reaction. The schema (§3.4) has already refused every list whose items
/// carry a pattern, and every non-string entry.
fn empty_entries(cx: &mut Cx<'_>, stype: Option<&str>, v: &Value, ptr: &str, keys: &[&str]) {
    match v {
        Value::Object(m) => {
            for (n, (k, e)) in m.iter().enumerate() {
                let mut path = keys.to_vec();
                path.push(k);
                empty_entries(
                    cx,
                    stype,
                    e,
                    &format!("{ptr}/{}", walk::key_seg(k, n)),
                    &path,
                );
            }
        }
        Value::Array(a) => {
            for (i, e) in a.iter().enumerate() {
                if e.as_str() == Some("") {
                    let text = match keys {
                        _ if keys.contains(&"overrides") => EMPTY_GLOB,
                        [.., "revisions", "branches"] => EMPTY_BRANCH,
                        [.., "revisions", "tags"] => EMPTY_TAG,
                        [.., "exclude", _] | [.., "topics"] => EMPTY_GLOB,
                        ["projects"] if stype == Some("gerrit") => EMPTY_GLOB,
                        _ => EMPTY_NAME,
                    };
                    cx.refuse(&format!("{ptr}/{i}"), text);
                } else {
                    empty_entries(cx, stype, e, &format!("{ptr}/{i}"), keys);
                }
            }
        }
        _ => {}
    }
}

/// Decide a mapped connection's status and finalize its hosts.
fn settle(
    st: &mut State,
    opts: &Opts,
    apps_used: &mut BTreeSet<usize>,
    git_ids: &BTreeMap<String, String>,
    p: Pending<'_>,
) {
    let Pending {
        mut cx,
        node,
        label,
        ptr,
        stype,
        drafts,
        git,
        ids,
    } = p;
    let mut hosts = Vec::new();
    let status = if cx.refused {
        refusal_false_negatives(&mut cx, &node);
        ConnStatus::Refused
    } else if !cx.needs.is_empty() {
        for need in std::mem::take(&mut cx.needs) {
            cx.push(
                &ptr,
                Class::Held,
                format!("needs the answer {}: {}", need.key, need.why),
            );
            st.needs.push(need);
        }
        cx.fneg(
            &ptr,
            "every repository of this connection is left out until the answers are supplied",
        );
        ConnStatus::Held
    } else {
        let mut built = Vec::new();
        for (d, id) in drafts.into_iter().zip(ids) {
            if let Some(h) = finalize(&mut cx, d, id, opts) {
                built.push(h);
            }
        }
        if let Some(g) = git
            && !cx.refused
        {
            let id = git_ids.get(g.origin()).cloned().unwrap_or_default();
            hosts.push(st.git.add(&mut cx, g, id));
        }
        if cx.refused {
            refusal_false_negatives(&mut cx, &node);
            ConnStatus::Refused
        } else {
            for h in built {
                hosts.push(h.config.id.clone());
                st.hosts.push(h);
            }
            if cx.items.iter().any(|i| {
                matches!(
                    i.class,
                    Class::Differs
                        | Class::FalseNegative
                        | Class::PossibleFalseNegative
                        | Class::Residual
                        | Class::Wider
                )
            }) {
                ConnStatus::Differs
            } else {
                ConnStatus::Translated
            }
        }
    };
    apps_used.extend(cx.apps_used.iter().copied());
    st.items.append(&mut cx.items);
    st.conns.push(ConnOutcome {
        label,
        source_type: stype,
        status,
        hosts,
    });
}

// ---- the command ------------------------------------------------------------

/// The arguments of `lanternfish-daemon import-sourcebot` (§2.1).
#[derive(Debug, Clone)]
pub struct Command {
    pub input: PathBuf,
    pub out: PathBuf,
    pub answers: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub secrets_dir: Option<PathBuf>,
}

/// What the command did: the exit code (0 or 2; 1 is an `Err`) and the
/// stdout lines (one per connection, then the paths written).
#[derive(Debug, Clone)]
pub struct Outcome {
    pub code: i32,
    pub lines: Vec<String>,
}

/// A path as an error may show it: control characters replaced.
fn shown(p: &std::path::Path) -> String {
    p.display()
        .to_string()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Read at most `cap + 1` bytes of a regular file: the path is checked
/// before opening (a FIFO is never opened) and the open file again.
fn read_bounded(p: &std::path::Path, cap: usize, what: &str) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context as _;
    use std::io::Read as _;
    let md = std::fs::metadata(p).with_context(|| format!("{what} {}: cannot read", shown(p)))?;
    anyhow::ensure!(md.is_file(), "{what} {} is not a regular file", shown(p));
    let f = std::fs::File::open(p).with_context(|| format!("{what} {}: cannot open", shown(p)))?;
    let md = f
        .metadata()
        .with_context(|| format!("{what} {}: cannot read", shown(p)))?;
    anyhow::ensure!(md.is_file(), "{what} {} is not a regular file", shown(p));
    let mut buf = Vec::new();
    f.take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("{what} {}: cannot read", shown(p)))?;
    Ok(buf)
}

/// `import-sourcebot`: read the two files it is given, plan, and write the
/// outputs. No environment, no network, no other file. `Err` is exit 1
/// with nothing written (§2.1).
pub fn command(c: &Command) -> anyhow::Result<Outcome> {
    let paths = emit::OutPaths::new(&c.out, c.secrets_dir.as_deref(), c.data_dir.as_deref())?;
    emit::check_out(&paths.out)?;
    let input = read_bounded(&c.input, read::MAX_INPUT, "input")?;
    let answers = match &c.answers {
        Some(a) => answers::parse(
            &read_bounded(a, answers::MAX_ANSWERS, "answers file")?,
            &paths.secrets_dir,
        )?,
        None => Answers::default(),
    };
    let opts = Opts {
        secrets_dir: paths.secrets_dir.clone(),
        data_dir: paths.data_dir.clone(),
    };
    let plan = plan(&input, &answers, &opts)?;
    // No host and nothing held: the config would index nothing (round 7,
    // review 6 addendum item 2). Exit 1, nothing written; the reasons go
    // to stderr, numbered as the report would number them.
    if plan.hosts.is_empty() && plan.needs.is_empty() {
        let mut msg = String::from(
            "no connection could be translated, so the config would index nothing; nothing \
             was written. The reasons:",
        );
        for l in report::summary(&plan) {
            if !l.starts_with("exit ") {
                msg.push('\n');
                msg.push_str(&l);
            }
        }
        anyhow::bail!(msg);
    }
    let info = emit::InputInfo::new(&c.input, &input);
    let written = emit::write_out(&plan, &paths, &info)?;
    let mut lines: Vec<String> = plan
        .conns
        .iter()
        .map(|o| report::status_line(&o.label, o.status))
        .collect();
    for f in written {
        lines.push(format!("wrote {}", f.display()));
    }
    let code = plan.exit_code();
    lines.extend(report::summary(&plan));
    Ok(Outcome { code, lines })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_ids() {
        let mut ids = Ids::default();
        assert_eq!(ids.alloc("My-GitHub"), "my-github");
        assert_eq!(ids.alloc("my-github"), "my-github-2");
        assert_eq!(ids.alloc("MY-GITHUB"), "my-github-3");
        assert_eq!(ids.alloc("ado-Org.Coll"), "ado-org-coll");
        let long = "x".repeat(100);
        let id = ids.alloc(&long);
        assert_eq!(id.len(), 64);
        assert!(id.starts_with(&"x".repeat(55)));
        let again = ids.alloc(&long);
        assert!(again.len() <= 64 && again != id && again.ends_with("-2"));
        for i in [&id, &again] {
            assert!(lanternfish_scm::model::HostId::new(i.clone()).is_ok());
        }
    }

    #[test]
    fn plain_names() {
        assert!(plain_seg("my-org.x_1"));
        for bad in ["", ".", "..", "a*b", "a b", "a/b", "a]"] {
            assert!(!plain_seg(bad), "{bad:?}");
        }
        assert!(plain_path("group/sub/proj"));
        assert!(!plain_path("group//proj"));
    }
}
