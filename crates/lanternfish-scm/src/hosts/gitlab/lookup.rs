//! Account lookups for enrollment (R124 slice 2, `team-eval.md` §1.3):
//! `GET /users/:id` and `GET /users?username=`, with the sync identity's
//! token and no Sudo (the administrator's own view). The answer is
//! untrusted ([`crate::lookup`]): the asked id must be answered, and a
//! login must answer exactly one row.

use serde::Deserialize;

use crate::error::{HostError, RequestContext};
use crate::http::Request;
use crate::lookup::{AccountAnswer, AccountKind, AccountQuery, valid_login};
use crate::model::IdentityId;

use super::{F_API, GitLabHost, parse_json, protocol};

/// The fields of a GitLab user a lookup shows.
#[derive(Debug, Deserialize)]
struct WUserInfo {
    id: i64,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// A bot (project, group or service account bots).
    #[serde(default)]
    bot: Option<bool>,
    /// `human`, or a bot or internal type (`project_bot`, `ghost`, …).
    #[serde(default)]
    user_type: Option<String>,
}

impl WUserInfo {
    fn answer(self) -> AccountAnswer {
        let kind = match (self.bot, self.user_type.as_deref()) {
            (Some(true), _) => AccountKind::Bot,
            (_, Some(t)) if t != "human" => AccountKind::Bot,
            (Some(false), _) | (_, Some(_)) => AccountKind::User,
            (None, None) => AccountKind::Unknown,
        };
        AccountAnswer {
            id: self.id.to_string(),
            login: self.username,
            display: self.name,
            kind,
        }
    }
}

impl GitLabHost {
    /// What the host says account `q` is, through identity `iid`.
    /// `Ok(None)`: no such account. The answer is untrusted
    /// ([`crate::lookup`]).
    pub async fn lookup_account(
        &self,
        iid: &IdentityId,
        q: &AccountQuery,
    ) -> Result<Option<AccountAnswer>, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        match q {
            AccountQuery::Id(id) => {
                let n = id
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == *id)
                    .ok_or_else(|| protocol("lookup: not a canonical user id"))?;
                let r = self
                    .call(
                        iid,
                        Request::get(format!("/api/v4/users/{n}")),
                        ctx,
                        F_API,
                        None,
                        &[404],
                    )
                    .await?;
                if r.status == 404 {
                    return Ok(None);
                }
                let u: WUserInfo = parse_json(&r, "/api/v4/users/:id")?;
                if u.id != n {
                    return Err(protocol(format!("asked for user {n}, got {}", u.id)));
                }
                Ok(Some(u.answer()))
            }
            AccountQuery::Login(login) => {
                if !valid_login(login) {
                    return Err(protocol("lookup: not a login this build asks for"));
                }
                let r = self
                    .call(
                        iid,
                        Request::get(format!("/api/v4/users?username={login}")),
                        ctx,
                        F_API,
                        None,
                        &[],
                    )
                    .await?;
                let mut rows: Vec<WUserInfo> = parse_json(&r, "/api/v4/users?username=")?;
                match rows.len() {
                    0 => Ok(None),
                    1 => Ok(Some(rows.remove(0).answer())),
                    n => Err(protocol(format!(
                        "/api/v4/users?username=: {n} users answered for one login"
                    ))),
                }
            }
        }
    }
}
