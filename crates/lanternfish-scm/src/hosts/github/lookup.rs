//! Account lookups for enrollment (R124 slice 2, `team-eval.md` §1.3):
//! `GET /user/{id}` and `GET /users/{login}`, as the sync identity of the
//! first configured organisation (its installation token, or the PAT). The
//! answer is untrusted ([`crate::lookup`]): the asked id must be answered.

use serde::Deserialize;

use crate::error::{HostError, RequestContext};
use crate::http::Request;
use crate::lookup::{AccountAnswer, AccountKind, AccountQuery, valid_login};
use crate::model::IdentityId;

use super::{Auth, GitHubHost, PLAIN, parse_json, protocol};

/// The fields of a GitHub user a lookup shows.
#[derive(Debug, Deserialize)]
struct WUserInfo {
    id: i64,
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// `User`, `Organization` or `Bot`.
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

impl GitHubHost {
    /// What the host says account `q` is, through the sync identity `iid`.
    /// `Ok(None)`: no such account. The answer is untrusted
    /// ([`crate::lookup`]).
    pub async fn lookup_account(
        &self,
        iid: &IdentityId,
        q: &AccountQuery,
    ) -> Result<Option<AccountAnswer>, HostError> {
        self.require_sync(iid)?;
        if self.cfg.orgs.is_empty() {
            return Err(protocol("lookup: no organisation configured"));
        }
        let (path, want) = match q {
            AccountQuery::Id(id) => {
                let n = id
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == *id)
                    .ok_or_else(|| protocol("lookup: not a canonical user id"))?;
                (format!("/user/{n}"), Some(n))
            }
            AccountQuery::Login(login) => {
                if !valid_login(login) {
                    return Err(protocol("lookup: not a login this build asks for"));
                }
                (format!("/users/{login}"), None)
            }
        };
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call(
                Auth::Org(iid.clone(), 0),
                Request::get(self.path(&path)),
                ctx,
                PLAIN,
                &[404],
            )
            .await?;
        if r.status == 404 {
            return Ok(None);
        }
        let u: WUserInfo = parse_json(&r, "/users/{user}")?;
        if let Some(n) = want
            && u.id != n
        {
            return Err(protocol(format!("asked for user {n}, got {}", u.id)));
        }
        let kind = match u.kind.as_deref() {
            Some("User") => AccountKind::User,
            Some("Organization") => AccountKind::Organization,
            Some("Bot") => AccountKind::Bot,
            _ => AccountKind::Unknown,
        };
        Ok(Some(AccountAnswer {
            id: u.id.to_string(),
            login: u.login,
            display: u.name,
            kind,
        }))
    }
}
