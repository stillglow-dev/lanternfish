//! GitLab REST shapes (`docs.gitlab.com/api`, read 2026-12-02), parsed from
//! untrusted bytes (S7). Only the fields the adapter uses are declared;
//! unknown fields are ignored, so `http_url_to_repo`, `ssh_url_to_repo`
//! and the like can never be used by mistake.
//!
//! Account and project facts the permission logic depends on are
//! `Option`s: an absent `state` or `external` must stay distinguishable
//! from `false` (scm-gitlab.md L20), and an absent visibility is "unknown",
//! never "public".

use serde::Deserialize;

pub use crate::hosts::gitea::wire::parse_rfc3339;

/// A project row (`GET /projects`, `GET /projects/:id`).
#[derive(Debug, Clone, Deserialize)]
pub struct WProject {
    pub id: i64,
    #[serde(default)]
    pub path_with_namespace: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub repository_access_level: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    /// Pending deletion (date). The older name `marked_for_deletion_at` is
    /// read as well; either one set means "pending deletion".
    #[serde(default)]
    pub marked_for_deletion_on: Option<serde_json::Value>,
    #[serde(default)]
    pub marked_for_deletion_at: Option<serde_json::Value>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub last_activity_at: Option<String>,
    /// Single-project response only (F4).
    #[serde(default)]
    pub forked_from_project: Option<WId>,
}

impl WProject {
    /// Whether the project is scheduled for deletion. A non-null value of
    /// either field counts, whatever its shape (the reading that serves
    /// less: the adapter drops such projects).
    pub fn pending_deletion(&self) -> bool {
        let set = |v: &Option<serde_json::Value>| v.as_ref().is_some_and(|v| !v.is_null());
        set(&self.marked_for_deletion_on) || set(&self.marked_for_deletion_at)
    }
}

/// Anything with an id (the user listing reads ids only, GL§7.4 step 3).
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct WId {
    pub id: i64,
}

/// A Sudo user-listing row (GL§7.4 step 3): the id, plus the deletion
/// markers, used only to skip a project pending deletion (the inventory
/// never holds one, so skipping it serves nothing the index has). Every
/// other listed attribute is ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct WListed {
    pub id: i64,
    #[serde(default)]
    pub marked_for_deletion_on: Option<serde_json::Value>,
    #[serde(default)]
    pub marked_for_deletion_at: Option<serde_json::Value>,
}

impl WListed {
    /// As [`WProject::pending_deletion`].
    pub fn pending_deletion(&self) -> bool {
        let set = |v: &Option<serde_json::Value>| v.as_ref().is_some_and(|v| !v.is_null());
        set(&self.marked_for_deletion_on) || set(&self.marked_for_deletion_at)
    }
}

/// A `members/all` row.
#[derive(Debug, Clone, Deserialize)]
pub struct WMember {
    pub id: i64,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub access_level: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Not in the documented response (F9); `active` when present.
    #[serde(default)]
    pub membership_state: Option<String>,
    /// Not in the documented response (F9); a custom role when non-null.
    #[serde(default)]
    pub member_role: Option<serde_json::Value>,
}

/// `GET /users/:id` and `GET /user`.
#[derive(Debug, Clone, Deserialize)]
pub struct WUser {
    pub id: i64,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub external: Option<bool>,
    #[serde(default)]
    pub is_admin: Option<bool>,
    #[serde(default)]
    pub is_auditor: Option<bool>,
    #[serde(default)]
    pub locked: Option<bool>,
    #[serde(default)]
    pub bot: Option<bool>,
}

/// `GET /personal_access_tokens/self`.
#[derive(Debug, Clone, Deserialize)]
pub struct WToken {
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub revoked: Option<bool>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub user_id: Option<i64>,
}

/// `GET /version`.
#[derive(Debug, Clone, Deserialize)]
pub struct WVersion {
    pub version: String,
}

/// An open merge request.
#[derive(Debug, Clone, Deserialize)]
pub struct WMergeRequest {
    pub iid: i64,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub source_branch: Option<String>,
    #[serde(default)]
    pub source_project_id: Option<i64>,
    #[serde(default)]
    pub target_project_id: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WCommit {
    pub id: String,
}

/// A branch or a tag (`/repository/branches`, `/repository/tags`).
#[derive(Debug, Clone, Deserialize)]
pub struct WRef {
    pub name: String,
    pub commit: WCommit,
}

/// GitLab's access levels (F8). Anything else grants nothing.
pub const KNOWN_LEVELS: [i64; 9] = [0, 5, 10, 15, 20, 25, 30, 40, 50];

/// A namespace or project path segment (GL§4.2): GitLab's own grammar
/// (`lib/gitlab/path_regex.rb`: `PATH_START_CHAR = [a-zA-Z0-9_.]`, then
/// `[a-zA-Z0-9_.-]`, no `.git`/`.atom` suffix), so `.dotfiles`, `.github`
/// and `a..b` are valid. Only the bare dot segments `.` and `..` are
/// refused on top of it: they would be URL dot segments in the clone URL
/// and are refused by every repo id (`canon::repo_id`).
fn valid_segment(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 255
        && b[0] != b'-'
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        && s != "."
        && s != ".."
        && !s.ends_with(".git")
        && !s.ends_with(".atom")
}

/// A `path_with_namespace`: 2 to 21 valid segments (top group, up to 19
/// subgroups, the project). Anything else never reaches a URL.
pub fn valid_path(p: &str) -> bool {
    let n = p.split('/').count();
    (2..=21).contains(&n) && p.split('/').all(valid_segment)
}

/// A positive id in canonical decimal (no sign, no leading zero).
pub fn parse_id(s: &str) -> Option<i64> {
    if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|n| *n > 0)
}

/// Days since 1970-01-01 of a `YYYY-MM-DD` date (membership `expires_at`).
pub fn parse_date(s: &str) -> Option<i64> {
    if s.len() != 10 {
        return None;
    }
    parse_rfc3339(&format!("{s}T00:00:00Z")).map(|ms| ms.div_euclid(86_400_000))
}

/// A GitLab version `major.minor.patch[-suffix]` (F26: `18.1.1-ee`).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let core = s.trim().split(['-', '+']).next()?;
    let mut it = core.split('.');
    let num = |x: Option<&str>| -> Option<u32> {
        let x = x?;
        (!x.is_empty() && x.len() <= 6 && x.bytes().all(|b| b.is_ascii_digit()))
            .then(|| x.parse().ok())?
    };
    let (a, b, c) = (num(it.next())?, num(it.next())?, num(it.next())?);
    it.next().is_none().then_some((a, b, c))
}

/// Whether a 404 body is Sudo's "User with ID or username … Not Found"
/// [GLX4].
pub fn is_sudo_user_not_found(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct M {
        message: Option<String>,
    }
    serde_json::from_slice::<M>(body)
        .ok()
        .and_then(|m| m.message)
        .is_some_and(|m| m.contains("User with ID or username") && m.ends_with("Not Found"))
}

/// Whether a 403 body is the OAuth-style `insufficient_scope` [GLX4].
pub fn is_insufficient_scope(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct E {
        error: Option<String>,
    }
    serde_json::from_slice::<E>(body)
        .ok()
        .and_then(|e| e.error)
        .is_some_and(|e| e == "insufficient_scope")
}

/// A system hook (`GET /hooks`, `GET /hooks/:id`, `POST`/`PUT` answers;
/// [GLX13], re-read 2026-12-02). The signing token is never returned; its
/// presence is `signing_token_present` (19.0+).
#[derive(Debug, Clone, Deserialize)]
pub struct WHook {
    pub id: i64,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub push_events: Option<bool>,
    #[serde(default)]
    pub tag_push_events: Option<bool>,
    #[serde(default)]
    pub merge_requests_events: Option<bool>,
    #[serde(default)]
    pub repository_update_events: Option<bool>,
    #[serde(default)]
    pub enable_ssl_verification: Option<bool>,
    #[serde(default)]
    pub signing_token_present: Option<bool>,
    /// `executable` when deliveries run; organization hooks can be
    /// auto-disabled (F21).
    #[serde(default)]
    pub alert_status: Option<String>,
    /// RFC 3339 instant until which the host suspends deliveries, or null.
    #[serde(default)]
    pub disabled_until: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_validated() {
        for ok in [
            "acme/core-api",
            "acme/sub.group/x_y",
            "_g/p",
            "alice/.dotfiles",
            "acme/.github",
            "user/.emacs.d",
            "acme/x..y",
            "acme/...x",
            ".g/p",
            &["a"; 21].join("/"),
        ] {
            assert!(valid_path(ok), "{ok}");
        }
        for bad in [
            "",
            "acme",
            "acme/",
            "/acme/x",
            "acme//x",
            "acme/../x",
            "acme/./x",
            "acme/.",
            "acme/..",
            "acme/x.git",
            "acme/x.atom",
            "acme/-x",
            "acme/.git",
            "acme/x y",
            "acme/x%2f",
            "acme/x?y",
            "acme/ü",
            &["a"; 22].join("/"),
            &format!("acme/{}", "a".repeat(256)),
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }

    #[test]
    fn ids_versions_dates() {
        assert_eq!(parse_id("17"), Some(17));
        for bad in ["", "0", "017", "-1", "+1", "1a", "99999999999999999999"] {
            assert_eq!(parse_id(bad), None, "{bad}");
        }
        assert_eq!(parse_version("18.1.1-ee"), Some((18, 1, 1)));
        assert_eq!(parse_version("19.6.2"), Some((19, 6, 2)));
        assert_eq!(parse_version("19.6.2-pre+x"), Some((19, 6, 2)));
        for bad in ["", "19", "19.6", "19.6.x", "v19.6.2", "19.6.2.1", "19..2"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert_eq!(parse_date("1970-01-02"), Some(1));
        assert_eq!(parse_date("2026-12-02"), Some(20_789));
        for bad in [
            "",
            "2026-12-2",
            "2026-13-01",
            "2026-12-02T00:00:00Z",
            "tomorrow",
        ] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn error_bodies() {
        assert!(is_sudo_user_not_found(
            br#"{"message":"404 User with ID or username '123' Not Found"}"#
        ));
        assert!(!is_sudo_user_not_found(
            br#"{"message":"404 Project Not Found"}"#
        ));
        assert!(!is_sudo_user_not_found(b"not json"));
        assert!(is_insufficient_scope(
            br#"{"error":"insufficient_scope","scope":"sudo"}"#
        ));
        assert!(!is_insufficient_scope(
            br#"{"message":"403 Forbidden - Must be admin to use sudo"}"#
        ));
    }

    #[test]
    fn pending_deletion_reads_either_field() {
        let p = |s: &str| serde_json::from_str::<WProject>(s).unwrap();
        assert!(!p(r#"{"id":1}"#).pending_deletion());
        assert!(!p(r#"{"id":1,"marked_for_deletion_on":null}"#).pending_deletion());
        assert!(p(r#"{"id":1,"marked_for_deletion_on":"2026-12-01"}"#).pending_deletion());
        assert!(p(r#"{"id":1,"marked_for_deletion_at":"2026-12-01"}"#).pending_deletion());
    }

    /// Absent account facts stay absent (L20): never read as `false`.
    #[test]
    fn absent_account_facts_stay_absent() {
        let u: WUser = serde_json::from_str(r#"{"id":5,"username":"x"}"#).unwrap();
        assert_eq!((u.state, u.external), (None, None));
    }
}
