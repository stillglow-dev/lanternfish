//! Bitbucket Data Center REST shapes, parsed from untrusted bytes.
//!
//! Source: the 10.5 REST swagger [BD8] (`dac-static.atlassian.com/server/
//! bitbucket/10.5.swagger.v3.json`) and the webhook payload page [BD11].
//! Where the swagger leaves a shape empty or is wrong, the field is marked
//! **inferred** below; the opt-in stand test (design §18.8) is what confirms
//! it. Only fields the adapter uses are declared; unknown fields are
//! ignored. Every name that later reaches a URL path, a query or a grant goes
//! through a validator here.

use serde::Deserialize;

/// A paged response (`start`/`limit`/`isLastPage`/`nextPageStart` [BD19]).
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct Paged<T> {
    #[serde(default)]
    pub values: Option<Vec<T>>,
    #[serde(default)]
    pub start: Option<u64>,
    #[serde(rename = "isLastPage", default)]
    pub is_last_page: Option<bool>,
    #[serde(rename = "nextPageStart", default)]
    pub next_page_start: Option<u64>,
}

/// `RestProject` (swagger-confirmed: `id`, `key`, `public`, `type`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WProject {
    pub id: i64,
    pub key: String,
    #[serde(default)]
    pub public: bool,
    /// `NORMAL` or `PERSONAL`.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
}

impl WProject {
    pub fn personal(&self) -> bool {
        self.kind.as_deref() == Some("PERSONAL") || self.key.starts_with('~')
    }
}

/// A repository reference inside another object (fork `origin`, PR refs,
/// webhook payloads). Only the id is trusted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepoId {
    pub id: i64,
}

/// `RestRepository` (swagger-confirmed fields; `defaultBranch` is
/// write-only there, so it is not read).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepo {
    pub id: i64,
    pub slug: String,
    pub project: WProject,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub archived: bool,
    /// `AVAILABLE`, `INITIALISING`, `INITIALISATION_FAILED`, `OFFLINE`.
    #[serde(default)]
    pub state: Option<String>,
    #[serde(rename = "scmId", default)]
    pub scm_id: Option<String>,
    #[serde(default)]
    pub origin: Option<WRepoId>,
}

/// `RestApplicationUser` / `RestDetailedUser` (swagger-confirmed).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WUser {
    pub id: i64,
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub active: Option<bool>,
}

/// `RestPermittedUser` (swagger-confirmed). The swagger types the global
/// `/admin/permissions/users` listing as `RestPermittedGroup`, which cannot
/// carry a user; the user shape is **inferred** there.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPermittedUser {
    pub user: WUser,
    pub permission: String,
}

/// `RestDetailedGroup` (swagger-confirmed `name`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WGroup {
    pub name: String,
}

/// `RestPermittedGroup` (swagger-confirmed).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPermittedGroup {
    pub group: WGroup,
    pub permission: String,
}

/// `RestPermitted` (swagger-confirmed), from `/permissions/{p}/all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WPermitted {
    pub permitted: bool,
}

/// One `/permissions/search` entry. The swagger documents no response body
/// for this endpoint; the shape is **inferred** (a user or a group plus a
/// level, as in the other permission listings).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WSearchEntry {
    #[serde(default)]
    pub user: Option<WUser>,
    #[serde(default)]
    pub group: Option<WGroup>,
    #[serde(default)]
    pub permission: Option<String>,
}

/// `RestWebhook`. The swagger schema has no `id`; real answers carry one
/// (**inferred**). `configuration.secret` is the documented HMAC secret
/// field [BD13].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WHook {
    pub id: i64,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub events: Vec<String>,
}

/// `RestDetailedInvocation` (swagger-confirmed `start`, `finish`; millis).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WInvocation {
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub finish: Option<i64>,
}

impl WInvocation {
    pub fn at(&self) -> Option<i64> {
        self.finish.or(self.start)
    }
}

/// `RestInvocationHistory`. Empty in the swagger: the three field names are
/// **inferred** from the webhook statistics UI [BD13].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WStats {
    #[serde(rename = "lastSuccess", default)]
    pub last_success: Option<WInvocation>,
    #[serde(rename = "lastFailure", default)]
    pub last_failure: Option<WInvocation>,
    #[serde(rename = "lastError", default)]
    pub last_error: Option<WInvocation>,
}

/// `RestAccessToken`. The swagger lists `id`, `name`, `createdDate` only;
/// `expiryDate` (epoch millis) is **inferred** from [BD7]'s optional expiry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WToken {
    pub id: String,
    #[serde(rename = "expiryDate", default)]
    pub expiry_date: Option<i64>,
}

/// `RestApplicationProperties` (swagger-confirmed `version`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WAppProps {
    pub version: String,
}

/// `RestPullRequestRef` (swagger-confirmed `id`, `repository`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPullRef {
    pub id: String,
    pub repository: WRepoId,
}

/// `RestPullRequest` (swagger-confirmed).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPull {
    pub id: i64,
    #[serde(rename = "fromRef")]
    pub from_ref: WPullRef,
    #[serde(rename = "toRef")]
    pub to_ref: WPullRef,
    #[serde(rename = "updatedDate", default)]
    pub updated_date: Option<i64>,
}

/// `RestMinimalRef` (swagger-confirmed), from `/default-branch`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WMinimalRef {
    pub id: String,
}

/// The PR part of a `pr:*` payload [BD11].
#[derive(Debug, Clone, Deserialize)]
pub struct WPayloadPr {
    #[serde(rename = "fromRef", default)]
    pub from_ref: Option<WPullRef>,
    #[serde(rename = "toRef", default)]
    pub to_ref: Option<WPullRef>,
}

/// A webhook payload [BD11]: `repository` on `repo:refs_changed`, `old` and
/// `new` on `repo:modified`, `pullRequest` on `pr:*`. Changes and commits are
/// ignored (S2).
#[derive(Debug, Clone, Deserialize)]
pub struct WPayload {
    #[serde(rename = "eventKey", default)]
    pub event_key: Option<String>,
    #[serde(default)]
    pub repository: Option<WRepoId>,
    #[serde(default)]
    pub new: Option<WRepoId>,
    #[serde(default)]
    pub old: Option<WRepoId>,
    #[serde(rename = "pullRequest", default)]
    pub pull_request: Option<WPayloadPr>,
}

/// A project key: `[A-Za-z0-9_]` (normal), or `~` plus a user slug
/// (personal). Up to 128 bytes.
pub fn valid_key(k: &str) -> bool {
    match k.strip_prefix('~') {
        Some(u) => valid_user_slug(u),
        None => {
            !k.is_empty()
                && k.len() <= 128
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
    }
}

/// A repo slug: `[A-Za-z0-9._-]`, not starting with `.` or `-`, no `..`.
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['.', '-'])
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A user slug as it may appear in a path (`/access-tokens/.../users/{s}`,
/// a personal key): `[A-Za-z0-9._@-]`, no `..`.
pub fn valid_user_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
}

/// A group name used as a subject id and as a (percent-encoded) query
/// value: printable, no control bytes, at most 255 bytes.
pub fn valid_group(g: &str) -> bool {
    !g.is_empty() && g.len() <= 255 && !g.chars().any(char::is_control)
}

/// Percent-encode a query value (RFC 3986 unreserved bytes pass).
pub fn encode_query(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Standard base64 (for the `Basic` header), padded.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// `major.minor` of a version string (`10.2.1` → `(10, 2)`).
pub fn major_minor(v: &str) -> Option<(u32, u32)> {
    let mut it = v.trim().split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it
        .next()
        .map(|m| {
            m.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators() {
        assert!(valid_key("ACME"));
        assert!(valid_key("ACME_2"));
        assert!(valid_key("~alice"));
        assert!(valid_key("~a.b@example.test"));
        assert!(!valid_key(""));
        assert!(!valid_key("AC/ME"));
        assert!(!valid_key("~"));
        assert!(!valid_key("~../x"));
        assert!(valid_slug("core-api"));
        assert!(valid_slug("a.b_c"));
        assert!(!valid_slug(".."));
        assert!(!valid_slug(".hidden"));
        assert!(!valid_slug("-x"));
        assert!(!valid_slug("a/b"));
        assert!(!valid_slug("a%2e"));
        assert!(valid_group("stash-users"));
        assert!(valid_group("Team A"));
        assert!(!valid_group("bad\ngroup"));
        assert_eq!(encode_query("Team A&b=c"), "Team%20A%26b%3Dc");
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
    }

    #[test]
    fn versions() {
        assert_eq!(major_minor("10.2.1"), Some((10, 2)));
        assert_eq!(major_minor("9.4"), Some((9, 4)));
        assert_eq!(major_minor("10.5.0-rc1"), Some((10, 5)));
        assert_eq!(major_minor("x"), None);
    }
}
