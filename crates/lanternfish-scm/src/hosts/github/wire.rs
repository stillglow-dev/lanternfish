//! GitHub REST shapes, parsed from untrusted bytes (`scm-github.md` §2, §6).
//!
//! Source: the REST reference read 2026-12-02 ([GH10] repos, [GH11]
//! installations, [GH12] collaborators, [GH49] orgs, [GH50] apps, [GH62]
//! pulls; facts F11, F12, F22, F26, F31, F38 of the design). Only the
//! fields the adapter uses are declared; unknown fields are ignored. Fields
//! the documented schemas mark as required are still `Option` here so a row
//! without one is refused by the adapter with a useful `Protocol` message
//! rather than by the JSON parser. Every value that later reaches a URL
//! path, a query, a grant or a clone URL goes through a validator here.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::http::Response;
use crate::model::Visibility;

/// The pinned REST version (F1, OD7): sent on every request so a change of
/// GitHub's default cannot change response shapes under us.
pub const API_VERSION: &str = "2022-11-28";
/// The media type the REST reference documents for every endpoint.
pub const ACCEPT: &str = "application/vnd.github+json";
/// Requests need a valid `User-Agent` (F7).
pub const USER_AGENT: &str = "lanternfish-scm";
/// `per_page` maximum for the listings used (F6, F11, F12, F22).
pub const MAX_PER_PAGE: u32 = 100;
/// The GHES REST prefix (F3).
pub const SERVER_PREFIX: &str = "/api/v3";

/// An account reference (`owner`, `account`): `id` and `login`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WAccount {
    pub id: i64,
    #[serde(default)]
    pub login: Option<String>,
}

/// A minimal repository reference (`parent`, PR `head.repo`/`base.repo`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepoRef {
    pub id: i64,
    #[serde(default)]
    pub owner: Option<WAccount>,
}

/// `repository` / `minimal-repository` (F11): the fields of §6.2.
/// `clone_url`, `html_url` and every other URL are deliberately absent:
/// they are never used (S7).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepo {
    pub id: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub private: Option<bool>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub disabled: Option<bool>,
    #[serde(default)]
    pub fork: Option<bool>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub pushed_at: Option<String>,
    #[serde(default)]
    pub owner: Option<WAccount>,
    /// Only on the full repository object (`GET /repos/{o}/{r}`).
    #[serde(default)]
    pub parent: Option<WRepoRef>,
    /// The caller's own permissions on the row (user listings, F32).
    #[serde(default)]
    pub permissions: Option<WPerms>,
}

/// A `permissions` object (F26, F32). Only `pull` decides read; the
/// higher levels are kept for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WPerms {
    #[serde(default)]
    pub pull: Option<bool>,
    #[serde(default)]
    pub push: Option<bool>,
    #[serde(default)]
    pub admin: Option<bool>,
}

impl WPerms {
    /// Whether the row reads: `pull == true` and nothing else (§7.2).
    pub fn reads(p: Option<&WPerms>) -> Option<bool> {
        p.map(|p| p.pull == Some(true))
    }
}

/// `GET /installation/repositories` (F12): `total_count`,
/// `repositories[]`, `repository_selection`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WInstallationRepos {
    #[serde(default)]
    pub total_count: Option<u64>,
    #[serde(default)]
    pub repositories: Option<Vec<WRepo>>,
}

/// `GET /orgs/{org}` (F31): `id`, `login`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WOrg {
    pub id: i64,
    #[serde(default)]
    pub login: Option<String>,
}

/// `GET /orgs/{org}/installation` (F38): `id`, `account`,
/// `repository_selection`, `permissions`, `suspended_at`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WInstallation {
    pub id: i64,
    #[serde(default)]
    pub account: Option<WAccount>,
    #[serde(default)]
    pub repository_selection: Option<String>,
    #[serde(default)]
    pub permissions: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub suspended_at: Option<String>,
}

/// `POST /app/installations/{id}/access_tokens` (F38): `token`,
/// `expires_at`, `permissions`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct WAccessToken {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub permissions: Option<BTreeMap<String, String>>,
}

impl std::fmt::Debug for WAccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WAccessToken")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .field("permissions", &self.permissions)
            .finish()
    }
}

/// `GET /user` (the token's owner): `id`, `login`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WUser {
    pub id: i64,
    #[serde(default)]
    pub login: Option<String>,
}

/// One end of a pull request (`head`, `base`, F22): `ref`, `repo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPullEnd {
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// Null when the fork was deleted (Q20, ND): never a source.
    #[serde(default)]
    pub repo: Option<WRepoRef>,
}

/// `pull-request-simple` (F22): `number`, `state`, `head`, `base`,
/// `updated_at`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPull {
    pub number: i64,
    #[serde(default)]
    pub state: Option<String>,
    pub head: WPullEnd,
    pub base: WPullEnd,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// `collaborator` (F26): `id` and `permissions`. `login`, `role_name`,
/// `type`, `site_admin` and every URL are deliberately absent (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WCollaborator {
    pub id: i64,
    #[serde(default)]
    pub permissions: Option<WPerms>,
}

/// `simple-user` in `GET /orgs/{org}/members` (F30): `id` only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WMember {
    pub id: i64,
}

/// `GET /user/installations/{id}/repositories` (F32): the same envelope as
/// the installation listing.
pub type WUserInstallationRepos = WInstallationRepos;

/// An organisation hook's `config` (F65). `insecure_ssl` is documented as
/// a string or a number.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WHookConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub insecure_ssl: Option<serde_json::Value>,
}

impl WHookConfig {
    /// TLS verification is on: `insecure_ssl` is `"0"` or `0`.
    pub fn verifies_tls(&self) -> bool {
        match &self.insecure_ssl {
            Some(serde_json::Value::String(s)) => s == "0",
            Some(serde_json::Value::Number(n)) => n.as_i64() == Some(0),
            _ => false,
        }
    }
}

/// `org-hook` (F65): `id`, `active`, `events`, `config`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WHook {
    pub id: i64,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub config: Option<WHookConfig>,
}

/// `hook-delivery-item` (F65): the fields health reads.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WHookDelivery {
    #[serde(default)]
    pub status_code: Option<i64>,
    #[serde(default)]
    pub event: Option<String>,
}

/// The error envelope (`message`, `documentation_url`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WError {
    #[serde(default)]
    pub message: Option<String>,
}

/// How much of an error message is ever kept (it reaches error details).
pub const ERROR_TEXT_CAP: usize = 512;

/// The `message` of a JSON error body, with control characters dropped
/// and capped at [`ERROR_TEXT_CAP`] bytes; empty when the body is not
/// JSON or has no string `message`. Never the body's own bytes (R118): a
/// non-JSON body (a proxy's HTML page, say) is untrusted and is not
/// quoted; callers report the HTTP status instead.
pub fn error_text(body: &[u8]) -> String {
    let head = &body[..body.len().min(64 * 1024)];
    let raw = match serde_json::from_slice::<WError>(head) {
        Ok(WError { message: Some(m) }) => m,
        _ => return String::new(),
    };
    let mut out: String = raw.chars().filter(|c| !c.is_control()).collect();
    let mut end = out.len().min(ERROR_TEXT_CAP);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// Whether a response carries a rate-limit marker (F53): a 429, or a 403
/// with `retry-after`, `x-ratelimit-remaining: 0`, or "rate limit" in its
/// message. Only 403 and 429 can be rate limits; any other status is
/// classified on its own (a 200 with `remaining: 0` is still a usable
/// answer, and a 404 still fails closed).
pub fn rate_limited(r: &Response, message: &str) -> bool {
    match r.status {
        429 => true,
        403 => {
            r.header("retry-after").is_some()
                || r.header("x-ratelimit-remaining")
                    .is_some_and(|v| v.trim() == "0")
                || message.to_ascii_lowercase().contains("rate limit")
        }
        _ => false,
    }
}

/// A 400 whose message says the requested API version is not supported
/// (F2): the platform retired our pinned version.
pub fn api_version_unsupported(status: u16, message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    status == 400 && (m.contains("api version") || m.contains("x-github-api-version"))
}

/// A 422 "endpoint has been spammed" answer (§10 row 13): transient.
pub fn spammed(status: u16, message: &str) -> bool {
    status == 422 && message.to_ascii_lowercase().contains("spammed")
}

/// An organisation login: `[A-Za-z0-9-]`, 1..=39 bytes, not starting or
/// ending with `-` (§4.4; the charset is U and chosen conservatively).
pub fn valid_org_login(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A repository name: `[A-Za-z0-9._-]`, 1..=100 bytes, not `.` or `..`
/// (§4.4; U, conservative). A leading dot is allowed: `.github` is a
/// common repository name.
pub fn valid_repo_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The narrowest reading of `private` and `visibility` (§6.2, R1).
/// `private` is required: a row without it decides no audience.
/// - `visibility == "internal"` → `Internal`;
/// - `visibility == "private"`, or `private == true` with anything but
///   `"internal"` → `Private`;
/// - `Public` only when `visibility == "public"` **and** `private == false`;
/// - `visibility` absent: `private == true` → `Private`; `private == false`
///   is refused (an absent field never widens);
/// - any other `visibility` value is refused.
pub fn visibility(private: Option<bool>, vis: Option<&str>) -> Result<Visibility, String> {
    let private = private.ok_or("`private` missing")?;
    match vis {
        Some("internal") => Ok(Visibility::Internal),
        Some("private") => Ok(Visibility::Private),
        Some("public") if private => Ok(Visibility::Private),
        Some("public") => Ok(Visibility::Public),
        Some(other) => Err(format!("unknown visibility {other:?}")),
        None if private => Ok(Visibility::Private),
        None => Err("`visibility` missing on a row with private = false".into()),
    }
}

/// The `rel="next"` target of a `link` header (F6), if any. A header that
/// does not parse, or names `next` twice, is an error: a listing is never
/// cut short because the header was unreadable.
pub fn link_next(header: Option<&str>) -> Result<Option<String>, String> {
    let Some(h) = header else {
        return Ok(None);
    };
    let mut next = None;
    // Entries are `<url>; params`, separated by commas. The URL is
    // delimited by `<` `>` (RFC 8288), so a comma inside a URL (a query
    // such as `affiliation=owner,collaborator`) never splits an entry.
    let mut rest = h.trim();
    while !rest.is_empty() {
        let r = rest.strip_prefix('<').ok_or("link entry without <url>")?;
        let (url, after) = r.split_once('>').ok_or("link entry without >")?;
        let (params, tail) = match after.find('<') {
            Some(i) => {
                let p = after[..i].trim_end();
                let p = p
                    .strip_suffix(',')
                    .ok_or("link entries not separated by ,")?;
                (p, &after[i..])
            }
            None => (after.trim_end().trim_end_matches(','), ""),
        };
        let mut is_next = false;
        for p in params.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = p.split_once('=').ok_or("link parameter without =")?;
            if k.trim().eq_ignore_ascii_case("rel") {
                let v = v.trim().trim_matches('"');
                is_next |= v.split_ascii_whitespace().any(|r| r == "next");
            }
        }
        if is_next {
            if next.is_some() {
                return Err("two rel=\"next\" links".into());
            }
            next = Some(url.to_string());
        }
        rest = tail.trim_start();
    }
    Ok(next)
}

/// Base64url without padding (RFC 7515 §2), for the App JWT.
pub fn b64url(data: &[u8]) -> String {
    crate::hosts::bbdc::wire::base64(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// The permission level an installation holds for `name`, as an order
/// (`none` < `read` < `write` < `admin`); unknown values rank lowest.
pub fn perm_rank(level: Option<&str>) -> u8 {
    match level {
        Some("read") => 1,
        Some("write") => 2,
        Some("admin") => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, headers: &[(&str, &str)]) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: vec![],
        }
    }

    /// §6.2, every disagreement, and R1: an absent `visibility` with
    /// `private: false` is refused, never `Public`.
    #[test]
    fn visibility_table() {
        use Visibility as V;
        let cases: [(Option<bool>, Option<&str>, Option<V>); 12] = [
            (Some(false), Some("public"), Some(V::Public)),
            (Some(true), Some("public"), Some(V::Private)),
            (Some(true), Some("private"), Some(V::Private)),
            (Some(false), Some("private"), Some(V::Private)),
            (Some(true), Some("internal"), Some(V::Internal)),
            (Some(false), Some("internal"), Some(V::Internal)),
            (Some(true), None, Some(V::Private)),
            (Some(false), None, None),
            (None, Some("public"), None),
            (None, None, None),
            (Some(false), Some("Public"), None),
            (Some(true), Some("secret"), None),
        ];
        for (p, v, want) in cases {
            assert_eq!(visibility(p, v).ok(), want, "{p:?} {v:?}");
        }
        // `private: true` never maps to `Public`, whatever `visibility` is.
        for v in [None, Some("public"), Some("private"), Some("internal")] {
            assert_ne!(visibility(Some(true), v).ok(), Some(V::Public), "{v:?}");
        }
    }

    #[test]
    fn names() {
        for ok in ["acme", "a", "my-org-2", &"x".repeat(39)] {
            assert!(valid_org_login(ok), "{ok}");
        }
        for bad in ["", "-acme", "acme-", "a_b", "a.b", "a/b", &"x".repeat(40)] {
            assert!(!valid_org_login(bad), "{bad}");
        }
        for ok in [".github", "app", "my_repo-2.x", "a..b", &"r".repeat(100)] {
            assert!(valid_repo_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a b",
            "a%2Fb",
            "a?b",
            &"r".repeat(101),
        ] {
            assert!(!valid_repo_name(bad), "{bad}");
        }
    }

    /// Each rate-limit marker on a 403, and 429 alone; nothing else.
    #[test]
    fn rate_limit_markers() {
        assert!(rate_limited(&resp(429, &[]), ""));
        assert!(rate_limited(&resp(403, &[("retry-after", "30")]), ""));
        assert!(rate_limited(
            &resp(403, &[("x-ratelimit-remaining", "0")]),
            ""
        ));
        assert!(rate_limited(
            &resp(403, &[]),
            "You have exceeded a secondary rate limit."
        ));
        assert!(rate_limited(
            &resp(403, &[]),
            "API rate limit exceeded for 1.2.3.4"
        ));
        assert!(!rate_limited(
            &resp(403, &[]),
            "Resource not accessible by integration"
        ));
        assert!(!rate_limited(
            &resp(403, &[("x-ratelimit-remaining", "12")]),
            ""
        ));
        // A success or a 404 is never reduced to a rate limit.
        assert!(!rate_limited(
            &resp(200, &[("x-ratelimit-remaining", "0")]),
            ""
        ));
        assert!(!rate_limited(
            &resp(404, &[("retry-after", "1")]),
            "rate limit"
        ));
    }

    #[test]
    fn messages() {
        assert!(api_version_unsupported(
            400,
            "API version 2021-01-01 is not supported."
        ));
        assert!(!api_version_unsupported(400, "Bad request"));
        assert!(!api_version_unsupported(404, "API version"));
        assert!(spammed(422, "This endpoint has been spammed."));
        assert!(!spammed(422, "Validation Failed"));
        assert_eq!(error_text(br#"{"message":"Not\nFound"}"#), "NotFound");
        assert!(error_text(&vec![b'a'; 100_000]).len() <= ERROR_TEXT_CAP);
        assert_eq!(error_text(b"plain"), "");
    }

    #[test]
    fn link_headers() {
        let h = r#"<https://api.github.com/repositories/1300192/issues?page=2>; rel="prev", <https://api.github.com/repositories/1300192/issues?page=4>; rel="next", <https://api.github.com/repositories/1300192/issues?page=515>; rel="last", <https://api.github.com/repositories/1300192/issues?page=1>; rel="first""#;
        assert_eq!(
            link_next(Some(h)).unwrap().as_deref(),
            Some("https://api.github.com/repositories/1300192/issues?page=4")
        );
        assert_eq!(link_next(None).unwrap(), None);
        // A comma inside a URL does not split the entry.
        assert_eq!(
            link_next(Some(
                r#"<https://x.test/user/repos?affiliation=owner,collaborator&page=2>; rel="next", <https://x.test/user/repos?affiliation=owner,collaborator&page=3>; rel="last""#
            ))
            .unwrap()
            .as_deref(),
            Some("https://x.test/user/repos?affiliation=owner,collaborator&page=2")
        );
        assert_eq!(
            link_next(Some(r#"<https://x.test/a?page=1>; rel="prev""#)).unwrap(),
            None
        );
        for bad in [
            "https://x.test/a?page=2; rel=\"next\"",
            "<https://x.test/a?page=2; rel=\"next\"",
            "<https://x.test/a?page=2>; rel",
            r#"<https://x.test/a?page=2>; rel="next", <https://x.test/a?page=3>; rel="next""#,
        ] {
            assert!(link_next(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn base64url_has_no_padding() {
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert_eq!(b64url(b"{\"alg\":\"RS256\"}"), "eyJhbGciOiJSUzI1NiJ9");
        assert_eq!(perm_rank(Some("write")), 2);
        assert_eq!(perm_rank(Some("other")), 0);
    }
}
