//! Branch-policy DSL (design §10): parse, validate, evaluate. Pure logic.
//!
//! A policy document is an ordered list of policies plus a default. It is
//! `serde`-deserializable, so the SCM config (TOML, once the `toml` crate
//! is added at the merge) and tests (JSON) load the same types; all
//! validation happens in [`PolicySet::compile`].
//!
//! Evaluation ([`PolicySet::evaluate`]) is a deterministic function of its
//! inputs. Every advertised ref ends up in exactly one of `selected` or
//! `dropped` with a [`DropReason`] (S5). Choices that guard against false
//! negatives:
//! - the default branch is exempt from ref `exclude`, `active_within` and
//!   the caps; only hard exclusions or a skipped repo drop it;
//! - a ref whose tip time is unknown is never dropped as `Inactive`: it
//!   stays selected and is listed in `needs_tip_time`, to be re-evaluated
//!   once the fetch makes its time readable (design §10.2 step 5);
//! - the built-in default policy includes every branch and tag.
//!
//! Glob semantics: `*` matches any run of characters within one `/`
//! segment, `**` (a whole segment) matches zero or more segments. Nothing
//! else is special; `?`, `[`, `{` and `\` are rejected at parse time.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::caps::HostKind;
use crate::model::{DropReason, HostId, RefTip, RepoMeta, UnixMillis, valid_ref_name};

/// A policy validation error. Carries the policy name and the field.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("policy {policy:?}, {field}: {msg}")]
pub struct PolicyError {
    pub policy: String,
    pub field: &'static str,
    pub msg: String,
}

/// An evaluation error: the input itself is malformed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    /// R77: the name is not held: the error text reaches the
    /// `reconcile_failed` log and `schedule.last_error` (R43 rule).
    #[error("an advertisement lists a ref more than once")]
    DuplicateRef,
}

// ---- document types ---------------------------------------------------------

/// The whole policy document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDoc {
    #[serde(default)]
    pub policy: Vec<PolicySpec>,
    /// Applies to repos no policy matches. When absent, the built-in
    /// default: every branch and tag, no caps.
    #[serde(default)]
    pub default: Option<DefaultSpec>,
}

/// One `[[policy]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    pub name: String,
    #[serde(rename = "match")]
    pub matcher: MatchSpec,
    #[serde(default)]
    pub refs: RefsSpec,
    #[serde(default)]
    pub budget: BudgetSpec,
    /// Index nothing from matched repos (every ref `PolicyExcluded`).
    #[serde(default)]
    pub skip_repo: bool,
}

/// The `default` section: a policy without a matcher.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultSpec {
    #[serde(default)]
    pub refs: RefsSpec,
    #[serde(default)]
    pub budget: BudgetSpec,
}

/// `match.*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchSpec {
    /// `host:path` globs, or `"*"`.
    pub repos: Vec<String>,
    #[serde(default)]
    pub exclude_repos: Vec<String>,
    /// Match forks too (default false: forks fall through to later
    /// policies or the default).
    #[serde(default)]
    pub forks: bool,
    /// Match archived repos (default true).
    #[serde(default = "yes")]
    pub archived: bool,
    /// Match Bitbucket DC personal (`~USER`) repos, excluded by default.
    #[serde(default)]
    pub personal: bool,
    /// Match `repos` and `exclude_repos` with ASCII case folding (design
    /// `sb-import.md` §5.1.4, OD9). The host part is still exact; bytes
    /// outside ASCII are compared as they are. Default false.
    #[serde(default)]
    pub ignore_case: bool,
}

fn yes() -> bool {
    true
}

/// `refs.*`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefsSpec {
    /// Full ref-name globs under `refs/heads/` or `refs/tags/`, or
    /// `@default`. Empty means every branch and tag.
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub open_pr_sources: bool,
    /// `"180d"`, `"12h"`, `"30m"`, `"45s"`, `"2w"`.
    #[serde(default)]
    pub active_within: Option<String>,
    #[serde(default)]
    pub max_refs: Option<usize>,
    #[serde(default)]
    pub max_tags: Option<usize>,
}

/// `[policy.budget]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSpec {
    /// `"20GiB"`, `"512MiB"`, `"1GB"`, `"100B"`.
    #[serde(default)]
    pub max_mirror_bytes: Option<String>,
}

// ---- globs ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    /// A segment that may contain `*`.
    Lit(String),
    /// `**`.
    Any,
}

/// A compiled `/`-segment glob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    src: String,
    segs: Vec<Seg>,
}

impl Glob {
    const MAX_LEN: usize = 512;
    const MAX_DOUBLE_STARS: usize = 4;

    pub fn parse(src: &str) -> Result<Self, String> {
        if src.is_empty() || src.len() > Self::MAX_LEN {
            return Err(format!("pattern must be 1-{} bytes", Self::MAX_LEN));
        }
        if let Some(c) = src
            .chars()
            .find(|c| matches!(c, '?' | '[' | ']' | '{' | '}' | '\\') || c.is_control())
        {
            return Err(format!("unsupported character {c:?} in {src:?}"));
        }
        let mut segs = Vec::new();
        for s in src.split('/') {
            if s.is_empty() {
                return Err(format!("empty segment in {src:?}"));
            }
            if s == "**" {
                segs.push(Seg::Any);
            } else if s.contains("**") {
                return Err(format!("`**` must be a whole segment in {src:?}"));
            } else {
                segs.push(Seg::Lit(s.to_string()));
            }
        }
        if segs.iter().filter(|s| **s == Seg::Any).count() > Self::MAX_DOUBLE_STARS {
            return Err(format!("at most {} `**` segments", Self::MAX_DOUBLE_STARS));
        }
        Ok(Self {
            src: src.to_string(),
            segs,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.src
    }

    pub fn matches(&self, name: &str) -> bool {
        let parts: Vec<&str> = name.split('/').collect();
        match_segs(&self.segs, &parts)
    }

    /// True if the glob's literal prefix lies under `prefix` (used to
    /// require include patterns to stay inside heads and tags).
    fn starts_with_literal(&self, prefix: &[&str]) -> bool {
        prefix.len() <= self.segs.len()
            && prefix
                .iter()
                .zip(&self.segs)
                .all(|(p, s)| matches!(s, Seg::Lit(l) if l == p))
    }
}

fn match_segs(pat: &[Seg], parts: &[&str]) -> bool {
    match pat.split_first() {
        None => parts.is_empty(),
        Some((Seg::Any, rest)) => (0..=parts.len()).any(|i| match_segs(rest, &parts[i..])),
        Some((Seg::Lit(l), rest)) => {
            !parts.is_empty()
                && match_star(l.as_bytes(), parts[0].as_bytes())
                && match_segs(rest, &parts[1..])
        }
    }
}

/// `*`-only wildcard match within one segment (linear backtracking).
fn match_star(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}

// ---- scalar parsers ---------------------------------------------------------

/// Parse `"180d"` style durations. Overflow and values over 100 years
/// are errors.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let (num, unit) = s.split_at(
        s.find(|c: char| !c.is_ascii_digit())
            .ok_or_else(|| format!("duration {s:?} needs a unit (s, m, h, d, w)"))?,
    );
    if num.is_empty() || num.len() > 12 {
        return Err(format!("duration {s:?}: bad number"));
    }
    let n: u64 = num
        .parse()
        .map_err(|_| format!("duration {s:?}: bad number"))?;
    let mult: u64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err(format!("duration {s:?}: unknown unit {unit:?}")),
    };
    // Cap at 100 years: larger values are typos, and keeping durations
    // small keeps every millisecond conversion in range.
    const MAX_SECS: u64 = 100 * 365 * 86_400;
    n.checked_mul(mult)
        .filter(|secs| *secs <= MAX_SECS)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("duration {s:?} overflows or exceeds 100 years"))
}

/// Parse `"20GiB"` style sizes. Overflow is an error.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    if num.is_empty() || num.len() > 20 {
        return Err(format!("size {s:?}: bad number"));
    }
    let n: u64 = num.parse().map_err(|_| format!("size {s:?}: bad number"))?;
    let mult: u64 = match unit {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return Err(format!("size {s:?}: unknown unit {unit:?}")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("size {s:?} overflows"))
}

// ---- compiled policies ------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoGlob {
    host: Option<HostId>,
    path: Glob,
}

impl RepoGlob {
    fn parse(s: &str) -> Result<Self, String> {
        if s == "*" {
            return Ok(Self {
                host: None,
                path: Glob::parse("**")?,
            });
        }
        let (h, p) = s
            .split_once(':')
            .ok_or_else(|| format!("repo glob {s:?} must be host:path or \"*\""))?;
        let host = if h == "*" {
            None
        } else {
            Some(HostId::new(h).map_err(|e| e.to_string())?)
        };
        Ok(Self {
            host,
            path: Glob::parse(p)?,
        })
    }
    /// Like [`RepoGlob::parse`], with the path literal folded to ASCII
    /// lowercase (for an `ignore_case` policy).
    fn parse_folded(s: &str) -> Result<Self, String> {
        let mut g = Self::parse(s)?;
        g.path = Glob::parse(&g.path.src.to_ascii_lowercase())?;
        Ok(g)
    }
    fn matches(&self, m: &RepoMeta, ignore_case: bool) -> bool {
        self.host.as_ref().is_none_or(|h| *h == m.key.host)
            && if ignore_case {
                self.path.matches(&repo_path(m).to_ascii_lowercase())
            } else {
                self.path.matches(repo_path(m))
            }
    }
}

/// The repo path globs match against: the display name without its
/// `<host>/` prefix.
pub(crate) fn repo_path(m: &RepoMeta) -> &str {
    m.repo_id
        .strip_prefix(m.key.host.as_str())
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(&m.repo_id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Include {
    Default,
    Glob(Glob),
}

/// A validated policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPolicy {
    pub name: String,
    repos: Vec<RepoGlob>,
    exclude_repos: Vec<RepoGlob>,
    forks: bool,
    archived: bool,
    personal: bool,
    ignore_case: bool,
    skip_repo: bool,
    include: Vec<Include>,
    exclude: Vec<Glob>,
    pub open_pr_sources: bool,
    pub active_within: Option<Duration>,
    pub max_refs: Option<usize>,
    pub max_tags: Option<usize>,
    pub max_mirror_bytes: Option<u64>,
}

/// An ordered, validated policy list plus its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySet {
    policies: Vec<CompiledPolicy>,
    default: CompiledPolicy,
}

fn compile_refs(
    name: &str,
    refs: &RefsSpec,
    budget: &BudgetSpec,
) -> Result<CompiledPolicy, PolicyError> {
    let err = |field: &'static str, msg: String| PolicyError {
        policy: name.to_string(),
        field,
        msg,
    };
    let mut include = Vec::new();
    for p in &refs.include {
        if p == "@default" {
            include.push(Include::Default);
            continue;
        }
        let g = Glob::parse(p).map_err(|m| err("refs.include", m))?;
        if !(g.starts_with_literal(&["refs", "heads"]) || g.starts_with_literal(&["refs", "tags"]))
            || g.segs.len() < 3
        {
            return Err(err(
                "refs.include",
                format!("{p:?} must be under refs/heads/ or refs/tags/ (or be @default)"),
            ));
        }
        include.push(Include::Glob(g));
    }
    if include.is_empty() {
        include = vec![
            Include::Default,
            Include::Glob(Glob::parse("refs/heads/**").expect("static")),
            Include::Glob(Glob::parse("refs/tags/**").expect("static")),
        ];
    }
    let mut exclude = Vec::new();
    for p in &refs.exclude {
        let g = Glob::parse(p).map_err(|m| err("refs.exclude", m))?;
        if !g.starts_with_literal(&["refs"]) {
            return Err(err("refs.exclude", format!("{p:?} must start with refs/")));
        }
        exclude.push(g);
    }
    let active_within = refs
        .active_within
        .as_deref()
        .map(parse_duration)
        .transpose()
        .map_err(|m| err("refs.active_within", m))?;
    if active_within == Some(Duration::ZERO) {
        return Err(err("refs.active_within", "must be positive".into()));
    }
    if refs.max_refs == Some(0) {
        return Err(err("refs.max_refs", "must be at least 1".into()));
    }
    let max_mirror_bytes = budget
        .max_mirror_bytes
        .as_deref()
        .map(parse_size)
        .transpose()
        .map_err(|m| err("budget.max_mirror_bytes", m))?;
    Ok(CompiledPolicy {
        name: name.to_string(),
        repos: vec![],
        exclude_repos: vec![],
        forks: true,
        archived: true,
        personal: false,
        ignore_case: false,
        skip_repo: false,
        include,
        exclude,
        open_pr_sources: refs.open_pr_sources,
        active_within,
        max_refs: refs.max_refs,
        max_tags: refs.max_tags,
        max_mirror_bytes,
    })
}

impl PolicySet {
    pub fn compile(doc: &PolicyDoc) -> Result<Self, PolicyError> {
        let mut names = BTreeSet::new();
        let mut policies = Vec::new();
        for p in &doc.policy {
            let err = |field: &'static str, msg: String| PolicyError {
                policy: p.name.clone(),
                field,
                msg,
            };
            if p.name.is_empty() || p.name == "default" || p.name.len() > 128 {
                return Err(err(
                    "name",
                    "must be 1-128 chars and not \"default\"".into(),
                ));
            }
            if !names.insert(p.name.as_str()) {
                return Err(err("name", "duplicate policy name".into()));
            }
            if p.matcher.repos.is_empty() {
                return Err(err("match.repos", "must list at least one glob".into()));
            }
            let mut c = compile_refs(&p.name, &p.refs, &p.budget)?;
            let glob = if p.matcher.ignore_case {
                RepoGlob::parse_folded
            } else {
                RepoGlob::parse
            };
            c.repos = p
                .matcher
                .repos
                .iter()
                .map(|g| glob(g))
                .collect::<Result<_, _>>()
                .map_err(|m| err("match.repos", m))?;
            c.exclude_repos = p
                .matcher
                .exclude_repos
                .iter()
                .map(|g| glob(g))
                .collect::<Result<_, _>>()
                .map_err(|m| err("match.exclude_repos", m))?;
            c.ignore_case = p.matcher.ignore_case;
            c.forks = p.matcher.forks;
            c.archived = p.matcher.archived;
            c.personal = p.matcher.personal;
            c.skip_repo = p.skip_repo;
            policies.push(c);
        }
        let d = doc.default.clone().unwrap_or_default();
        let default = compile_refs("default", &d.refs, &d.budget)?;
        Ok(Self { policies, default })
    }

    /// The policy that applies to a repo: the first match, else default.
    pub fn select(&self, m: &RepoMeta) -> &CompiledPolicy {
        self.policies
            .iter()
            .find(|p| {
                p.repos.iter().any(|g| g.matches(m, p.ignore_case))
                    && !p.exclude_repos.iter().any(|g| g.matches(m, p.ignore_case))
                    && (p.forks || m.fork_of.is_none())
                    && (p.archived || !m.archived)
                    && (p.personal || !is_personal(m))
            })
            .unwrap_or(&self.default)
    }

    /// Evaluate the policy for one repo (design §10.2).
    pub fn evaluate(&self, input: &EvalInput<'_>) -> Result<Selection, EvalError> {
        let policy = self.select(input.repo);
        evaluate_with(policy, input, false)
    }

    /// The first pass of a reconcile (design §10.2 step 5): like
    /// [`PolicySet::evaluate`], but when a `max_refs` cut would depend on
    /// a tip time that is not known yet, the cut is deferred: every
    /// candidate stays selected and the unknown ones are listed in
    /// `needs_tip_time`. The caller fetches them, reads their times and
    /// calls [`PolicySet::evaluate`] for the final selection (a subset of
    /// this one).
    pub fn evaluate_deferring(&self, input: &EvalInput<'_>) -> Result<Selection, EvalError> {
        let policy = self.select(input.repo);
        evaluate_with(policy, input, true)
    }
}

fn is_personal(m: &RepoMeta) -> bool {
    repo_path(m).starts_with('~')
}

// ---- hard exclusions (design §10.3) -----------------------------------------

const ALL_HOSTS: &[&str] = &["refs/heads/dependabot/**", "refs/heads/renovate/**"];

/// Ref patterns excluded on every host and per host. Everything outside
/// `refs/heads/` and `refs/tags/` is excluded anyway; the explicit
/// namespaces are kept so a future rule that admits another namespace still
/// cannot reach them.
pub fn hard_ref_exclusions(kind: HostKind) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = vec![
        "refs/changes/**",
        "refs/pull/**",
        "refs/notes/**",
        "refs/remotes/**",
        "refs/keep-around/**",
        "refs/stash",
    ];
    v.extend_from_slice(ALL_HOSTS);
    v.extend_from_slice(match kind {
        HostKind::Bbdc => &["refs/pull-requests/**"],
        HostKind::Gerrit => &[
            "refs/meta/**",
            "refs/users/**",
            "refs/groups/**",
            "refs/sequences/**",
            "refs/cache-automerge/**",
        ],
        HostKind::GitLab => &[
            "refs/merge-requests/**",
            "refs/environments/**",
            "refs/pipelines/**",
        ],
        // The merge queue's temporary branches (`scm-github.md` §6.4, F21,
        // OD12): machine-made, short-lived, under `refs/heads`.
        HostKind::GitHub => &["refs/heads/gh-readonly-queue/**"],
        _ => &[],
    });
    v
}

/// Repos a host never indexes, whatever the policy says.
pub fn hard_repo_exclusion(kind: HostKind, m: &RepoMeta) -> bool {
    match kind {
        HostKind::Gerrit => matches!(m.key.repo.as_str(), "All-Users" | "All-Projects"),
        HostKind::AdoServices | HostKind::AdoServer => m.disabled,
        // GitHub `disabled` (`scm-github.md` §6.2, OD12; its meaning is
        // stand question Q19).
        HostKind::GitHub => m.disabled,
        // GitLab `repository_access_level = disabled` (design scm-gitlab.md
        // GL§5.4): never mirror new refs of it. Serving is closed by the
        // daemon (`unsynced`), not by this exclusion.
        HostKind::GitLab => m.disabled,
        _ => false,
    }
}

// ---- evaluation -------------------------------------------------------------

/// Inputs for one repo's evaluation.
#[derive(Debug, Clone)]
pub struct EvalInput<'a> {
    pub host_kind: HostKind,
    pub repo: &'a RepoMeta,
    pub advertised: &'a [RefTip],
    /// Target of the remote `HEAD` symref, if any (`None` for an empty
    /// repo). Falls back to `repo.default_branch`.
    pub head_target: Option<&'a str>,
    /// Source branches of open PRs in the same repo (full ref names).
    pub open_pr_sources: &'a [String],
    /// Tip commit times known from the mirror. The caller should pass the
    /// max of the tip commit time and the first-seen time, so a force-push
    /// to an older commit does not age a live branch out (design §16 Q3).
    pub tip_times: &'a BTreeMap<String, UnixMillis>,
    pub now: UnixMillis,
}

/// The result of an evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub policy: String,
    /// Sorted by name.
    pub selected: Vec<RefTip>,
    /// Sorted by name.
    pub dropped: Vec<(String, DropReason)>,
    /// Selected refs whose `active_within` check waits for a tip time.
    pub needs_tip_time: Vec<String>,
    pub max_mirror_bytes: Option<u64>,
}

fn version_key(name: &str) -> Vec<u64> {
    let short = name.strip_prefix("refs/tags/").unwrap_or(name);
    let mut out = Vec::new();
    let mut cur: Option<u64> = None;
    for b in short.bytes() {
        if b.is_ascii_digit() {
            cur = Some(
                cur.unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(u64::from(b - b'0')),
            );
        } else if let Some(n) = cur.take() {
            out.push(n);
        }
    }
    out.extend(cur);
    out
}

/// Newest version first; tags without numbers after all versioned tags;
/// then by name.
fn tag_order(a: &str, b: &str) -> Ordering {
    let (ka, kb) = (version_key(a), version_key(b));
    match (ka.is_empty(), kb.is_empty()) {
        (false, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
        _ => kb.cmp(&ka).then_with(|| a.cmp(b)),
    }
}

/// Whether `max_refs` and `max_tags` may cut refs on a host of `kind`
/// (R47). Not where read is enforced per ref (Gerrit): a cap is decided
/// over every ref of the repo, so refs a reader cannot see (their count,
/// tip times, tag versions) would decide which of the reader's refs are
/// indexed, and pushing then deleting hidden refs would flip them. Read
/// from the research defaults, which a probe can never strengthen
/// (`HostCaps::apply_probe`), so a host is guarded unless it is known not
/// to have per-ref read. The deferred first pass is guarded too.
pub fn ref_caps_apply(kind: HostKind) -> bool {
    !crate::caps::HostCaps::defaults(kind).ref_read_acl
}

fn evaluate_with(
    p: &CompiledPolicy,
    input: &EvalInput<'_>,
    defer_unknown: bool,
) -> Result<Selection, EvalError> {
    let mut seen = BTreeSet::new();
    for t in input.advertised {
        if !seen.insert(t.name.as_str()) {
            return Err(EvalError::DuplicateRef);
        }
    }
    let hard: Vec<Glob> = hard_ref_exclusions(input.host_kind)
        .into_iter()
        .map(|g| Glob::parse(g).expect("static pattern"))
        .collect();
    let default_branch = input.head_target.or(input.repo.default_branch.as_deref());
    let repo_dropped = hard_repo_exclusion(input.host_kind, input.repo);
    let mut dropped: Vec<(String, DropReason)> = Vec::new();
    let mut candidates: Vec<&RefTip> = Vec::new();

    for t in input.advertised {
        let name = t.name.as_str();
        let reason = if !valid_ref_name(name) {
            Some(DropReason::InvalidName)
        } else if repo_dropped
            || !(name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
            || hard.iter().any(|g| g.matches(name))
        {
            Some(DropReason::HostInternal)
        } else if p.skip_repo {
            Some(DropReason::PolicyExcluded)
        } else if Some(name) == default_branch {
            None
        } else if p.exclude.iter().any(|g| g.matches(name)) {
            Some(DropReason::PolicyExcluded)
        } else {
            let included = p
                .include
                .iter()
                .any(|i| matches!(i, Include::Glob(g) if g.matches(name)))
                || (p.open_pr_sources
                    && name.starts_with("refs/heads/")
                    && input.open_pr_sources.iter().any(|s| s == name));
            (!included).then_some(DropReason::NotIncluded)
        };
        match reason {
            Some(r) => dropped.push((t.name.clone(), r)),
            None => candidates.push(t),
        }
    }

    // `@default` is always included (it bypassed the include check above);
    // an `@default` entry only documents that.
    let mut needs_tip_time = Vec::new();
    if let Some(within) = p.active_within {
        let cutoff = UnixMillis(
            input
                .now
                .0
                .saturating_sub(i64::try_from(within.as_millis()).unwrap_or(i64::MAX)),
        );
        candidates.retain(|t| {
            if Some(t.name.as_str()) == default_branch {
                return true;
            }
            match input.tip_times.get(&t.name) {
                Some(at) if *at < cutoff => {
                    dropped.push((t.name.clone(), DropReason::Inactive));
                    false
                }
                Some(_) => true,
                None => {
                    needs_tip_time.push(t.name.clone());
                    true
                }
            }
        });
    }

    // R47: no cap on a host with per-ref read (see [`ref_caps_apply`]).
    let caps = ref_caps_apply(input.host_kind);
    let (max_tags, max_refs) = if caps {
        (p.max_tags, p.max_refs)
    } else {
        (None, None)
    };
    if let Some(max_tags) = max_tags {
        let mut tags: Vec<&RefTip> = candidates
            .iter()
            .copied()
            .filter(|t| t.name.starts_with("refs/tags/") && Some(t.name.as_str()) != default_branch)
            .collect();
        tags.sort_by(|a, b| tag_order(&a.name, &b.name));
        let cut: BTreeSet<&str> = tags
            .iter()
            .skip(max_tags)
            .map(|t| t.name.as_str())
            .collect();
        candidates.retain(|t| {
            if cut.contains(t.name.as_str()) {
                dropped.push((t.name.clone(), DropReason::TagCap));
                false
            } else {
                true
            }
        });
    }

    let unknown_time: Vec<String> = candidates
        .iter()
        .filter(|t| {
            Some(t.name.as_str()) != default_branch && !input.tip_times.contains_key(&t.name)
        })
        .map(|t| t.name.clone())
        .collect();
    if let Some(max_refs) = max_refs
        && defer_unknown
        && candidates.len() > max_refs
        && !unknown_time.is_empty()
    {
        // Which refs are newest is not known yet: keep every candidate and
        // let the post-fetch evaluation make the cut.
        needs_tip_time.extend(unknown_time);
    } else if let Some(max_refs) = max_refs {
        // Unknown times sort as newest (a time that could not be read
        // after a fetch keeps its ref rather than dropping it).
        let time = |t: &RefTip| input.tip_times.get(&t.name).map_or(i64::MAX, |u| u.0);
        let mut order = candidates.clone();
        order.sort_by(|a, b| {
            let da = Some(a.name.as_str()) == default_branch;
            let db = Some(b.name.as_str()) == default_branch;
            db.cmp(&da)
                .then_with(|| time(b).cmp(&time(a)))
                .then_with(|| a.name.cmp(&b.name))
        });
        let cut: BTreeSet<&str> = order
            .iter()
            .skip(max_refs)
            .map(|t| t.name.as_str())
            .collect();
        candidates.retain(|t| {
            if cut.contains(t.name.as_str()) {
                dropped.push((t.name.clone(), DropReason::RefCap));
                false
            } else {
                true
            }
        });
    }

    let mut selected: Vec<RefTip> = candidates.into_iter().cloned().collect();
    selected.sort();
    dropped.sort();
    needs_tip_time.retain(|n| selected.iter().any(|t| &t.name == n));
    needs_tip_time.sort();
    needs_tip_time.dedup();
    Ok(Selection {
        policy: p.name.clone(),
        selected,
        dropped,
        needs_tip_time,
        max_mirror_bytes: p.max_mirror_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HostRepoId, Oid, RepoKey, Visibility};
    use rand::seq::SliceRandom;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    fn oid(n: u64) -> Oid {
        Oid::new(format!("{n:040x}")).unwrap()
    }
    fn tip(name: &str, n: u64) -> RefTip {
        RefTip::new(name, oid(n), None).unwrap()
    }
    fn meta(host: &str, path: &str) -> RepoMeta {
        let h = HostId::new(host).unwrap();
        RepoMeta {
            key: RepoKey::new(h, HostRepoId::new(path).unwrap()),
            repo_id: format!("{host}/{path}"),
            clone_url: String::new(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        }
    }
    fn doc(json: &str) -> PolicySet {
        PolicySet::compile(&serde_json::from_str(json).unwrap()).unwrap()
    }
    fn eval(
        set: &PolicySet,
        kind: HostKind,
        m: &RepoMeta,
        adv: &[RefTip],
        times: &BTreeMap<String, UnixMillis>,
    ) -> Selection {
        set.evaluate(&EvalInput {
            host_kind: kind,
            repo: m,
            advertised: adv,
            head_target: None,
            open_pr_sources: &[],
            tip_times: times,
            now: UnixMillis(1_000 * 86_400_000),
        })
        .unwrap()
    }
    fn names(s: &Selection) -> Vec<&str> {
        s.selected.iter().map(|t| t.name.as_str()).collect()
    }
    fn reason(s: &Selection, n: &str) -> Option<DropReason> {
        s.dropped.iter().find(|(d, _)| d == n).map(|d| d.1)
    }

    #[test]
    fn glob_semantics() {
        let g = Glob::parse("refs/heads/release/*").unwrap();
        assert!(g.matches("refs/heads/release/1.0"));
        assert!(
            !g.matches("refs/heads/release/1/2"),
            "* stays in one segment"
        );
        assert!(!g.matches("refs/heads/release"));
        let g = Glob::parse("refs/heads/**").unwrap();
        assert!(g.matches("refs/heads/a") && g.matches("refs/heads/a/b/c"));
        assert!(g.matches("refs/heads"), "** matches zero segments");
        let g = Glob::parse("refs/tags/v*").unwrap();
        assert!(
            g.matches("refs/tags/v1.2") && g.matches("refs/tags/v") && !g.matches("refs/tags/x1")
        );
        let g = Glob::parse("refs/heads/*-hotfix-*").unwrap();
        assert!(g.matches("refs/heads/a-hotfix-b") && !g.matches("refs/heads/hotfix"));
        let g = Glob::parse("refs/**/x/**").unwrap();
        assert!(g.matches("refs/a/b/x/c") && g.matches("refs/x"));
        for bad in [
            "",
            "refs//x",
            "refs/a**",
            "refs/[ab]",
            "refs/a?",
            "refs/{a,b}",
            "refs/a\\b",
        ] {
            assert!(Glob::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Glob::parse("refs/**/**/**/**/**/x").is_err());
    }

    #[test]
    fn scalar_parsers_reject_overflow() {
        assert_eq!(
            parse_duration("180d").unwrap(),
            Duration::from_secs(180 * 86_400)
        );
        assert_eq!(parse_duration("45s").unwrap(), Duration::from_secs(45));
        assert_eq!(
            parse_duration("2w").unwrap(),
            Duration::from_secs(2 * 604_800)
        );
        for bad in [
            "",
            "d",
            "10",
            "10y",
            "-1d",
            "999999999999w",
            "1.5d",
            "99999999999999d",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_size("20GiB").unwrap(), 20 << 30);
        assert_eq!(parse_size("1GB").unwrap(), 1_000_000_000);
        assert_eq!(parse_size("100").unwrap(), 100);
        for bad in [
            "",
            "GiB",
            "1PiB",
            "20000000TiB",
            "99999999999999999999B",
            "1.5GiB",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn compile_validation() {
        let bad = [
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"include":["refs/changes/*"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"include":["refs/heads"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"include":["**"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"exclude":["heads/x"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"max_refs":0}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refs":{"active_within":"0d"}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":[]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["nohostsep"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["Bad:x"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]}},{"name":"a","match":{"repos":["*"]}}]}"#,
            r#"{"policy":[{"name":"default","match":{"repos":["*"]}}]}"#,
            r#"{"policy":[{"name":"a","match":{"repos":["*"]},"budget":{"max_mirror_bytes":"9EiB"}}]}"#,
        ];
        for b in bad {
            let d: PolicyDoc = serde_json::from_str(b).unwrap();
            assert!(PolicySet::compile(&d).is_err(), "{b}");
        }
        assert!(
            serde_json::from_str::<PolicyDoc>(
                r#"{"policy":[{"name":"a","match":{"repos":["*"]},"refz":{}}]}"#
            )
            .is_err(),
            "unknown fields rejected"
        );
    }

    const EXAMPLE: &str = r#"{
        "policy": [{
            "name": "payments-release",
            "match": {"repos": ["bbdc-prod:PAY/*"], "exclude_repos": ["bbdc-prod:PAY/sandbox-*"], "forks": false, "archived": true},
            "refs": {"include": ["@default", "refs/heads/release/*", "refs/tags/v*"], "exclude": ["refs/heads/wip/*"],
                     "open_pr_sources": false, "active_within": "180d", "max_refs": 200, "max_tags": 50},
            "budget": {"max_mirror_bytes": "20GiB"}
        }]
    }"#;

    #[test]
    fn design_example() {
        let set = doc(EXAMPLE);
        let m = meta("bbdc-prod", "PAY/core");
        assert_eq!(set.select(&m).name, "payments-release");
        assert_eq!(
            set.select(&meta("bbdc-prod", "PAY/sandbox-1")).name,
            "default"
        );
        assert_eq!(set.select(&meta("other", "PAY/core")).name, "default");
        let mut fork = m.clone();
        fork.fork_of = Some(meta("bbdc-prod", "PAY/x").key);
        assert_eq!(set.select(&fork).name, "default");
        let mut personal = meta("bbdc-prod", "~alice/x");
        assert_eq!(set.select(&personal).name, "default");
        personal.repo_id = "bbdc-prod/PAY/~x".into();
        assert_eq!(set.select(&personal).name, "payments-release");

        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/release/1.0", 2),
            tip("refs/heads/release/1/2", 3),
            tip("refs/heads/wip/x", 4),
            tip("refs/heads/feature", 5),
            tip("refs/tags/v1.0", 6),
            tip("refs/tags/other", 7),
            tip("refs/heads/dependabot/npm/x", 8),
            tip("refs/pull-requests/1/from", 9),
            tip("refs/changes/01/1/1", 10),
        ];
        let s = eval(&set, HostKind::Bbdc, &m, &adv, &BTreeMap::new());
        assert_eq!(
            names(&s),
            vec![
                "refs/heads/main",
                "refs/heads/release/1.0",
                "refs/tags/v1.0"
            ]
        );
        assert_eq!(
            reason(&s, "refs/heads/release/1/2"),
            Some(DropReason::NotIncluded)
        );
        assert_eq!(
            reason(&s, "refs/heads/wip/x"),
            Some(DropReason::PolicyExcluded)
        );
        assert_eq!(
            reason(&s, "refs/heads/feature"),
            Some(DropReason::NotIncluded)
        );
        assert_eq!(reason(&s, "refs/tags/other"), Some(DropReason::NotIncluded));
        assert_eq!(
            reason(&s, "refs/heads/dependabot/npm/x"),
            Some(DropReason::HostInternal)
        );
        assert_eq!(
            reason(&s, "refs/pull-requests/1/from"),
            Some(DropReason::HostInternal)
        );
        assert_eq!(
            reason(&s, "refs/changes/01/1/1"),
            Some(DropReason::HostInternal)
        );
        assert_eq!(s.max_mirror_bytes, Some(20 << 30));
        assert_eq!(
            s.needs_tip_time,
            vec!["refs/heads/release/1.0", "refs/tags/v1.0"]
        );
    }

    /// `match.ignore_case` (OD9, `sb-import.md` §5.1.4): ASCII folding of
    /// the glob and the path, on `repos` and `exclude_repos`; bytes outside
    /// ASCII are compared unchanged; the host part stays exact; off by
    /// default, with the case-sensitive behaviour unchanged.
    #[test]
    fn ignore_case_folds_ascii_only() {
        let folded = doc(
            r#"{"policy":[{"name":"p","match":{"repos":["gh:Acme/Legacy-*"],"exclude_repos":["gh:ACME/legacy-KEEP"],"ignore_case":true}}]}"#,
        );
        assert_eq!(folded.select(&meta("gh", "acme/legacy-x")).name, "p");
        assert_eq!(folded.select(&meta("gh", "ACME/LEGACY-X")).name, "p");
        assert_eq!(
            folded.select(&meta("gh", "acme/Legacy-Keep")).name,
            "default"
        );
        assert_eq!(folded.select(&meta("gh", "acme/other")).name, "default");
        // The host id is not folded (ids are lowercase anyway).
        assert_eq!(folded.select(&meta("gh2", "acme/legacy-x")).name, "default");
        // Non-ASCII letters are not folded: `É` and `é` differ.
        let non_ascii =
            doc(r#"{"policy":[{"name":"p","match":{"repos":["gh:org/Él*"],"ignore_case":true}}]}"#);
        assert_eq!(non_ascii.select(&meta("gh", "ORG/Élan")).name, "p");
        assert_eq!(non_ascii.select(&meta("gh", "org/élan")).name, "default");
        // Default off: exactly the case-sensitive matcher.
        let exact = doc(r#"{"policy":[{"name":"p","match":{"repos":["gh:Acme/Legacy-*"]}}]}"#);
        assert_eq!(exact.select(&meta("gh", "Acme/Legacy-x")).name, "p");
        assert_eq!(exact.select(&meta("gh", "acme/legacy-x")).name, "default");
        let d: PolicyDoc =
            serde_json::from_str(r#"{"policy":[{"name":"p","match":{"repos":["*"]}}]}"#).unwrap();
        assert!(!d.policy[0].matcher.ignore_case);
    }

    #[test]
    fn default_policy_includes_all_branches_and_tags() {
        let set = PolicySet::compile(&PolicyDoc::default()).unwrap();
        let m = meta("h", "r");
        let adv = vec![
            tip("refs/heads/a/b/c", 1),
            tip("refs/tags/x", 2),
            tip("refs/heads/main", 3),
            tip("refs/meta/config", 4),
        ];
        let s = eval(&set, HostKind::Gerrit, &m, &adv, &BTreeMap::new());
        assert_eq!(
            names(&s),
            vec!["refs/heads/a/b/c", "refs/heads/main", "refs/tags/x"]
        );
        assert_eq!(
            reason(&s, "refs/meta/config"),
            Some(DropReason::HostInternal)
        );
    }

    #[test]
    fn default_branch_is_exempt_and_unknown_times_are_kept() {
        let set = doc(
            r#"{"default":{"refs":{"include":["refs/heads/x*"],"exclude":["refs/heads/main"],"active_within":"30d","max_refs":1}}}"#,
        );
        let m = meta("h", "r");
        let now = 1_000 * 86_400_000i64;
        let mut times = BTreeMap::new();
        times.insert("refs/heads/main".to_string(), UnixMillis(0));
        times.insert("refs/heads/xold".to_string(), UnixMillis(0));
        times.insert("refs/heads/xnew".to_string(), UnixMillis(now - 1));
        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/xold", 2),
            tip("refs/heads/xnew", 3),
            tip("refs/heads/xunknown", 4),
        ];
        let s = eval(&set, HostKind::PlainGit, &m, &adv, &times);
        // main: excluded by pattern, inactive and under a cap of 1, yet kept.
        assert_eq!(names(&s), vec!["refs/heads/main"]);
        assert_eq!(reason(&s, "refs/heads/xold"), Some(DropReason::Inactive));
        assert_eq!(
            reason(&s, "refs/heads/xunknown"),
            Some(DropReason::RefCap),
            "unknown time is never Inactive"
        );
        assert_eq!(reason(&s, "refs/heads/xnew"), Some(DropReason::RefCap));

        let set = doc(r#"{"default":{"refs":{"active_within":"30d"}}}"#);
        let s = eval(&set, HostKind::PlainGit, &m, &adv, &times);
        assert_eq!(
            names(&s),
            vec!["refs/heads/main", "refs/heads/xnew", "refs/heads/xunknown"]
        );
        assert_eq!(s.needs_tip_time, vec!["refs/heads/xunknown"]);
    }

    #[test]
    fn caps_order() {
        let set = doc(r#"{"default":{"refs":{"max_tags":2,"max_refs":3}}}"#);
        let m = meta("h", "r");
        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/tags/v1.9", 2),
            tip("refs/tags/v1.10", 3),
            tip("refs/tags/v2.0", 4),
            tip("refs/tags/nightly", 5),
            tip("refs/heads/a", 6),
            tip("refs/heads/b", 7),
        ];
        let mut times = BTreeMap::new();
        times.insert("refs/heads/a".to_string(), UnixMillis(10));
        times.insert("refs/heads/b".to_string(), UnixMillis(20));
        times.insert("refs/tags/v2.0".to_string(), UnixMillis(1));
        times.insert("refs/tags/v1.10".to_string(), UnixMillis(1));
        let s = eval(&set, HostKind::PlainGit, &m, &adv, &times);
        // Tags: v2.0 > v1.10 > v1.9 > nightly (no version) by version order.
        assert_eq!(reason(&s, "refs/tags/v1.9"), Some(DropReason::TagCap));
        assert_eq!(reason(&s, "refs/tags/nightly"), Some(DropReason::TagCap));
        // Refs: main first, then newest: b(20), a(10), tags(1).
        assert_eq!(
            names(&s),
            vec!["refs/heads/a", "refs/heads/b", "refs/heads/main"]
        );
    }

    /// R47: on a host with per-ref read rules (Gerrit), a reader may see
    /// some refs of a repo and not others. What the policy does to the
    /// refs a reader sees (selected, or dropped and why) must not depend
    /// on refs the reader cannot see: their names, count, age or tag
    /// versions. Two states differ only in hidden refs newer than (or
    /// versioned above) the reader's; push, then delete, must change
    /// nothing the reader sees. Under `max_refs` and `max_tags` today the
    /// hidden refs displace the visible ones.
    #[test]
    fn hidden_refs_never_change_what_happens_to_visible_ones() {
        let m = meta("h", "r");
        // What the reader sees in both states.
        let visible: BTreeSet<&str> = ["refs/heads/main", "refs/heads/feat", "refs/tags/v1.0"]
            .into_iter()
            .collect();
        let project = |s: &Selection| {
            let sel: Vec<String> = names(s)
                .into_iter()
                .filter(|n| visible.contains(n))
                .map(str::to_string)
                .collect();
            let drop: Vec<(String, DropReason)> = s
                .dropped
                .iter()
                .filter(|(n, _)| visible.contains(n.as_str()))
                .cloned()
                .collect();
            (sel, drop)
        };
        let base = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/feat", 2),
            tip("refs/tags/v1.0", 3),
        ];
        let mut times = BTreeMap::new();
        times.insert("refs/heads/main".to_string(), UnixMillis(100));
        times.insert("refs/heads/feat".to_string(), UnixMillis(200));
        times.insert("refs/tags/v1.0".to_string(), UnixMillis(150));
        // State 2: two hidden branches newer than feat, two hidden tags
        // versioned above v1.0.
        let mut pushed = base.clone();
        pushed.extend([
            tip("refs/heads/hidden-a", 4),
            tip("refs/heads/hidden-b", 5),
            tip("refs/tags/v9.0", 6),
            tip("refs/tags/v9.1", 7),
        ]);
        let mut pushed_times = times.clone();
        for (n, t) in [
            ("refs/heads/hidden-a", 300),
            ("refs/heads/hidden-b", 301),
            ("refs/tags/v9.0", 50),
            ("refs/tags/v9.1", 50),
        ] {
            pushed_times.insert(n.to_string(), UnixMillis(t));
        }
        for policy in [
            r#"{"default":{"refs":{"max_refs":3}}}"#,
            r#"{"default":{"refs":{"max_tags":1}}}"#,
            r#"{"default":{"refs":{"max_tags":1,"max_refs":3}}}"#,
        ] {
            let set = doc(policy);
            let before = eval(&set, HostKind::Gerrit, &m, &base, &times);
            let after = eval(&set, HostKind::Gerrit, &m, &pushed, &pushed_times);
            let deleted = eval(&set, HostKind::Gerrit, &m, &base, &times);
            assert_eq!(
                project(&before),
                (
                    vec![
                        "refs/heads/feat".to_string(),
                        "refs/heads/main".to_string(),
                        "refs/tags/v1.0".to_string()
                    ],
                    vec![]
                ),
                "{policy}: every visible ref is kept before the push"
            );
            assert_eq!(project(&after), project(&before), "{policy}: push");
            assert_eq!(project(&deleted), project(&after), "{policy}: delete");
        }
    }

    /// R47 review L2, D78: the evaluation guard is a backstop a loaded
    /// config never reaches (the daemon refuses a capped Gerrit policy), so
    /// it is exercised here on a `PolicySet` compiled directly. With a cap
    /// below the candidate count and no tip times, the deferring pass on a
    /// host with per-ref read asks for no tip times and drops nothing; the
    /// same input on a host where caps apply defers the cut (the control).
    #[test]
    fn a_cap_on_a_per_ref_read_host_reads_no_tip_times() {
        let m = meta("h", "r");
        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/a", 2),
            tip("refs/heads/b", 3),
            tip("refs/tags/v1", 4),
            tip("refs/tags/v2", 5),
        ];
        let times = BTreeMap::new();
        let deferring = |set: &PolicySet, kind: HostKind| {
            set.evaluate_deferring(&EvalInput {
                host_kind: kind,
                repo: &m,
                advertised: &adv,
                head_target: None,
                open_pr_sources: &[],
                tip_times: &times,
                now: UnixMillis(1_000 * 86_400_000),
            })
            .unwrap()
        };
        for policy in [
            r#"{"default":{"refs":{"max_refs":2}}}"#,
            r#"{"default":{"refs":{"max_refs":2,"max_tags":1}}}"#,
        ] {
            let set = doc(policy);
            assert!(!ref_caps_apply(HostKind::Gerrit));
            let s = deferring(&set, HostKind::Gerrit);
            assert!(s.needs_tip_time.is_empty(), "{policy}: {s:?}");
            assert!(s.dropped.is_empty(), "{policy}: {s:?}");
            assert_eq!(names(&s).len(), adv.len(), "{policy}");
            // Control: where caps apply, the same input defers the cut on
            // the unknown times.
            assert!(ref_caps_apply(HostKind::Gitea));
            let c = deferring(&set, HostKind::Gitea);
            assert!(!c.needs_tip_time.is_empty(), "{policy}: {c:?}");
        }
    }

    #[test]
    fn host_repo_exclusions_and_skip() {
        let set = PolicySet::compile(&PolicyDoc::default()).unwrap();
        let mut m = meta("g", "All-Users");
        let adv = vec![tip("refs/heads/main", 1)];
        let s = eval(&set, HostKind::Gerrit, &m, &adv, &BTreeMap::new());
        assert!(s.selected.is_empty());
        m = meta("a", "r");
        m.disabled = true;
        assert!(
            eval(&set, HostKind::AdoServices, &m, &adv, &BTreeMap::new())
                .selected
                .is_empty()
        );
        // GitHub: a disabled repo is never indexed; an enabled one is.
        assert!(
            eval(&set, HostKind::GitHub, &m, &adv, &BTreeMap::new())
                .selected
                .is_empty()
        );
        m.disabled = false;
        assert!(
            !eval(&set, HostKind::GitHub, &m, &adv, &BTreeMap::new())
                .selected
                .is_empty()
        );
        let set = doc(r#"{"policy":[{"name":"skip","match":{"repos":["*"]},"skip_repo":true}]}"#);
        let s = eval(
            &set,
            HostKind::PlainGit,
            &meta("h", "r"),
            &adv,
            &BTreeMap::new(),
        );
        assert_eq!(
            s.dropped,
            vec![("refs/heads/main".to_string(), DropReason::PolicyExcluded)]
        );
    }

    /// GitHub merge-queue branches are hard-excluded on GitHub hosts only,
    /// whatever the policy includes (`scm-github.md` §6.4).
    #[test]
    fn github_merge_queue_branches_are_hard_excluded() {
        let set = doc(r#"{"default":{"refs":{"include":["refs/heads/**"]}}}"#);
        let m = meta("h", "r");
        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/gh-readonly-queue/main/pr-1-abc", 2),
            tip("refs/heads/gh-readonly-queue-lookalike", 3),
        ];
        let s = eval(&set, HostKind::GitHub, &m, &adv, &BTreeMap::new());
        assert_eq!(
            names(&s),
            vec!["refs/heads/gh-readonly-queue-lookalike", "refs/heads/main"]
        );
        assert!(
            s.dropped
                .iter()
                .any(|(n, _)| n == "refs/heads/gh-readonly-queue/main/pr-1-abc")
        );
        // Another host keeps the branch (it is GitHub's namespace only).
        let s = eval(&set, HostKind::Gitea, &m, &adv, &BTreeMap::new());
        assert_eq!(names(&s).len(), 3);
        assert!(hard_ref_exclusions(HostKind::GitHub).contains(&"refs/pull/**"));
    }

    /// GitLab `repository_access_level = disabled` is a hard exclusion
    /// (scm-gitlab.md GL§5.4); an enabled repository is not.
    #[test]
    fn gitlab_disabled_repository_is_excluded() {
        let set = PolicySet::compile(&PolicyDoc::default()).unwrap();
        let adv = vec![tip("refs/heads/main", 1)];
        let mut m = meta("gl", "17");
        let s = eval(&set, HostKind::GitLab, &m, &adv, &BTreeMap::new());
        assert_eq!(names(&s), vec!["refs/heads/main"]);
        m.disabled = true;
        assert!(hard_repo_exclusion(HostKind::GitLab, &m));
        let s = eval(&set, HostKind::GitLab, &m, &adv, &BTreeMap::new());
        assert!(s.selected.is_empty());
        assert_eq!(
            reason(&s, "refs/heads/main"),
            Some(DropReason::HostInternal)
        );
    }

    #[test]
    fn open_pr_sources_and_empty_repo() {
        let set = doc(r#"{"default":{"refs":{"include":["@default"],"open_pr_sources":true}}}"#);
        let m = meta("h", "r");
        let adv = vec![
            tip("refs/heads/main", 1),
            tip("refs/heads/feat", 2),
            tip("refs/heads/other", 3),
        ];
        let prs = vec![
            "refs/heads/feat".to_string(),
            "refs/pull/1/head".to_string(),
        ];
        let times = BTreeMap::new();
        let s = set
            .evaluate(&EvalInput {
                host_kind: HostKind::Bbc,
                repo: &m,
                advertised: &adv,
                head_target: None,
                open_pr_sources: &prs,
                tip_times: &times,
                now: UnixMillis(0),
            })
            .unwrap();
        assert_eq!(names(&s), vec!["refs/heads/feat", "refs/heads/main"]);
        // Empty repo, no HEAD and no default branch: nothing, no panic.
        let mut empty = meta("h", "e");
        empty.default_branch = None;
        let s = set
            .evaluate(&EvalInput {
                host_kind: HostKind::Bbc,
                repo: &empty,
                advertised: &[],
                head_target: None,
                open_pr_sources: &[],
                tip_times: &times,
                now: UnixMillis(0),
            })
            .unwrap();
        assert!(s.selected.is_empty() && s.dropped.is_empty());
        // HEAD symref overrides the stored default branch.
        let s = set
            .evaluate(&EvalInput {
                host_kind: HostKind::Bbc,
                repo: &m,
                advertised: &adv,
                head_target: Some("refs/heads/other"),
                open_pr_sources: &[],
                tip_times: &times,
                now: UnixMillis(0),
            })
            .unwrap();
        assert_eq!(names(&s), vec!["refs/heads/other"]);
        // Duplicate advertisement is an input error.
        let dup = vec![tip("refs/heads/main", 1), tip("refs/heads/main", 2)];
        assert!(
            set.evaluate(&EvalInput {
                host_kind: HostKind::Bbc,
                repo: &m,
                advertised: &dup,
                head_target: None,
                open_pr_sources: &[],
                tip_times: &times,
                now: UnixMillis(0)
            })
            .is_err()
        );
    }

    /// Properties over random advertisements and policies: partition,
    /// hard exclusions never selected, determinism under input order, the
    /// default branch kept, unknown times never Inactive.
    #[test]
    fn property_partition_hard_exclusions_determinism() {
        let mut rng = ChaCha8Rng::seed_from_u64(0xb7a9c4);
        let names_pool = [
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/release/1.0",
            "refs/heads/release/2/x",
            "refs/heads/wip/a",
            "refs/heads/dependabot/npm/x",
            "refs/heads/renovate/y",
            "refs/heads/gh-readonly-queue/main/pr-1-abc",
            "refs/heads/feat/a/b",
            "refs/tags/v1.0",
            "refs/tags/v2.1.3",
            "refs/tags/nightly",
            "refs/changes/01/1/1",
            "refs/pull/1/head",
            "refs/meta/config",
            "refs/merge-requests/1/head",
            "refs/pull-requests/1/from",
            "refs/notes/commits",
            "refs/keep-around/abc",
            "refs/users/01/1",
            "refs/stash",
        ];
        let incl = [
            "@default",
            "refs/heads/*",
            "refs/heads/**",
            "refs/heads/release/*",
            "refs/tags/v*",
            "refs/tags/**",
            "refs/heads/*/a",
        ];
        let excl = [
            "refs/heads/wip/*",
            "refs/heads/**",
            "refs/tags/nightly",
            "refs/heads/main",
            "refs/**",
        ];
        for _ in 0..3_000 {
            let mut refs = serde_json::Map::new();
            let pick = |rng: &mut ChaCha8Rng, pool: &[&str]| -> Vec<String> {
                pool.iter()
                    .filter(|_| rng.random_bool(0.3))
                    .map(|s| s.to_string())
                    .collect()
            };
            refs.insert("include".into(), serde_json::json!(pick(&mut rng, &incl)));
            refs.insert("exclude".into(), serde_json::json!(pick(&mut rng, &excl)));
            if rng.random_bool(0.4) {
                refs.insert(
                    "active_within".into(),
                    serde_json::json!(format!("{}d", rng.random_range(1..100))),
                );
            }
            if rng.random_bool(0.4) {
                refs.insert("max_refs".into(), serde_json::json!(rng.random_range(1..6)));
            }
            if rng.random_bool(0.4) {
                refs.insert("max_tags".into(), serde_json::json!(rng.random_range(0..3)));
            }
            refs.insert(
                "open_pr_sources".into(),
                serde_json::json!(rng.random_bool(0.5)),
            );
            let d: PolicyDoc =
                serde_json::from_value(serde_json::json!({"default": {"refs": refs}})).unwrap();
            let set = PolicySet::compile(&d).unwrap();
            let kind = HostKind::ALL[rng.random_range(0..HostKind::ALL.len())];
            let adv: Vec<RefTip> = names_pool
                .iter()
                .filter(|_| rng.random_bool(0.6))
                .enumerate()
                .map(|(i, n)| tip(n, i as u64 + 1))
                .collect();
            let mut times = BTreeMap::new();
            for t in &adv {
                if rng.random_bool(0.6) {
                    times.insert(
                        t.name.clone(),
                        UnixMillis(rng.random_range(0..2_000) * 86_400_000),
                    );
                }
            }
            let prs: Vec<String> = adv
                .iter()
                .filter(|_| rng.random_bool(0.2))
                .map(|t| t.name.clone())
                .collect();
            let m = meta("h", "r");
            let now = UnixMillis(1_000 * 86_400_000);
            let input = EvalInput {
                host_kind: kind,
                repo: &m,
                advertised: &adv,
                head_target: None,
                open_pr_sources: &prs,
                tip_times: &times,
                now,
            };
            let s = set.evaluate(&input).unwrap();

            let sel: BTreeSet<&str> = s.selected.iter().map(|t| t.name.as_str()).collect();
            let drp: BTreeSet<&str> = s.dropped.iter().map(|d| d.0.as_str()).collect();
            assert!(sel.is_disjoint(&drp));
            assert_eq!(sel.len() + drp.len(), adv.len());
            assert_eq!(sel.len(), s.selected.len());
            assert_eq!(drp.len(), s.dropped.len());
            let hard: Vec<Glob> = hard_ref_exclusions(kind)
                .iter()
                .map(|g| Glob::parse(g).unwrap())
                .collect();
            for n in &sel {
                assert!(
                    n.starts_with("refs/heads/") || n.starts_with("refs/tags/"),
                    "{n}"
                );
                assert!(
                    !hard.iter().any(|g| g.matches(n)),
                    "hard exclusion selected: {n}"
                );
            }
            if adv.iter().any(|t| t.name == "refs/heads/main") {
                assert!(sel.contains("refs/heads/main"), "default branch dropped");
            }
            for (n, r) in &s.dropped {
                if *r == DropReason::Inactive {
                    assert!(
                        times.contains_key(n),
                        "{n} dropped as inactive without a known time"
                    );
                }
            }
            let mut shuffled = adv.clone();
            shuffled.shuffle(&mut rng);
            let input2 = EvalInput {
                advertised: &shuffled,
                ..input.clone()
            };
            assert_eq!(set.evaluate(&input2).unwrap(), s, "order-independent");
        }
    }
}
