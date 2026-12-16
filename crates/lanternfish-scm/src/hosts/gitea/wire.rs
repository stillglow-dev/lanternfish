//! Gitea REST shapes (documented API, `docs.gitea.com/api`), parsed from
//! untrusted bytes. Only the fields the adapter uses are declared; unknown
//! fields are ignored. Every name that later reaches a URL path or a grant
//! goes through a validator here.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct SearchResp {
    #[serde(default = "yes")]
    pub ok: bool,
    #[serde(default)]
    pub data: Vec<WRepo>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct WUser {
    pub id: i64,
    pub login: String,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub restricted: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WOrg {
    pub id: i64,
    /// Gitea 28 sends both `name` and `username` (older releases one of
    /// them); [`WOrg::login`] requires them to agree.
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
}

impl WOrg {
    /// The org's login: `username`, else `name`; `None` when both are
    /// present and differ, or neither is.
    pub fn login(&self) -> Option<&str> {
        match (&self.username, &self.name) {
            (Some(u), Some(n)) if u != n => None,
            (Some(u), _) => Some(u),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct WPerms {
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub pull: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WRepoRef {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WRepo {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub owner: WUser,
    pub private: bool,
    #[serde(default)]
    pub internal: Option<bool>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub parent: Option<WRepoRef>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub permissions: Option<WPerms>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WTeam {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub units: Option<Vec<String>>,
    #[serde(default)]
    pub units_map: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub includes_all_repositories: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WBranchRef {
    #[serde(rename = "ref")]
    pub r#ref: String,
    #[serde(default)]
    pub repo: Option<WRepoRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WPull {
    pub number: i64,
    pub head: WBranchRef,
    pub base: WBranchRef,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WHook {
    pub id: i64,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    #[serde(default)]
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WCommitId {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WBranch {
    pub name: String,
    pub commit: WCommitId,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WTagCommit {
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WTag {
    pub name: String,
    pub id: String,
    pub commit: WTagCommit,
}

/// The only part of a webhook payload the adapter reads.
#[derive(Debug, Deserialize)]
pub struct HookPayload {
    pub repository: WRepoRef,
}

/// A user, org or repo name: Gitea's documented alphabet (alphanumerics,
/// `-`, `_`, `.`), 1..=255 bytes, not `.` or `..`. Anything else is
/// refused before it can reach a URL path or a grant.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Parse RFC 3339 (`2026-11-29T15:29:11Z`, optional fraction, `Z` or
/// `±hh:mm`) to Unix milliseconds. `None` on anything else.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    let mut ms = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let frac = &s[start..i.min(start + 3)];
        ms = frac.parse::<i64>().ok()? * 10i64.pow(3 - frac.len() as u32);
    }
    let off = match s.get(i..)? {
        "Z" | "z" => 0,
        tz if tz.len() == 6
            && matches!(tz.as_bytes()[0], b'+' | b'-')
            && tz.as_bytes()[3] == b':' =>
        {
            let oh: i64 = tz.get(1..3)?.parse().ok()?;
            let om: i64 = tz.get(4..6)?.parse().ok()?;
            let o = oh * 3600 + om * 60;
            if tz.starts_with('-') { -o } else { o }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's public-domain algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) - off) * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated() {
        for ok in ["acme", "core-api", "a.b_c", "X1"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a b",
            "a%2f",
            "a?x",
            "ü",
            &"a".repeat(256),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    /// Gitea 28.4 (the e2e stand) sends both `name` and `username` for an
    /// org; older releases send one of them.
    #[test]
    fn org_login_from_name_or_username() {
        let p = |s: &str| serde_json::from_str::<WOrg>(s).unwrap();
        let both = p(r#"{"id":8,"name":"acme","username":"acme","visibility":"limited"}"#);
        assert_eq!(both.login(), Some("acme"));
        assert_eq!(p(r#"{"id":8,"name":"acme"}"#).login(), Some("acme"));
        assert_eq!(p(r#"{"id":8,"username":"acme"}"#).login(), Some("acme"));
        assert_eq!(p(r#"{"id":8,"name":"a","username":"b"}"#).login(), None);
        assert_eq!(p(r#"{"id":8}"#).login(), None);
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(parse_rfc3339("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(
            parse_rfc3339("2026-11-29T15:29:11-06:00"),
            Some(1_795_987_751_000)
        );
        for bad in [
            "",
            "2026-13-01T00:00:00Z",
            "2026-11-29",
            "2026-11-29T15:29:11",
            "2026-11-29T15:29:11.Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }
}
