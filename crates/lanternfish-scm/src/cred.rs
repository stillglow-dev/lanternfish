//! Credential records and secret handles (design §11.1, §12).
//!
//! The store never holds a secret, only a [`SecretRef`] naming where the
//! secret lives. Resolved secrets are [`Secret`] values whose `Debug`
//! redacts the content, so a secret cannot reach a log by formatting.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::{HostId, IdentityId, PrincipalId, UnixMillis};

/// Where a secret lives: `env:NAME` or `file:/abs/path` (a keychain or
/// vault backend comes later).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum SecretRef {
    Env(String),
    File(PathBuf),
}

impl SecretRef {
    pub fn parse(s: &str) -> Result<Self, String> {
        if let Some(name) = s.strip_prefix("env:") {
            let ok = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                && !name.as_bytes()[0].is_ascii_digit();
            return if ok {
                Ok(Self::Env(name.to_string()))
            } else {
                Err(format!("bad env secret name {name:?}"))
            };
        }
        if let Some(p) = s.strip_prefix("file:") {
            let p = PathBuf::from(p);
            return if p.is_absolute()
                && !p
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                Ok(Self::File(p))
            } else {
                Err("file secret path must be absolute without '..'".into())
            };
        }
        Err("secret handle must be env:NAME or file:/abs/path".into())
    }

    /// Resolve to the secret. Trailing newlines from files are trimmed. A
    /// file is read through [`crate::secfile::read_checked`] (owner, mode,
    /// symlink and swap checks, TM-G6) on every call.
    pub fn resolve(&self) -> anyhow::Result<Secret> {
        let v = match self {
            Self::Env(n) => {
                std::env::var(n).map_err(|_| anyhow::anyhow!("secret env var {n} not set"))?
            }
            Self::File(p) => {
                let class = crate::secfile::FileClass::Secret {
                    allow_group_read: crate::secfile::allow_group_read(),
                };
                let bytes = crate::secfile::read_checked(p, class)
                    .map_err(|e| anyhow::anyhow!("secret file: {e:#}"))?;
                String::from_utf8(bytes)
                    .map_err(|_| anyhow::anyhow!("secret file {} is not UTF-8", p.display()))?
            }
        };
        Ok(Secret(v.trim_end_matches(['\n', '\r']).to_string()))
    }
}

impl TryFrom<String> for SecretRef {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Self::parse(&s)
    }
}
impl From<SecretRef> for String {
    fn from(r: SecretRef) -> String {
        r.to_string()
    }
}
impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(n) => write!(f, "env:{n}"),
            Self::File(p) => write!(f, "file:{}", p.display()),
        }
    }
}

/// A resolved secret. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// A secret built from resolved material (e.g. an assembled
    /// `Authorization` value).
    pub(crate) fn from_owned(s: String) -> Self {
        Self(s)
    }

    #[cfg(test)]
    pub(crate) fn for_test(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(<redacted {} bytes>)", self.0.len())
    }
}

/// Credential kinds (design §12.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredKind {
    HttpAccessToken,
    Pat,
    ScopedPat,
    GlobalPat,
    GroupOrProjectToken,
    ServiceAccount,
    OAuth,
    EntraServicePrincipal,
    AuthToken,
    HttpPassword,
    AppPassword,
    ApiToken,
    DeployToken,
    BasicAuth,
    Ntlm,
    /// A GitHub App: a private key that signs a JWT, exchanged for hourly
    /// installation tokens (`scm-github.md` §5.3, R13). Pinned name:
    /// `snake_case` would make it `git_hub_app`.
    #[serde(rename = "github_app")]
    GitHubApp,
    /// A GitHub fine-grained personal access token (one resource owner).
    FineGrainedPat,
}

/// Role of an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityRole {
    Sync,
    User,
}

/// A configured identity: what the store holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRecord {
    pub id: IdentityId,
    pub host: HostId,
    pub role: IdentityRole,
    /// For user identities, the principal the delegated token belongs to.
    pub principal: Option<PrincipalId>,
    pub kind: CredKind,
    pub secret: SecretRef,
    pub scopes: Vec<String>,
    pub expires_at: Option<UnixMillis>,
}

/// Outcome of validating a credential at registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialReport {
    pub accepted: bool,
    pub warnings: Vec<String>,
    pub rejections: Vec<String>,
    pub expires_at: Option<UnixMillis>,
    pub scope_full: Option<bool>,
}

/// Expiry warning thresholds (design §12.2): 30, 7 and 1 days.
pub fn expiry_warning(expires_at: Option<UnixMillis>, now: UnixMillis) -> Option<&'static str> {
    let exp = expires_at?;
    if exp <= now {
        return Some("expired");
    }
    let left = exp.since(now).as_secs();
    const DAY: u64 = 86_400;
    if left <= DAY {
        Some("expires within 1 day")
    } else if left <= 7 * DAY {
        Some("expires within 7 days")
    } else if left <= 30 * DAY {
        Some("expires within 30 days")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_ref_parse() {
        assert_eq!(
            SecretRef::parse("env:BBDC_TOKEN").unwrap(),
            SecretRef::Env("BBDC_TOKEN".into())
        );
        assert!(SecretRef::parse("env:").is_err());
        assert!(SecretRef::parse("env:lower").is_err());
        assert!(SecretRef::parse("env:1X").is_err());
        assert!(SecretRef::parse("file:/abs/tok").is_ok());
        assert!(SecretRef::parse("file:rel/tok").is_err());
        assert!(SecretRef::parse("file:/a/../b").is_err());
        assert!(SecretRef::parse("ghp_literal_token").is_err());
        let r = SecretRef::parse("env:X_1").unwrap();
        assert_eq!(SecretRef::parse(&r.to_string()).unwrap(), r);
    }

    #[test]
    fn secret_debug_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tok");
        std::fs::write(&p, "s3cr3t-value\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let s = SecretRef::File(p.clone()).resolve().unwrap();
        assert_eq!(s.expose(), "s3cr3t-value");
        assert!(!format!("{s:?}").contains("s3cr3t"));
        // Every resolve re-checks the file (TM-G6): a mode loosened after
        // startup is refused, and the error never carries the value.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = format!("{:#}", SecretRef::File(p).resolve().unwrap_err());
        assert!(e.contains("0600") && !e.contains("s3cr3t"), "{e}");
    }

    /// The GitHub kinds keep the names the config and store use.
    #[test]
    fn github_cred_kind_names() {
        for (k, s) in [
            (CredKind::GitHubApp, "\"github_app\""),
            (CredKind::FineGrainedPat, "\"fine_grained_pat\""),
            (CredKind::Pat, "\"pat\""),
        ] {
            assert_eq!(serde_json::to_string(&k).unwrap(), s);
            assert_eq!(serde_json::from_str::<CredKind>(s).unwrap(), k);
        }
    }

    #[test]
    fn expiry_thresholds() {
        let now = UnixMillis(1_000_000_000_000);
        let day = 86_400_000;
        assert_eq!(expiry_warning(None, now), None);
        assert_eq!(expiry_warning(Some(now), now), Some("expired"));
        assert_eq!(
            expiry_warning(Some(UnixMillis(now.0 + day / 2)), now),
            Some("expires within 1 day")
        );
        assert_eq!(
            expiry_warning(Some(UnixMillis(now.0 + 3 * day)), now),
            Some("expires within 7 days")
        );
        assert_eq!(
            expiry_warning(Some(UnixMillis(now.0 + 20 * day)), now),
            Some("expires within 30 days")
        );
        assert_eq!(
            expiry_warning(Some(UnixMillis(now.0 + 40 * day)), now),
            None
        );
    }
}
