//! Azure DevOps REST shapes, parsed from untrusted bytes (design §20).
//!
//! Sources: the REST reference pages for `azure-devops-rest-7.1` and
//! `azure-devops-server-rest-7.0`/`-7.1` (Projects - List, Repositories -
//! List / Get, Refs - List, Pull Requests - Get Pull Requests, Recycle Bin)
//! and the Entra token pages [AD18], [AD40]. Only fields the adapter uses
//! are declared; unknown fields are ignored. In particular `url`,
//! `remoteUrl`, `sshUrl`, `webUrl` and `_links` are **never declared**, so
//! nothing can be learned from them (design §20.1: origins are configured,
//! never learned). Every id or name that later reaches a URL path, a query
//! or a grant goes through a validator here.
//!
//! Shapes marked **inferred** are not shown on a reference page; the opt-in
//! live test (design §20.12, slice A8) is what confirms them.

use serde::Deserialize;

/// `{count, value}`: the envelope every list endpoint uses.
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct List<T> {
    #[serde(default)]
    pub count: Option<u64>,
    #[serde(default)]
    pub value: Option<Vec<T>>,
}

impl<T> List<T> {
    /// The items, after checking `count` against them. A missing `value`
    /// or a `count` that disagrees is a malformed answer, never an empty or
    /// shorter list.
    pub fn items(self) -> Result<Vec<T>, String> {
        let v = self.value.ok_or("value missing")?;
        match self.count {
            Some(c) if c != v.len() as u64 => Err(format!("count {c} but {} items", v.len())),
            _ => Ok(v),
        }
    }
}

/// `TeamProjectReference`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WProject {
    pub id: String,
    pub name: String,
    /// `wellFormed`, `new`, `deleting`, ... (a string on list endpoints;
    /// the Get Repository sample shows a number, so it is kept loose).
    #[serde(default)]
    pub state: Option<serde_json::Value>,
    /// `private` or `public`. Absent or unknown reads as private.
    #[serde(default)]
    pub visibility: Option<String>,
}

impl WProject {
    pub fn well_formed(&self) -> bool {
        match &self.state {
            None => true,
            Some(serde_json::Value::String(s)) => s == "wellFormed",
            // Numeric enum (seen in a doc sample): 1 = wellFormed [inferred].
            Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1),
            Some(_) => false,
        }
    }
    /// Only an explicit `public` is public (fail closed).
    pub fn public(&self) -> bool {
        self.visibility.as_deref() == Some("public")
    }
}

/// `GitRepositoryRef` (the fork parent).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepoRef {
    pub id: String,
    #[serde(default)]
    pub project: Option<WProject>,
}

/// `GitRepository`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRepo {
    pub id: String,
    pub name: String,
    pub project: WProject,
    #[serde(rename = "defaultBranch", default)]
    pub default_branch: Option<String>,
    #[serde(rename = "isDisabled", default)]
    pub is_disabled: bool,
    #[serde(rename = "isInMaintenance", default)]
    pub is_in_maintenance: bool,
    #[serde(rename = "isFork", default)]
    pub is_fork: bool,
    #[serde(rename = "parentRepository", default)]
    pub parent: Option<WRepoRef>,
}

/// A recycle-bin entry (`GitDeletedRepository`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WDeletedRepo {
    pub id: String,
    #[serde(default)]
    pub project: Option<WProject>,
}

/// `GitRef` (diagnostics only, never a tip source).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WRef {
    pub name: String,
    #[serde(rename = "objectId")]
    pub object_id: String,
}

/// The fork-source ref of a PR (`GitForkRef`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WForkSource {
    #[serde(default)]
    pub repository: Option<WRepoRef>,
}

/// `GitPullRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WPull {
    #[serde(rename = "pullRequestId")]
    pub id: i64,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(rename = "sourceRefName")]
    pub source_ref: String,
    #[serde(default)]
    pub repository: Option<WRepoRef>,
    #[serde(rename = "forkSource", default)]
    pub fork_source: Option<WForkSource>,
}

/// The error envelope (`WrappedException`; shape **inferred** from
/// observed answers: `message`, `typeKey`, `errorCode`).
#[derive(Debug, Default, Deserialize)]
pub struct WError {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(rename = "typeKey", default)]
    pub type_key: Option<String>,
}

/// An OAuth 2.0 token answer (Entra v2 endpoint and IMDS). IMDS sends
/// `expires_in` as a string, Entra as a number.
#[derive(Debug, Deserialize)]
pub struct WToken {
    pub access_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    pub expires_in: serde_json::Value,
}

impl WToken {
    pub fn expires_in_secs(&self) -> Option<u64> {
        match &self.expires_in {
            serde_json::Value::Number(n) => n.as_u64(),
            serde_json::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

/// An OAuth error answer (`error`, e.g. `invalid_client`).
#[derive(Debug, Default, Deserialize)]
pub struct WTokenError {
    #[serde(default)]
    pub error: Option<String>,
}

/// `AccessControlEntry` (ACL Query [AD19]).
#[derive(Debug, Clone, Deserialize)]
pub struct WAce {
    #[serde(default)]
    pub allow: i64,
    #[serde(default)]
    pub deny: i64,
    #[serde(rename = "extendedInfo", default)]
    pub extended: Option<WAceExt>,
}

/// `AceExtendedInformation` [AD19].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WAceExt {
    #[serde(rename = "effectiveAllow", default)]
    pub effective_allow: i64,
    #[serde(rename = "effectiveDeny", default)]
    pub effective_deny: i64,
}

/// `AccessControlList` [AD19]. `inheritPermissions` is required: neither
/// default is safe (`false` drops every Deny inherited from ancestors, an
/// over-grant under deny-wins; `true` can reach an Allow the host cut
/// off), so an ACL without it is a protocol error.
#[derive(Debug, Clone, Deserialize)]
pub struct WAcl {
    pub token: String,
    #[serde(rename = "inheritPermissions")]
    pub inherit: bool,
    #[serde(rename = "acesDictionary", default)]
    pub aces: std::collections::BTreeMap<String, WAce>,
}

/// One action of a security namespace [AD13].
#[derive(Debug, Clone, Deserialize)]
pub struct WAction {
    pub bit: i64,
    pub name: String,
}

/// `SecurityNamespaceDescription` [AD13].
#[derive(Debug, Clone, Deserialize)]
pub struct WNamespace {
    #[serde(rename = "namespaceId")]
    pub namespace_id: String,
    #[serde(default)]
    pub actions: Vec<WAction>,
}

/// An `IdentityDescriptor`: a `type;identifier` string, or the object
/// form `{identityType, identifier}` (both are seen; the reference shows
/// the object, the samples the string).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum WDescriptor {
    Text(String),
    Obj {
        #[serde(rename = "identityType")]
        identity_type: String,
        identifier: String,
    },
}

impl WDescriptor {
    pub fn text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Obj {
                identity_type,
                identifier,
            } => format!("{identity_type};{identifier}"),
        }
    }
}

/// `Identity` (Identities - Read Identities [AD22]).
#[derive(Debug, Clone, Deserialize)]
pub struct WIdentity {
    pub id: String,
    pub descriptor: WDescriptor,
    #[serde(rename = "subjectDescriptor", default)]
    pub subject_descriptor: Option<String>,
    #[serde(rename = "isActive", default)]
    pub is_active: bool,
    #[serde(rename = "isContainer", default)]
    pub is_container: bool,
    #[serde(default)]
    pub members: Vec<WDescriptor>,
}

/// `AccessLevel` of a user entitlement [AD39].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WAccessLevel {
    #[serde(rename = "accountLicenseType", default)]
    pub account_license_type: Option<String>,
    #[serde(rename = "licensingSource", default)]
    pub licensing_source: Option<String>,
    #[serde(rename = "msdnLicenseType", default)]
    pub msdn_license_type: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

impl WAccessLevel {
    /// At least Basic and active (design §20.5); every doubt fails.
    pub fn basic_or_higher(&self) -> bool {
        if self.status.as_deref() != Some("active") {
            return false;
        }
        match self.licensing_source.as_deref() {
            Some("account") => matches!(
                self.account_license_type.as_deref(),
                Some("express" | "advanced" | "professional")
            ),
            Some("msdn") => matches!(
                self.msdn_license_type.as_deref(),
                Some(
                    "professional"
                        | "platforms"
                        | "testProfessional"
                        | "premium"
                        | "ultimate"
                        | "enterprise"
                )
            ),
            _ => false,
        }
    }
}

/// `UserEntitlement` [AD39].
#[derive(Debug, Clone, Deserialize)]
pub struct WEntitlement {
    pub id: String,
    #[serde(rename = "accessLevel", default)]
    pub access_level: Option<WAccessLevel>,
}

/// `PagedUserEntitlementsList` [AD39]: the items are under `items`.
#[derive(Debug, Clone, Deserialize)]
pub struct WEntitlementPage {
    pub items: Vec<WEntitlement>,
    #[serde(rename = "continuationToken", default)]
    pub continuation: Option<String>,
}

/// A service-hooks `Subscription` [AD37] (fields the adapter reads).
#[derive(Debug, Clone, Deserialize)]
pub struct WSubscription {
    pub id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(rename = "eventType", default)]
    pub event_type: Option<String>,
}

/// The summary-only response from Service Hooks Notifications - Query.
#[derive(Debug, Deserialize)]
pub struct WNotificationsQuery {
    pub summary: Vec<WNotificationSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WNotificationSummary {
    pub subscription_id: String,
    pub results: Vec<WNotificationCount>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WNotificationCount {
    pub result: String,
    pub notification_count: u32,
}

/// A GUID in its canonical 8-4-4-4-12 hex form; returned lower-cased.
pub fn guid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() != 36 {
        return None;
    }
    for (i, c) in b.iter().enumerate() {
        let dash = matches!(i, 8 | 13 | 18 | 23);
        if dash != (*c == b'-') || (!dash && !c.is_ascii_hexdigit()) {
            return None;
        }
    }
    Some(s.to_ascii_lowercase())
}

/// An Azure DevOps Services organization name: letters, digits and
/// hyphens, not starting or ending with a hyphen, at most 50 bytes.
pub fn valid_org(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 50
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// An Entra tenant: a GUID or a DNS name (`contoso.example.test`).
pub fn valid_tenant(s: &str) -> bool {
    guid(s).is_some()
        || (!s.is_empty()
            && s.len() <= 253
            && s.contains('.')
            && s.split('.').all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !l.starts_with('-')
                    && !l.ends_with('-')
            }))
}

/// A Server collection path (`/tfs/DefaultCollection`): absolute, plain
/// segments, no `..`, `%`, query, fragment or empty segment.
pub fn valid_collection_path(p: &str) -> bool {
    p.starts_with('/')
        && p.len() > 1
        && p.len() <= 256
        && !p.ends_with('/')
        && p[1..].split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

/// A project or repo name that may reach a git URL (design §20.3): no
/// control bytes, no `/`, `\`, `%`, no `..`, not starting with `.`, at most
/// 256 bytes. Spaces and other characters are allowed and percent-encoded
/// once by [`encode_segment`].
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('.')
        && !s.contains("..")
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '%'))
}

/// Percent-encode one path segment: RFC 3986 unreserved bytes pass, every
/// other byte (UTF-8) is `%XX`.
pub fn encode_segment(v: &str) -> String {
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

/// A continuation token that may be echoed into a query: printable ASCII,
/// at most 2048 bytes. It is percent-encoded when sent.
pub fn valid_continuation(s: &str) -> bool {
    !s.is_empty() && s.len() <= 2048 && s.bytes().all(|b| (0x21..0x7f).contains(&b))
}

/// An access token that may go into an `Authorization` header: the
/// RFC 6750 `b64token` charset, bounded.
pub fn valid_bearer(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 16 * 1024
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
        })
}

/// A `TFnnnnnn` code at the start of an error message (`TF400813: ...`).
pub fn tf_code(message: &str) -> Option<String> {
    let rest = message.trim_start().strip_prefix("TF")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty() && digits.len() <= 8).then(|| format!("TF{digits}"))
}

/// A lowercase hex object id (SHA-1 or SHA-256).
pub fn valid_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_shape() {
        assert_eq!(
            guid("00000000-0000-0000-0000-00000000000A").as_deref(),
            Some("00000000-0000-0000-0000-00000000000a")
        );
        assert!(guid("00000000-0000-0000-0000-0000000000").is_none());
        assert!(guid("00000000x0000-0000-0000-000000000000").is_none());
        assert!(guid("0000000g-0000-0000-0000-000000000000").is_none());
        assert!(guid("../../00-0000-0000-0000-000000000000").is_none());
    }

    #[test]
    fn names_and_paths() {
        assert!(valid_org("contoso-eng"));
        assert!(!valid_org("-x") && !valid_org("a/b") && !valid_org(""));
        assert!(valid_tenant("00000000-0000-0000-0000-000000000001"));
        assert!(valid_tenant("contoso.example.test"));
        assert!(!valid_tenant("contoso") && !valid_tenant("a..b") && !valid_tenant("x/y.z"));
        assert!(valid_collection_path("/tfs/DefaultCollection"));
        for bad in [
            "",
            "/",
            "tfs",
            "/tfs/",
            "/tfs/../x",
            "/a//b",
            "/a?b",
            "/a%2e",
            "/a b",
        ] {
            assert!(!valid_collection_path(bad), "{bad:?}");
        }
        assert!(valid_name("Fabrikam Fiber"));
        assert!(valid_name("Ünïcode-repo"));
        for bad in [
            "", ".hidden", "a/b", "a\\b", "a%20", "a..b", "a\nb", "a\u{7f}",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert_eq!(encode_segment("Fabrikam Fiber"), "Fabrikam%20Fiber");
        assert_eq!(encode_segment("é"), "%C3%A9");
    }

    #[test]
    fn tokens_and_codes() {
        assert!(valid_bearer("eyJ0eXAi.abc-_~+/="));
        assert!(!valid_bearer("a b") && !valid_bearer("a\r\nX: y") && !valid_bearer(""));
        assert!(valid_continuation("abc=="));
        assert!(!valid_continuation("a b") && !valid_continuation(""));
        assert_eq!(
            tf_code("TF400813: not authorized").as_deref(),
            Some("TF400813")
        );
        assert_eq!(tf_code("nope TF1"), None);
        assert!(valid_oid(&"a".repeat(40)) && !valid_oid(&"A".repeat(40)));
    }

    #[test]
    fn list_count_must_match() {
        let l: List<u8> = serde_json::from_str(r#"{"count":2,"value":[1]}"#).unwrap();
        assert!(l.items().is_err());
        let l: List<u8> = serde_json::from_str(r#"{"count":1}"#).unwrap();
        assert!(l.items().is_err());
        let l: List<u8> = serde_json::from_str(r#"{"value":[1,2]}"#).unwrap();
        assert_eq!(l.items().unwrap(), vec![1, 2]);
    }

    #[test]
    fn visibility_fails_closed() {
        let p = |v: &str| -> WProject { serde_json::from_str(v).unwrap() };
        assert!(p(r#"{"id":"x","name":"n","visibility":"public"}"#).public());
        assert!(!p(r#"{"id":"x","name":"n","visibility":"Public"}"#).public());
        assert!(!p(r#"{"id":"x","name":"n"}"#).public());
        assert!(!p(r#"{"id":"x","name":"n","state":"deleting"}"#).well_formed());
    }
}
