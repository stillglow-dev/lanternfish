//! The top-level sections other than `connections` (design `sb-import.md`
//! §6). None of them changes what is indexed or who reads it; each key
//! present is an [`Item`] by pointer. Values are never read except the
//! numbers and booleans named below; strings that may hold a credential
//! are Secret items by location.

use std::collections::BTreeSet;

use serde_json::Value;

use super::INLINE_SECRET;
use super::model::{Class, ContentPlan, Item};
use super::walk::{self, Node, TokenShape};

fn item(items: &mut Vec<Item>, ptr: &str, class: Class, text: impl Into<String>) {
    items.push(Item {
        conn: None,
        pointer: ptr.to_string(),
        class,
        text: super::with_direction(class, text.into()),
    });
}

/// lanternfish's default content cap (`[index] max_content_bytes`, D42).
pub const CONTENT_CAP: u64 = lanternfish_core::DEFAULT_MAX_CONTENT_BYTES;
/// The largest content cap lanternfish accepts (D46).
pub const CONTENT_CEILING: u64 = lanternfish_core::HARD_MAX_CONTENT_BYTES;
/// The source's default `maxFileSize`: `2 * 1024 * 1024`
/// (`packages/shared/src/constants.ts:21` at v5.1.16, read; the schema's
/// "2MB").
pub const SOURCE_DEFAULT_MAX_FILE: u64 = 2 * 1024 * 1024;
/// The source's default `maxTrigramCount` (`constants.ts:22`, read).
pub const SOURCE_DEFAULT_MAX_TRIGRAMS: u64 = 20_000;

/// `environmentOverrides` (§6.6): reported by name and type only. Returns
/// `PERMISSION_SYNC_ENABLED` when it is a boolean override.
pub fn environment_overrides(
    items: &mut Vec<Item>,
    n: Option<Node<'_>>,
    content: &mut ContentPlan,
) -> (Option<bool>, Option<String>) {
    let Some(n) = n else {
        return (None, None);
    };
    let mut psync = None;
    let mut refused = None;
    if n.obj().is_none() {
        item(
            items,
            &n.ptr,
            Class::NotTranslated,
            "not an object; not carried",
        );
        return (None, None);
    }
    for (_, key, e) in n.entries() {
        let name = if walk::valid_conn_name(key) && key.len() <= 64 {
            key.to_string()
        } else {
            "(name not shown)".into()
        };
        let ty = e.get("type").and_then(|t| t.str());
        match ty {
            Some("token") => {
                let shape = e.get("value").map(|v| walk::token_shape(&v));
                match shape {
                    Some(TokenShape::Inline) | None => {
                        item(items, &e.ptr, Class::Secret, INLINE_SECRET)
                    }
                    Some(_) => item(
                        items,
                        &e.ptr,
                        Class::Secret,
                        format!(
                            "environment override {name}: a credential reference; not carried (lanternfish reads secrets from files)"
                        ),
                    ),
                }
            }
            Some("string") if key == "ALWAYS_INDEX_FILE_PATTERNS" => {
                // Patterns, not a credential: the one string value read.
                refused = refused.or(always_patterns(
                    items,
                    &e.ptr,
                    e.get("value").and_then(|v| v.str()),
                    content,
                ));
            }
            Some("string") => {
                item(
                    items,
                    &e.ptr,
                    Class::Secret,
                    format!(
                        "environment override {name}: a string value is present; it was not read \
                         (it may hold a credential)"
                    ),
                );
                env_direction(items, &e.ptr, key, &name);
            }
            Some("boolean") if key == "PERMISSION_SYNC_ENABLED" => {
                psync = e.get("value").and_then(|v| v.bool());
                item(
                    items,
                    &e.ptr,
                    Class::Translated,
                    "PERMISSION_SYNC_ENABLED read as the default of enforcePermissions",
                );
            }
            _ => env_direction(items, &e.ptr, key, &name),
        }
    }
    (psync, refused)
}

/// The characters a source `-large_file` pattern may hold to be carried:
/// the ones that mean the same in zoekt's pattern and lanternfish's glob.
fn carriable(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 1024
        && !p.starts_with('/')
        && !p.contains("//")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/*?".contains(&b))
}

/// A pattern as the report may show it: only glob characters, bounded,
/// and not credential-shaped ([`walk::token_like`]), so neither markup nor
/// a pasted token reaches the report; else its position.
fn shown(i: usize, p: &str) -> String {
    if p.len() <= 200
        && !walk::token_like(p)
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/*?{}[]!^+()|".contains(&b))
    {
        format!("{p:?}")
    } else {
        format!(
            "#{} (not shown: it holds characters the report does not print)",
            i + 1
        )
    }
}

/// `ALWAYS_INDEX_FILE_PATTERNS` (zoekt `-large_file`, one per pattern,
/// `zoekt.ts:15, 24`) onto `[index] always_index_content` (D42,
/// content-rules design §12). Split at commas (the source's separator was
/// not read: a pattern holding another separator has a character outside
/// [`carriable`] and is listed). Each carried pattern `p` becomes `p` and
/// `**/p`, so it matches at least what zoekt's match did whether that was
/// on the path or the base name (not read): lanternfish may index more,
/// never less, up to its 16 MiB ceiling. Every pattern not carried is
/// listed by name; nothing is dropped silently.
fn always_patterns(
    items: &mut Vec<Item>,
    ptr: &str,
    value: Option<&str>,
    content: &mut ContentPlan,
) -> Option<String> {
    let Some(value) = value else {
        item(
            items,
            ptr,
            Class::FalseNegative,
            "environment override ALWAYS_INDEX_FILE_PATTERNS: no string value; not carried, so \
             files the source indexed past its file-size cap by these patterns are path-only \
             here above max_content_bytes",
        );
        return None;
    };
    let mut carried: Vec<String> = Vec::new();
    let mut widened = false;
    for (i, raw) in value.split(',').enumerate() {
        let p = raw.trim();
        if p.is_empty() {
            // Listed, not skipped: what the source did with an empty
            // `-large_file` pattern was not read.
            item(
                items,
                ptr,
                Class::PossibleFalseNegative,
                format!(
                    "environment override ALWAYS_INDEX_FILE_PATTERNS: entry #{} is empty and not \
                     carried; whether the source matched any file with it was not read, so files \
                     it indexed past its file-size cap may be path-only here above \
                     max_content_bytes",
                    i + 1
                ),
            );
            continue;
        }
        if walk::token_like(p) {
            // A credential pasted here is never carried, shown or written.
            item(
                items,
                ptr,
                Class::Secret,
                format!(
                    "environment override ALWAYS_INDEX_FILE_PATTERNS: pattern #{} looks like a \
                     credential; it was not carried or shown",
                    i + 1
                ),
            );
            item(
                items,
                ptr,
                Class::FalseNegative,
                format!(
                    "environment override ALWAYS_INDEX_FILE_PATTERNS: pattern #{} not carried \
                     (it looks like a credential); the source indexed matching files past its \
                     file-size cap, lanternfish indexes them by path only above max_content_bytes",
                    i + 1
                ),
            );
            continue;
        }
        let globs = if p.starts_with("**/") {
            vec![p.to_string()]
        } else {
            vec![p.to_string(), format!("**/{p}")]
        };
        let fits = carriable(p)
            && carried.len() + globs.len() <= lanternfish_core::MAX_CONTENT_GLOBS
            && lanternfish_core::SkipRules::LEGACY_D2
                .with_globs(globs.clone(), vec![])
                .is_ok();
        if fits {
            // `**` is lanternfish's any-depth wildcard; whether zoekt's
            // large-file match reads it the same way was not read.
            widened |= globs.len() > 1 || p.len() != raw.len() || p.contains("**");
            for g in globs {
                if !carried.contains(&g) {
                    carried.push(g);
                }
            }
        } else {
            item(
                items,
                ptr,
                Class::FalseNegative,
                format!(
                    "environment override ALWAYS_INDEX_FILE_PATTERNS: pattern {} not carried (only \
                     letters, digits, '.', '_', '-', '/', '*' and '?' translate, at most {} globs); \
                     the source indexed matching files past its file-size cap, lanternfish indexes \
                     them by path only above max_content_bytes",
                    shown(i, p),
                    lanternfish_core::MAX_CONTENT_GLOBS
                ),
            );
        }
    }
    if carried.is_empty() {
        return None;
    }
    if widened {
        // The copies under `**/` (and trimmed spaces) may match more than
        // the source did: a widening, so the switch governs it.
        let text = "indexes more than the source: ALWAYS_INDEX_FILE_PATTERNS: each carried pattern \
                    is also written at any depth (under **/) and without surrounding spaces, and \
                    a '**' in it is read as any number of directories, because whether the \
                    source matched it against the whole path or the base name, and how it read \
                    '**', was not read; lanternfish may search the content of large files the source \
                    skipped by size. The size cap is a resource and noise limit, not an access \
                    control: lanternfish searching more inside repositories the same people can \
                    read is intended";
        match super::disposition(super::Widening::FileSizeCap) {
            super::Disposition::Listed(class) => item(items, ptr, class, text),
            super::Disposition::Refused => {
                return Some(format!(
                    "{ptr}: {text}; refused: the importer does not write a known widening, so \
                     nothing is written"
                ));
            }
        }
    }
    item(
        items,
        ptr,
        Class::PossibleFalseNegative,
        format!(
            "environment override ALWAYS_INDEX_FILE_PATTERNS: carried as [index] \
             always_index_content = [{}]. The source indexed matching files at any size; \
             lanternfish indexes them up to {CONTENT_CEILING} bytes (16 MiB), so the content of a \
             matching file larger than that is not searchable here",
            carried
                .iter()
                .map(|g| format!("{g:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );
    content.always = carried;
    None
}

/// What a non-credential environment override does to what the source
/// indexed (round 7): `ALWAYS_INDEX_FILE_PATTERNS` with a value that is not
/// a string is not carried; any other variable's effect was not read.
fn env_direction(items: &mut Vec<Item>, ptr: &str, key: &str, name: &str) {
    if key == "ALWAYS_INDEX_FILE_PATTERNS" {
        let none = always_patterns(items, ptr, None, &mut ContentPlan::default());
        debug_assert!(none.is_none());
    } else {
        item(
            items,
            ptr,
            Class::Residual,
            format!(
                "environment override {name}: not carried; whether it changed what the source \
                 indexed was not read"
            ),
        );
    }
}

fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

/// What a settings key does to the set of indexed content, against
/// lanternfish (round 7, review 6 item 2). One row per key of the v3
/// schema's `Settings`; `tests/sb_import_settings.rs` checks the rows
/// against the schema fixture, so a new key cannot pass unclassified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// Compared by value: `maxFileSize`, `maxTrigramCount`.
    ByValue,
    /// No effect on what is indexed or searchable; the text says why.
    NoEffect(&'static str),
}

const TIMING: &str = "when the source re-indexes or re-syncs, not what; lanternfish polls each \
     repo between [sync] min_interval_s and max_interval_s and re-lists every \
     perms.repo_sweep_interval_s";
const CONCURRENCY: &str = "how many jobs run at once, not what is indexed";
const PERM_SYNC: &str = "never carried: lanternfish's permission sync defaults (900 s) are \
     fresher, and a long interval against perms.max_staleness_s would deny everything (D4); \
     who may read, not what is indexed";

/// The settings table (see [`Dir`]).
pub const SETTINGS: &[(&str, Dir)] = &[
    ("maxFileSize", Dir::ByValue),
    ("maxTrigramCount", Dir::ByValue),
    ("reindexIntervalMs", Dir::NoEffect(TIMING)),
    ("resyncConnectionIntervalMs", Dir::NoEffect(TIMING)),
    ("resyncConnectionPollingIntervalMs", Dir::NoEffect(TIMING)),
    ("reindexRepoPollingIntervalMs", Dir::NoEffect(TIMING)),
    (
        "maxConnectionSyncJobConcurrency",
        Dir::NoEffect(CONCURRENCY),
    ),
    ("maxRepoIndexingJobConcurrency", Dir::NoEffect(CONCURRENCY)),
    ("maxKnowledgeScanJobConcurrency", Dir::NoEffect(CONCURRENCY)),
    (
        "maxRepoGarbageCollectionJobConcurrency",
        Dir::NoEffect(CONCURRENCY),
    ),
    (
        "maxAccountPermissionSyncJobConcurrency",
        Dir::NoEffect(CONCURRENCY),
    ),
    (
        "maxRepoPermissionSyncJobConcurrency",
        Dir::NoEffect(CONCURRENCY),
    ),
    (
        "repoGarbageCollectionGracePeriodMs",
        Dir::NoEffect(
            "how long the source keeps the shards of a removed repository, not what is indexed",
        ),
    ),
    (
        "repoIndexTimeoutMs",
        Dir::NoEffect("Sourcebot v5.1.16 does not read it (only its schema and defaults name it)"),
    ),
    (
        "enablePublicAccess",
        Dir::NoEffect(
            "not carried; lanternfish has no anonymous access (deprecated with no effect in the source since v6); who may read, not what is indexed",
        ),
    ),
    (
        "repoDrivenPermissionSyncIntervalMs",
        Dir::NoEffect(PERM_SYNC),
    ),
    (
        "userDrivenPermissionSyncIntervalMs",
        Dir::NoEffect(PERM_SYNC),
    ),
    (
        "experiment_repoDrivenPermissionSyncIntervalMs",
        Dir::NoEffect(PERM_SYNC),
    ),
    (
        "experiment_userDrivenPermissionSyncIntervalMs",
        Dir::NoEffect(PERM_SYNC),
    ),
];

/// `settings` (§6.1). The two caps are compared by value, whether or not
/// the file sets them (the source's defaults apply); every other key is
/// a row of [`SETTINGS`]. Returns the refusal text when a file-wide
/// widening's disposition is `Refused` ([`super::WIDENINGS`]).
pub fn settings(
    items: &mut Vec<Item>,
    n: Option<Node<'_>>,
    content: &mut ContentPlan,
) -> Option<String> {
    let (mut max_file, mut max_tri) = (None, None);
    if let Some(n) = &n {
        for (_, key, e) in n.entries() {
            match SETTINGS.iter().find(|(k, _)| *k == key).map(|(_, d)| *d) {
                Some(Dir::ByValue) if key == "maxFileSize" => max_file = number(e.v),
                Some(Dir::ByValue) => max_tri = number(e.v),
                Some(Dir::NoEffect(why)) => item(items, &e.ptr, Class::NotTranslated, why),
                None => item(
                    items,
                    &e.ptr,
                    Class::Residual,
                    "a setting this build does not know; its effect on what the source indexed \
                     is unverified",
                ),
            }
        }
    }
    let mut refused = None;
    let mut wider = |items: &mut Vec<Item>, w: super::Widening, ptr: &str, text: String| {
        match super::disposition(w) {
            super::Disposition::Listed(class) => item(items, ptr, class, text),
            super::Disposition::Refused => {
                refused.get_or_insert(format!(
                    "{ptr}: {text}; refused: the importer does not write a known widening, so \
                     nothing is written"
                ));
            }
        }
    };
    let dflt = |set: bool| if set { "" } else { " (its default)" };
    let cap = max_file.unwrap_or(SOURCE_DEFAULT_MAX_FILE);
    let ptr = "/settings/maxFileSize";
    // The schema rejects 0 before this point; kept so a schema change
    // cannot turn it into a silent widening.
    // D42: the cap is carried as `[index] max_content_bytes` (written only
    // when it differs from lanternfish's default, 2 MiB, which is also the
    // source's), bounded by the 16 MiB ceiling.
    if cap == 0 {
        wider(
            items,
            super::Widening::FileSizeCap,
            ptr,
            format!(
                "indexes more than the source: file-size cap: the source's maxFileSize is 0, so it \
                 searched no file's content by size; lanternfish's cap is at least 1 byte, so its \
                 default ({CONTENT_CAP} bytes) is kept and content up to it is searchable here. The \
                 source's cap is a resource and noise limit, not an access control: lanternfish \
                 searching more inside repositories the same people can read is intended"
            ),
        );
    } else if cap > CONTENT_CEILING {
        content.max_content_bytes = Some(CONTENT_CEILING);
        item(
            items,
            ptr,
            Class::FalseNegative,
            format!(
                "file-size cap {cap} bytes not carried whole: over lanternfish's 16 MiB ceiling, so \
                 max_content_bytes = {CONTENT_CEILING} is written; the content of files of {} to \
                 {cap} bytes is not searchable here (lanternfish indexes them by path only)",
                CONTENT_CEILING + 1
            ),
        );
    } else {
        if cap != CONTENT_CAP {
            content.max_content_bytes = Some(cap);
        }
        item(
            items,
            ptr,
            Class::Residual,
            format!(
                "file-size cap carried: max_content_bytes = {cap}{}{}, the same cap on both sides; \
                 lanternfish searches the content of a file of exactly that size, and whether the \
                 source's indexer (zoekt-git-index -file_limit) does was not read",
                dflt(max_file.is_some()),
                if cap == CONTENT_CAP {
                    " (lanternfish's default too, so no setting is written)"
                } else {
                    ""
                }
            ),
        );
    }
    let tri = max_tri.unwrap_or(SOURCE_DEFAULT_MAX_TRIGRAMS);
    wider(
        items,
        super::Widening::TrigramCap,
        "/settings/maxTrigramCount",
        format!(
            "indexes more than the source: trigram cap: the source ran its indexer with \
             -max_trigram_count {tri}{} (zoekt.ts:20, read), which skips the content of a file \
             with more trigrams than that; lanternfish has no trigram cap and searches the \
             content of every text file up to its content cap, so such files are searchable here and \
             were not in the source. The cap is a resource and noise limit, not an access \
             control: lanternfish searching more inside repositories the same people can read \
             is intended. Every import has this difference (how the indexer counts trigrams \
             was not read)",
            dflt(max_tri.is_some())
        ),
    );
    refused
}

/// `contexts` (§6.2): no search contexts in lanternfish.
pub fn contexts(items: &mut Vec<Item>, n: Option<Node<'_>>) {
    let Some(n) = n else { return };
    for (_, _, e) in n.entries() {
        item(
            items,
            &e.ptr,
            Class::NotTranslated,
            "search contexts are not translated (lanternfish has none)",
        );
    }
}

/// `models` (§6.3): not translated; every string under it is a possible
/// inline secret, by location.
pub fn models(items: &mut Vec<Item>, n: Option<Node<'_>>) {
    let Some(n) = n else { return };
    item(
        items,
        &n.ptr,
        Class::NotTranslated,
        "language-model settings are not translated (server-side AI is not adopted)",
    );
    for s in n.strings() {
        if s.ptr.ends_with("/env") || s.ptr.ends_with("/googleCloudSecret") {
            item(
                items,
                &s.ptr,
                Class::Secret,
                "a credential reference of a language-model setting; not carried",
            );
        } else {
            item(
                items,
                &s.ptr,
                Class::Secret,
                "a possible inline secret of a language-model setting; it was not read into any \
                 output",
            );
        }
    }
}

fn token_item(items: &mut Vec<Item>, n: &Node<'_>, what: &str) {
    match walk::token_shape(n) {
        TokenShape::Inline => item(items, &n.ptr, Class::Secret, INLINE_SECRET),
        _ => item(
            items,
            &n.ptr,
            Class::Secret,
            format!("{what}: a credential reference; not carried"),
        ),
    }
}

/// `identityProviders` (§6.5): not translated into `[auth]`; the report's
/// sign-in section says what to configure.
pub fn identity_providers(items: &mut Vec<Item>, n: Option<Node<'_>>) {
    let Some(n) = n else { return };
    let Some(list) = n.arr() else {
        item(
            items,
            &n.ptr,
            Class::NotTranslated,
            "not a list; not carried",
        );
        return;
    };
    for e in list {
        let provider = e
            .get("provider")
            .and_then(|p| p.str())
            .filter(|p| {
                !p.is_empty()
                    && p.len() <= 32
                    && p.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            .unwrap_or("(provider not shown)");
        let text = match e.get("purpose").and_then(|p| p.str()) {
            Some("account_linking") => format!(
                "account-linking provider {provider}: lanternfish links callers to host accounts \
                 by stable account id, with IdP link claims ([auth.oidc.link_claims]) or operator \
                 links ([[principal]] links); usernames and e-mail are refused"
            ),
            _ => format!(
                "sign-in provider {provider}: lanternfish signs in with OIDC; set [auth.oidc] \
                 (issuer, audience, principal_prefix, principal_claim; oid on Entra) and, for the \
                 web UI, [serve.ui.oidc]"
            ),
        };
        item(items, &e.ptr, Class::NotTranslated, text);
        for k in ["clientId", "clientSecret", "issuer", "audience"] {
            if let Some(t) = e.get(k) {
                token_item(items, &t, "an identity-provider value");
            }
        }
    }
}

/// One `apps[]` entry (S23), validated for use by a GitHub connection.
#[derive(Debug)]
pub struct App {
    pub ptr: String,
    /// `deploymentHostname`, lowercased, when valid (default
    /// `github.com`).
    pub host: Option<String>,
    /// The App id, when it passes the `app_id` rule.
    pub id: Option<String>,
    /// The private key's reference, described.
    pub key_desc: String,
    pub key_ptr: String,
}

fn hostname_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
}

/// `apps` (§6.4): GitHub Apps, used by the GitHub connection on the same
/// host; the rest are reported as not translated at the end.
pub fn apps(items: &mut Vec<Item>, n: Option<Node<'_>>) -> Vec<App> {
    let mut out = Vec::new();
    let Some(n) = n else { return out };
    let Some(list) = n.arr() else {
        item(
            items,
            &n.ptr,
            Class::NotTranslated,
            "not a list; not carried",
        );
        return out;
    };
    for e in list {
        let is_github = e.get("type").and_then(|t| t.str()) == Some("github");
        let host = match e.get("deploymentHostname") {
            None => Some("github.com".to_string()),
            Some(h) => h
                .str()
                .map(str::to_ascii_lowercase)
                .filter(|h| hostname_ok(h)),
        };
        let id = e
            .get("id")
            .and_then(|i| match i.v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| super::app_id_ok(s));
        let (key_desc, key_ptr) = match e.get("privateKey") {
            None => ("none".to_string(), e.ptr.clone()),
            Some(k) => {
                let d = match walk::token_shape(&k) {
                    TokenShape::Env(Some(name)) => format!("environment variable {name}"),
                    TokenShape::Env(None) => {
                        "an environment variable (its name is not shown)".into()
                    }
                    TokenShape::Gcp(Some(r)) => format!("Google Cloud secret {r}"),
                    TokenShape::Gcp(None) => "a Google Cloud secret (its name is not shown)".into(),
                    TokenShape::Inline => {
                        item(items, &k.ptr, Class::Secret, INLINE_SECRET);
                        "an inline private key (not read)".into()
                    }
                };
                (d, k.ptr.clone())
            }
        };
        out.push(App {
            ptr: e.ptr.clone(),
            host: if is_github { host } else { None },
            id,
            key_desc,
            key_ptr,
        });
    }
    out
}

/// Apps no GitHub connection used.
pub fn apps_unused(items: &mut Vec<Item>, apps: &[App], used: &BTreeSet<usize>) {
    for (i, a) in apps.iter().enumerate() {
        if !used.contains(&i) {
            item(
                items,
                &a.ptr,
                Class::NotTranslated,
                "this app is not used by any translated GitHub connection on its host",
            );
        }
    }
}

/// What in the input decides which file-wide false-negative classes can
/// apply (§11.3, round 6): each is emitted only where it can lose
/// something the source indexed, since every one makes the exit code 2.
#[derive(Debug, Default)]
pub struct GlobalFacts {
    /// A connection lists branch patterns (only then can a hard-excluded
    /// branch be one the source indexed).
    pub branch_patterns: bool,
    /// A GitHub, GitLab or Azure DevOps connection (disabled repositories),
    /// or a Gerrit one (hidden projects).
    pub disabled_kinds: bool,
    /// A connection selects by name (owners, groups, projects,
    /// workspaces, repositories) rather than by URL or "everything".
    pub name_selection: bool,
    /// A connection holds an exclusion or a branch or tag pattern: matched
    /// as Sourcebot v5.1.16 matches it, unverified for v6.x.
    pub patterns: bool,
}

impl GlobalFacts {
    pub fn of(conns: Option<Node<'_>>) -> Self {
        let mut f = GlobalFacts::default();
        let Some(c) = conns else {
            return f;
        };
        for (_, _, n) in c.entries() {
            let ty = n.get("type").and_then(|t| t.str()).unwrap_or("");
            let nonempty = |k: &'static str| {
                n.get(k)
                    .and_then(|a| a.arr())
                    .is_some_and(|a| !a.is_empty())
            };
            if n.get("revisions")
                .and_then(|r| r.get("branches"))
                .and_then(|a| a.arr())
                .is_some_and(|a| !a.is_empty())
            {
                f.branch_patterns = true;
            }
            let rev = n.get("revisions");
            let excl = n.get("exclude");
            let any_list = |o: Option<Node<'_>>, keys: &[&'static str]| {
                o.is_some_and(|o| {
                    keys.iter().any(|k| {
                        o.get(k)
                            .and_then(|a| a.arr())
                            .is_some_and(|a| !a.is_empty())
                    })
                })
            };
            if any_list(rev, &["branches", "tags"])
                || any_list(excl, &["repos", "projects", "topics"])
            {
                f.patterns = true;
            }
            if matches!(ty, "github" | "gitlab" | "azuredevops" | "gerrit") {
                f.disabled_kinds = true;
            }
            let names = ["orgs", "users", "repos", "groups", "projects", "workspaces"]
                .into_iter()
                .any(nonempty);
            if ty != "git" && names {
                f.name_selection = true;
            }
        }
        f
    }
}

/// The file-wide false-negative classes that can apply to this input
/// (§11.3). The content cap has its own item under `settings` (§6.1).
pub fn global_classes(items: &mut Vec<Item>, f: &GlobalFacts) {
    let all = [
        (
            f.branch_patterns,
            "refs/heads/dependabot/**, refs/heads/renovate/** and each host kind's internal refs \
             (GitHub merge-queue branches, GitLab merge-request refs, Gerrit meta refs, …) are \
             never indexed (policy hard exclusions)",
        ),
        (
            f.disabled_kinds,
            "disabled repositories (GitHub, GitLab, Azure DevOps) and Gerrit hidden projects are \
             never indexed",
        ),
        (
            f.name_selection,
            "a selection spelled with a different letter case than the host's own name may not \
             match (selections are matched case-sensitively, so nothing the source did not select \
             is indexed)",
        ),
    ];
    for (on, t) in all {
        if on {
            item(items, "", Class::FalseNegative, t);
        }
    }
    if f.patterns {
        item(
            items,
            "",
            Class::Residual,
            "exclusion and revision patterns are translated as Sourcebot v5.1.16 matches them; \
             Sourcebot v6.x is closed source and whether its matching changed is unverified",
        );
    }
}
