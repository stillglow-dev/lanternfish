//! Bitbucket Cloud REST shapes, parsed from untrusted bytes (design §21).
//!
//! Source: the v3 swagger [BC6] (`dac-static.atlassian.com/cloud/bitbucket/
//! swagger.v3.json`, read 2026-12-01) and one live anonymous page of
//! `/2.0/repositories/{workspace}` [BCX1]. Each type says which of the two
//! confirms it; a field neither confirms is marked **inferred**. Only fields
//! the adapter uses are declared; unknown fields are ignored. Every value
//! that later reaches a URL path, a query or a grant goes through a
//! validator here.

use serde::Deserialize;

/// Hard cap on documented page sizes: `pagelen=500` answers
/// `400 Invalid pagelen` [BCX1].
pub const MAX_PAGELEN: u32 = 100;

/// A paged response (`paginated_*` in the swagger: `size`, `page`,
/// `pagelen`, `next`, `previous`, `values`; the live page carries the same
/// keys). `size` is optional in the swagger and may be absent.
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct Paged<T> {
    #[serde(default)]
    pub values: Option<Vec<T>>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub page: Option<u64>,
    #[serde(default)]
    pub pagelen: Option<u64>,
    #[serde(default)]
    pub size: Option<u64>,
}

/// A workspace reference (`workspace_base`: `uuid`, `slug`; swagger).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WWorkspaceRef {
    pub uuid: String,
    #[serde(default)]
    pub slug: Option<String>,
}

/// `workspace` (swagger: `uuid`, `slug`), from `/2.0/workspaces/{w}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WWorkspace {
    pub uuid: String,
    pub slug: String,
}

/// `workspace_access` (swagger: `administrator`, `workspace`), from
/// `/2.0/user/workspaces`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WWorkspaceAccess {
    #[serde(default)]
    pub administrator: Option<bool>,
    pub workspace: WWorkspaceRef,
}

/// A `project` reference inside a repository (swagger and live: `uuid`,
/// `key`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WProjectRef {
    pub uuid: String,
    #[serde(default)]
    pub key: Option<String>,
}

/// An object referenced only by its uuid (fork `parent`, PR endpoints).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WUuidRef {
    pub uuid: String,
}

/// A branch (`branch` → `ref`: `name`; swagger and live `mainbranch`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WBranch {
    pub name: String,
}

/// `repository`. Swagger-confirmed: `uuid`, `full_name`, `is_private`,
/// `parent`, `scm`, `project`, `mainbranch`, `updated_on`. `slug` and
/// `workspace` are absent from the swagger schema but present on every live
/// row [BCX1]; `workspace` is optional here and `full_name` is the fallback
/// for the workspace check.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepo {
    pub uuid: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    /// Required in practice: a row without it fails the listing (it decides
    /// the `Anonymous` grant).
    #[serde(default)]
    pub is_private: Option<bool>,
    #[serde(default)]
    pub workspace: Option<WWorkspaceRef>,
    #[serde(default)]
    pub project: Option<WProjectRef>,
    #[serde(default)]
    pub mainbranch: Option<WBranch>,
    #[serde(default)]
    pub parent: Option<WUuidRef>,
    #[serde(default)]
    pub scm: Option<String>,
    #[serde(default)]
    pub updated_on: Option<String>,
}

/// `account` / `user` (swagger: `uuid`, `account_id`), from `/2.0/user`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WUser {
    pub uuid: String,
    #[serde(default)]
    pub account_id: Option<String>,
}

/// `pullrequest_endpoint` (swagger: `repository`, `branch`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WEndpoint {
    #[serde(default)]
    pub repository: Option<WUuidRef>,
    #[serde(default)]
    pub branch: Option<WBranch>,
}

/// `pullrequest` (swagger: `id`, `state`, `source`, `destination`,
/// `updated_on`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPull {
    pub id: i64,
    #[serde(default)]
    pub state: Option<String>,
    pub source: WEndpoint,
    pub destination: WEndpoint,
    #[serde(default)]
    pub updated_on: Option<String>,
}

/// The repository named by a permission row (swagger
/// `repository_permission.repository`: a minimal repository object).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPermRepo {
    pub uuid: String,
    #[serde(default)]
    pub full_name: Option<String>,
}

/// `repository_permission` (swagger: `permission`, `user`, `repository`).
/// Effective permission, group access included [BC6]. `user` is optional
/// on the wire so a row without one is refused by the adapter (Protocol),
/// not by the JSON parser with a less useful message.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPermRow {
    pub permission: String,
    #[serde(default)]
    pub user: Option<WUuidRef>,
    pub repository: WPermRepo,
}

/// `webhook_subscription` (swagger: `uuid`, `url`, `active`, `events`,
/// `secret_set`, `subject_type`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WHook {
    pub uuid: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret_set: Option<bool>,
}

/// The only fields of a delivery `parse_hint` reads (§21.6): every other
/// field (commits, `changes[]`, `truncated` flags, actors) is ignored, S2.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WDelivery {
    #[serde(default)]
    pub repository: Option<WUuidRef>,
    #[serde(default)]
    pub project: Option<WUuidRef>,
}

/// The `error` envelope (swagger: `type`, `error.message`, `error.detail`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WError {
    #[serde(default)]
    pub error: Option<WErrorBody>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WErrorBody {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// How much of an error body is ever scanned for vendor codes.
pub const ERROR_SCAN_CAP: usize = 4096;

/// The text of an error answer worth scanning (message and detail of the
/// envelope, else the raw body), capped at [`ERROR_SCAN_CAP`] bytes.
pub fn error_text(body: &[u8]) -> String {
    let head = &body[..body.len().min(64 * 1024)];
    let text = match serde_json::from_slice::<WError>(head) {
        Ok(WError { error: Some(e) }) => {
            format!(
                "{} {}",
                e.message.unwrap_or_default(),
                e.detail.unwrap_or_default()
            )
        }
        _ => String::from_utf8_lossy(&body[..body.len().min(ERROR_SCAN_CAP)]).into_owned(),
    };
    let mut end = text.len().min(ERROR_SCAN_CAP);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// A vendor retirement code (`CHANGE-` plus 3 to 6 digits) in `text`,
/// normalized; `None` otherwise. Used on REST error bodies and on bounded
/// git stderr (`remote: CHANGE-####`, design §21.8).
pub fn retirement_code(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0;
    while let Some(off) = text[i..].find("CHANGE-") {
        let start = i + off + "CHANGE-".len();
        let digits = b[start..].iter().take_while(|c| c.is_ascii_digit()).count();
        if (3..=6).contains(&digits) {
            return Some(format!("CHANGE-{}", &text[start..start + digits]));
        }
        i = start;
    }
    None
}

/// Whether `text` talks about app passwords (any spelling).
pub fn mentions_app_password(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "app password",
        "app_password",
        "app-password",
        "apppassword",
    ]
    .iter()
    .any(|n| t.contains(n))
}

/// A Bitbucket uuid normalized to lowercase with braces
/// (`{8-4-4-4-12 hex}`); braces are optional on input. `None` otherwise.
pub fn norm_uuid(s: &str) -> Option<String> {
    let inner = match (s.strip_prefix('{'), s.strip_suffix('}')) {
        (Some(_), Some(_)) if s.len() >= 2 => &s[1..s.len() - 1],
        (None, None) => s,
        _ => return None,
    };
    let groups: Vec<&str> = inner.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    if groups.len() != 5
        || groups
            .iter()
            .zip(lens)
            .any(|(g, n)| g.len() != n || !g.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(format!("{{{}}}", inner.to_ascii_lowercase()))
}

/// A workspace or repo slug: `[A-Za-z0-9._-]`, 1..=128 bytes, not starting
/// with `.`, no `..` (design §21.1).
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Percent-encode one path segment or query value (RFC 3986 unreserved
/// bytes pass), so `{uuid}` becomes `%7Buuid%7D`.
pub fn encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 6);
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decode; `None` on a malformed escape or non-UTF-8 result. `+`
/// is kept literally (Bitbucket links encode spaces as `%20`).
pub fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Decoded `(key, value)` query pairs, sorted.
pub type QueryPairs = Vec<(String, String)>;

/// An absolute URL split into origin, decoded path and decoded query pairs
/// (sorted). `None` when it is not a plain http(s) URL or does not decode.
pub fn split_url(url: &str) -> Option<(String, String, QueryPairs)> {
    let origin = crate::http::origin_of(url)?;
    let rest = &url[url.find("://")? + 3..];
    let rest = rest.find('/').map_or("", |i| &rest[i..]);
    if rest.contains('#') {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = decode(path)?;
    let path = if path.is_empty() { "/".into() } else { path };
    Some((origin, path, split_query(query)?))
}

/// Decoded, sorted `k=v` pairs of a query string.
pub fn split_query(q: &str) -> Option<QueryPairs> {
    let mut out = Vec::new();
    for part in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        out.push((decode(k)?, decode(v)?));
    }
    out.sort();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_normalize_and_reject_garbage() {
        let u = "{D0000000-0000-4000-8000-0000000000AA}";
        assert_eq!(
            norm_uuid(u).as_deref(),
            Some("{d0000000-0000-4000-8000-0000000000aa}")
        );
        assert_eq!(
            norm_uuid("d0000000-0000-4000-8000-0000000000aa").as_deref(),
            Some("{d0000000-0000-4000-8000-0000000000aa}")
        );
        for bad in [
            "",
            "{}",
            "{d0000000-0000-4000-8000-0000000000aa",
            "d0000000-0000-4000-8000-0000000000aa}",
            "{d0000000-0000-4000-8000-0000000000az}",
            "{d00000000000-4000-8000-0000000000aa}",
            "{../../etc}",
        ] {
            assert!(norm_uuid(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn slugs() {
        assert!(valid_slug("acme"));
        assert!(valid_slug("my_repo-2.x"));
        for bad in [
            "",
            ".hidden",
            "a..b",
            "a/b",
            "a b",
            "a%2Fb",
            &"x".repeat(129),
        ] {
            assert!(!valid_slug(bad), "{bad:?}");
        }
    }

    #[test]
    fn retirement_codes_and_app_passwords() {
        assert_eq!(
            retirement_code("CHANGE-2770: endpoint removed").as_deref(),
            Some("CHANGE-2770")
        );
        assert_eq!(
            retirement_code("remote: see CHANGE-x and CHANGE-3222").as_deref(),
            Some("CHANGE-3222")
        );
        assert_eq!(retirement_code("CHANGE-12"), None);
        assert_eq!(retirement_code("no code"), None);
        assert!(mentions_app_password(
            "App passwords are no longer supported"
        ));
        assert!(!mentions_app_password("Invalid credentials"));
        let body = br#"{"type":"error","error":{"message":"Unauthorized","detail":"CHANGE-2770"}}"#;
        assert_eq!(
            retirement_code(&error_text(body)).as_deref(),
            Some("CHANGE-2770")
        );
        let long = vec![b'a'; 100_000];
        assert!(error_text(&long).len() <= ERROR_SCAN_CAP);
    }

    #[test]
    fn urls_split_and_decode() {
        let (o, p, q) = split_url(
            "https://api.bitbucket.org/2.0/repositories/%7Babc%7D?pagelen=2&sort=created_on&page=2",
        )
        .unwrap();
        assert_eq!(o, "https://api.bitbucket.org");
        assert_eq!(p, "/2.0/repositories/{abc}");
        assert_eq!(
            q,
            vec![
                ("page".into(), "2".into()),
                ("pagelen".into(), "2".into()),
                ("sort".into(), "created_on".into())
            ]
        );
        assert!(split_url("https://u@api.bitbucket.org/x").is_none());
        assert!(split_url("https://api.bitbucket.org/x%zz").is_none());
        assert!(split_url("ftp://api.bitbucket.org/x").is_none());
        assert_eq!(encode("{a b}"), "%7Ba%20b%7D");
        assert_eq!(decode(&encode("{a/b?}")).as_deref(), Some("{a/b?}"));
    }
}
