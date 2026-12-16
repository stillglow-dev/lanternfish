//! Gerrit REST wire types (design §19; Gerrit REST API documentation).
//!
//! Every body is untrusted. It is size-capped by the transport, must carry
//! the `)]}'` XSSI prefix [GR28], and parses through serde with its default
//! recursion limit. Field names follow the documented JSON entities:
//! `ProjectInfo`, `ProjectAccessInfo`, `AccessSectionInfo`,
//! `PermissionInfo`, `PermissionRuleInfo`, `AccessCheckInfo`,
//! `AccountInfo`, `AuthTokenInfo`.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The anti-XSSI prefix Gerrit puts before every JSON body.
pub const XSSI: &[u8] = b")]}'";

/// The body with the XSSI prefix (and the newline after it) removed.
/// A missing prefix is a protocol error: the response did not come from
/// Gerrit's REST layer, or a proxy rewrote it.
pub fn strip_xssi(body: &[u8]) -> Result<&[u8], String> {
    let rest = body
        .strip_prefix(XSSI)
        .ok_or_else(|| "missing )]}' prefix".to_string())?;
    Ok(rest
        .strip_prefix(b"\r\n")
        .or_else(|| rest.strip_prefix(b"\n"))
        .unwrap_or(rest))
}

/// `ProjectInfo` as `GET /projects/` returns it (the map key is the name).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WProject {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, rename = "_more_projects")]
    pub more: Option<bool>,
}

/// `ProjectAccessInfo` (`GET /projects/{name}/access`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WAccess {
    /// The `refs/meta/config` revision the rights were loaded from.
    #[serde(default)]
    pub revision: Option<String>,
    /// Not set for All-Projects.
    #[serde(default)]
    pub inherits_from: Option<WProjectRef>,
    #[serde(default)]
    pub local: BTreeMap<String, WSection>,
}

impl WAccess {
    pub(super) fn parent(&self) -> Option<&str> {
        self.inherits_from
            .as_ref()
            .and_then(|p| p.name.as_deref().or(p.id.as_deref()))
    }
}

/// The parent as a `ProjectInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WProjectRef {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// `AccessSectionInfo`: permissions for one ref pattern.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WSection {
    #[serde(default)]
    pub permissions: BTreeMap<String, WPermission>,
}

/// `PermissionInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPermission {
    #[serde(default)]
    pub exclusive: Option<bool>,
    #[serde(default)]
    pub rules: BTreeMap<String, WRule>,
}

/// `PermissionRuleInfo`. `action` is `ALLOW`, `DENY` or `BLOCK` for
/// normal permissions.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRule {
    pub action: String,
    #[serde(default)]
    pub force: Option<bool>,
}

/// `AccessCheckInfo` (`GET /projects/{name}/check.access`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WAccessCheck {
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub message: Option<String>,
}

/// `AccountInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WAccount {
    #[serde(rename = "_account_id")]
    pub account_id: i64,
    #[serde(default)]
    pub username: Option<String>,
}

/// `AuthTokenInfo` (3.13+).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WToken {
    pub id: String,
    #[serde(default)]
    pub expiration: Option<String>,
}

/// Whether a project name is safe to key on and to put in a URL path
/// (design §19.3): no `..` segment, no control bytes, no leading or
/// trailing `/`, no empty segment, no backslash.
pub fn valid_project(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && name
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
}

/// Percent-encode a value for a path segment or a query (everything but
/// RFC 3986 unreserved bytes, so `/` becomes `%2F`).
pub fn enc(v: &str) -> String {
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

/// Percent-encode a project name for a git URL path: segments are encoded,
/// `/` between them is kept.
pub fn enc_git_path(name: &str) -> String {
    name.split('/').map(enc).collect::<Vec<_>>().join("/")
}

/// Standard base64 (RFC 4648) for basic-auth headers.
pub fn base64(data: &[u8]) -> String {
    crate::hosts::bbdc::wire::base64(data)
}

/// `major.minor` of a version string like `3.15.0-2-g1234`.
pub fn major_minor(v: &str) -> Option<(u32, u32)> {
    let mut it = v.trim().split(['.', '-']);
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some((major, minor))
}

/// A Gerrit timestamp (`YYYY-MM-DD HH:MM:SS[.fffffffff]`, UTC) as unix
/// milliseconds.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let (date, time) = s.trim().split_once(' ')?;
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    if d.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.split(':');
    let (h, mi, se): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );
    if t.next().is_some() || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let ms: i64 = if frac.is_empty() {
        0
    } else {
        if !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        format!("{:0<3}", &frac[..frac.len().min(3)]).parse().ok()?
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) * 1000) + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xssi_is_required_and_stripped() {
        assert_eq!(strip_xssi(b")]}'\n{}").unwrap(), b"{}");
        assert_eq!(strip_xssi(b")]}'\r\n[]").unwrap(), b"[]");
        assert_eq!(strip_xssi(b")]}'{}").unwrap(), b"{}");
        assert!(strip_xssi(b"{}").is_err());
        assert!(strip_xssi(b"").is_err());
        assert!(strip_xssi(b" )]}'\n{}").is_err());
    }

    #[test]
    fn project_names() {
        for ok in ["monorepo", "plugins/replication", "a.b-c_d", "x/y/z"] {
            assert!(valid_project(ok), "{ok}");
        }
        for bad in [
            "", "/a", "a/", "a//b", "a/../b", "..", ".", "a\\b", "a\nb", "a\u{7f}",
        ] {
            assert!(!valid_project(bad), "{bad:?}");
        }
        assert_eq!(enc("plugins/replication"), "plugins%2Freplication");
        assert_eq!(enc("refs/heads/a b"), "refs%2Fheads%2Fa%20b");
        assert_eq!(enc_git_path("a b/c"), "a%20b/c");
    }

    #[test]
    fn versions_and_timestamps() {
        assert_eq!(major_minor("3.15.0-2-ubuntu26"), Some((3, 15)));
        assert_eq!(major_minor("3.13.1"), Some((3, 13)));
        assert_eq!(major_minor("x"), None);
        assert_eq!(parse_timestamp("1970-01-01 00:00:00.000000000"), Some(0));
        assert_eq!(
            parse_timestamp("2025-05-02 08:54:35.198000000"),
            Some(1_746_176_075_198)
        );
        assert_eq!(
            parse_timestamp("2025-05-02 08:54:35"),
            Some(1_746_176_075_000)
        );
        for bad in [
            "",
            "2025-13-01 00:00:00",
            "2025-05-02T08:54:35",
            "2025-05-02 25:00:00",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn access_info_parses_documented_shape() {
        let body = br#")]}'
{"revision":"61157ed63e14d261b6dca40650472a9b0bd88474",
 "inherits_from":{"id":"All-Projects","name":"All-Projects"},
 "local":{"refs/*":{"permissions":{"read":{"exclusive":true,
   "rules":{"global:Registered-Users":{"action":"DENY"},"abc":{"action":"ALLOW","force":true}}}}}},
 "is_owner":true,"groups":{}}"#;
        let a: WAccess = serde_json::from_slice(strip_xssi(body).unwrap()).unwrap();
        assert_eq!(
            a.inherits_from.unwrap().name.as_deref(),
            Some("All-Projects")
        );
        let read = &a.local["refs/*"].permissions["read"];
        assert_eq!(read.exclusive, Some(true));
        assert_eq!(read.rules["global:Registered-Users"].action, "DENY");
    }
}
