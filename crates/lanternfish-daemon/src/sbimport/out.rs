//! The output-string choke point (design `sb-import.md` §10.4): every
//! string that reaches a generated file passes a typed check here.
//!
//! - [`Checked<T>`] has a private field and only [`Deref`]: it is built
//!   only by [`check_host`], [`check_policy`] and [`check_path`], and the
//!   writers in `emit` accept nothing else, so the compiler (not a grep)
//!   keeps an unchecked host, policy or path out of a generated file.
//! - The checkers destructure every struct exhaustively (no `..`): a new
//!   field in `HostConfig`, `PolicySpec` or any nested struct breaks the
//!   build here until it is given a rule.
//! - Each string is checked against the allowlist of its [`Field`] kind,
//!   then against [`invisible`], a denylist of Unicode control, format,
//!   separator, variation-selector and filler characters (a second line:
//!   most of them are outside every allowlist already).
//! - A value that fails is never echoed: the error names the field kind
//!   only.

use std::ops::Deref;
use std::path::{Path, PathBuf};

use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::policy::{
    BudgetSpec, DefaultSpec, MatchSpec, PolicyDoc, PolicySpec, RefsSpec,
};

use crate::config::{BbcHostConfig, HostConfig, PlainRepoConfig, SyncIdentity};
use crate::github::{GitHubHostConfig, GitHubOrgConfig};

/// The longest string any field may hold.
pub const MAX_LEN: usize = 4096;

/// A value that passed its checker. Read-only: no `DerefMut`, no
/// `into_inner`.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked<T>(T);

impl<T> Deref for Checked<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// The kind of a string field, with its allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// Host ids, kinds, credential kinds, scopes, policy names, app ids:
    /// ASCII letters, digits, `_ - . :`.
    Ident,
    /// Logins, usernames, workspaces: printable ASCII, no space.
    Login,
    /// URLs: printable ASCII, no space, plus non-ASCII letters and digits.
    Url,
    /// Filesystem and repository paths: printable ASCII, space, and
    /// non-ASCII letters and digits.
    Path,
    /// Policy globs: as [`Field::Path`].
    Glob,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Self::Ident => "identifier",
            Self::Login => "login or username",
            Self::Url => "URL",
            Self::Path => "path",
            Self::Glob => "policy pattern",
        }
    }

    fn allows(self, c: char) -> bool {
        match self {
            Self::Ident => c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'),
            Self::Login => c.is_ascii_graphic(),
            Self::Url => c.is_ascii_graphic() || (!c.is_ascii() && c.is_alphanumeric()),
            Self::Path | Self::Glob => {
                c.is_ascii_graphic() || c == ' ' || (!c.is_ascii() && c.is_alphanumeric())
            }
        }
    }
}

/// Characters no generated file may hold, whatever the field: Unicode
/// controls (Cc), format characters (Cf, including U+00AD, U+200B,
/// U+2060, U+FEFF and the tag block U+E0000-U+E007F), line and paragraph
/// separators (Zl, Zp), variation selectors, the Mongolian free variation
/// selectors, the combining grapheme joiner, and the Hangul fillers that
/// Unicode classes as letters but that render as nothing.
pub fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061c}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08e2}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1345f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// Check one string. The error names the field kind, never the value.
pub fn check_str(f: Field, s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > MAX_LEN {
        return Err(format!("a {} must be 1-{MAX_LEN} bytes", f.name()));
    }
    if s.chars().any(|c| invisible(c) || !f.allows(c)) {
        return Err(format!(
            "a {} holds a character this importer does not write (an invisible, \
             control or format character, or one outside the characters a {} may hold)",
            f.name(),
            f.name()
        ));
    }
    Ok(())
}

fn strs<'a>(f: Field, v: impl IntoIterator<Item = &'a String>) -> Result<(), String> {
    v.into_iter().try_for_each(|s| check_str(f, s))
}

fn opt(f: Field, v: &Option<String>) -> Result<(), String> {
    v.as_ref().map_or(Ok(()), |s| check_str(f, s))
}

fn path_ok(p: &Path) -> Result<(), String> {
    let s = p
        .to_str()
        .ok_or_else(|| "a path is not valid UTF-8".to_string())?;
    check_str(Field::Path, s)
}

/// Check a path the generated config names (data dir, tokens file, policy
/// file).
pub fn check_path(p: PathBuf) -> Result<Checked<PathBuf>, String> {
    path_ok(&p)?;
    Ok(Checked(p))
}

fn unset(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!(
            "internal: the importer set {what}, which it never writes; please report this"
        ))
    }
}

fn sync_identity(si: &SyncIdentity) -> Result<(), String> {
    let SyncIdentity {
        cred_kind,
        secret,
        username,
        scopes,
        expires_at,
    } = si;
    unset(expires_at.is_none(), "sync_identity.expires_at")?;
    check_str(Field::Ident, cred_kind)?;
    match secret {
        SecretRef::File(p) => path_ok(p)?,
        SecretRef::Env(_) => unset(false, "an environment secret handle")?,
    }
    opt(Field::Login, username)?;
    strs(Field::Ident, scopes)
}

/// Check every field of a host the importer generated.
pub fn check_host(h: HostConfig) -> Result<Checked<HostConfig>, String> {
    {
        let HostConfig {
            id,
            kind,
            display,
            base_url,
            ca_file,
            sync_identity: si,
            policy_file,
            webhooks,
            max_staleness_s,
            anonymous_public,
            ado,
            repos,
            bbc,
            github,
            gitlab,
            allow_insecure_git_protocol,
            fsck_skip,
        } = &h;
        check_str(Field::Ident, id)?;
        check_str(Field::Ident, kind)?;
        check_str(Field::Url, base_url)?;
        unset(display.is_none(), "display")?;
        unset(ca_file.is_none(), "ca_file")?;
        unset(policy_file.is_none(), "policy_file")?;
        unset(!webhooks, "webhooks")?;
        unset(max_staleness_s.is_none(), "max_staleness_s")?;
        unset(anonymous_public.is_none(), "anonymous_public")?;
        unset(ado.is_none(), "ado")?;
        unset(gitlab.is_none(), "gitlab")?;
        unset(!allow_insecure_git_protocol, "allow_insecure_git_protocol")?;
        unset(fsck_skip.is_empty(), "fsck_skip")?;
        if let Some(si) = si {
            sync_identity(si)?;
        }
        for r in repos {
            let PlainRepoConfig {
                path,
                url,
                default_branch,
                visibility: _,
            } = r;
            check_str(Field::Path, path)?;
            check_str(Field::Url, url)?;
            opt(Field::Path, default_branch)?;
        }
        if let Some(b) = bbc {
            let BbcHostConfig {
                workspaces,
                workspace_uuids,
                git_base,
                inventory_identity,
                hooks_identity,
                scaled_rest_per_hour,
                perms_rest_per_hour,
                user_listing_denies: _,
                user_calls_per_hour,
                page_len,
                user_tokens,
            } = b;
            strs(Field::Login, workspaces)?;
            unset(
                git_base.is_none()
                    && workspace_uuids.is_empty()
                    && inventory_identity.is_none()
                    && hooks_identity.is_none()
                    && scaled_rest_per_hour.is_none()
                    && perms_rest_per_hour.is_none()
                    && user_calls_per_hour.is_none()
                    && page_len.is_none()
                    && user_tokens.is_empty(),
                "a Bitbucket Cloud setting",
            )?;
        }
        if let Some(g) = github {
            let GitHubHostConfig {
                app_id,
                deployment: _,
                git_base,
                internal_audience,
                rest_per_hour,
                downscope_token,
                user_listing_denies,
                user_calls_per_hour,
                page_len,
                hooks_identity,
                orgs,
                user_tokens,
            } = g;
            opt(Field::Ident, app_id)?;
            unset(
                git_base.is_none()
                    && internal_audience.is_none()
                    && rest_per_hour.is_none()
                    && downscope_token.is_none()
                    && !user_listing_denies
                    && user_calls_per_hour.is_none()
                    && page_len.is_none()
                    && hooks_identity.is_none()
                    && user_tokens.is_empty(),
                "a GitHub setting",
            )?;
            for o in orgs {
                let GitHubOrgConfig { login, id: _ } = o;
                check_str(Field::Login, login)?;
            }
        }
    }
    Ok(Checked(h))
}

fn refs_ok(r: &RefsSpec) -> Result<(), String> {
    let RefsSpec {
        include,
        exclude,
        open_pr_sources: _,
        active_within,
        max_refs: _,
        max_tags: _,
    } = r;
    strs(Field::Glob, include)?;
    strs(Field::Glob, exclude)?;
    opt(Field::Ident, active_within)
}

fn budget_ok(b: &BudgetSpec) -> Result<(), String> {
    let BudgetSpec { max_mirror_bytes } = b;
    opt(Field::Ident, max_mirror_bytes)
}

/// Check every string of a generated policy document.
pub fn check_policy(d: PolicyDoc) -> Result<Checked<PolicyDoc>, String> {
    {
        let PolicyDoc { policy, default } = &d;
        for s in policy {
            let PolicySpec {
                name,
                matcher,
                refs,
                budget,
                skip_repo: _,
            } = s;
            check_str(Field::Ident, name)?;
            let MatchSpec {
                repos,
                exclude_repos,
                forks: _,
                archived: _,
                personal: _,
                ignore_case: _,
            } = matcher;
            strs(Field::Glob, repos)?;
            strs(Field::Glob, exclude_repos)?;
            refs_ok(refs)?;
            budget_ok(budget)?;
        }
        if let Some(DefaultSpec { refs, budget }) = default {
            refs_ok(refs)?;
            budget_ok(budget)?;
        }
    }
    Ok(Checked(d))
}

/// Report text: printable characters only, none of [`invisible`]. Text
/// that fails is replaced whole by a fixed sentence (never echoed in part).
pub fn report_text(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars()
        .all(|c| !invisible(c) && (c == ' ' || !c.is_whitespace()))
    {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Borrowed(
            "(text withheld: it holds a character the report does not show; please report this)",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listed ranges, every code point, against every field.
    #[test]
    fn every_listed_code_point_is_refused_everywhere() {
        let ranges: &[(u32, u32)] = &[
            (0x0000, 0x001f),
            (0x007f, 0x009f),
            (0x00ad, 0x00ad),
            (0x200b, 0x200f),
            (0x2028, 0x202e),
            (0x2060, 0x206f),
            (0xfe00, 0xfe0f),
            (0xfeff, 0xfeff),
            (0xe0000, 0xe007f),
            (0xe0100, 0xe01ef),
            (0x115f, 0x1160),
            (0x3164, 0x3164),
            (0xffa0, 0xffa0),
        ];
        let fields = [
            Field::Ident,
            Field::Login,
            Field::Url,
            Field::Path,
            Field::Glob,
        ];
        let mut n = 0;
        for &(a, b) in ranges {
            for cp in a..=b {
                let Some(c) = char::from_u32(cp) else {
                    continue;
                };
                for f in fields {
                    assert!(check_str(f, &format!("a{c}b")).is_err(), "{f:?} U+{cp:04X}");
                }
                assert!(
                    matches!(report_text(&format!("a{c}b")), std::borrow::Cow::Borrowed(t) if t.starts_with("(text withheld")),
                    "U+{cp:04X}"
                );
                n += 1;
            }
        }
        assert_eq!(n, 483, "every code point of the listed ranges");
        // Unicode whitespace other than U+0020 is outside every allowlist.
        for c in ['\u{a0}', '\u{2000}', '\u{3000}', '\u{1680}'] {
            for f in fields {
                assert!(check_str(f, &format!("a{c}b")).is_err(), "{f:?} {c:?}");
            }
        }
    }

    #[test]
    fn allowlists_per_field() {
        assert!(check_str(Field::Ident, "gh-acme_2.x:y").is_ok());
        assert!(check_str(Field::Ident, "a b").is_err());
        assert!(check_str(Field::Ident, "a/b").is_err());
        assert!(check_str(Field::Login, "lf-bot@corp").is_ok());
        assert!(check_str(Field::Login, "caf\u{e9}").is_err());
        assert!(check_str(Field::Login, "a b").is_err());
        assert!(check_str(Field::Url, "https://h.test/caf\u{e9}").is_ok());
        assert!(check_str(Field::Url, "https://h.test/a b").is_err());
        assert!(check_str(Field::Path, "a b/caf\u{e9}/\u{5d0}").is_ok());
        assert!(check_str(Field::Glob, "gh:a\"b#c=d'e/]]").is_ok());
        assert!(check_str(Field::Path, "").is_err());
        assert!(check_str(Field::Path, &"a".repeat(MAX_LEN + 1)).is_err());
    }
}
