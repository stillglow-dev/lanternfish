//! Account lookups for enrollment (R124 slice 2, `team-eval.md` §1.3):
//! `GET /users/search?uid=` and `GET /users/{username}`, with the sync
//! identity. The answer is untrusted ([`crate::lookup`]): the asked uid
//! must be answered, alone.

use serde::Deserialize;

use crate::error::{HostError, RequestContext};
use crate::http::Request;
use crate::lookup::{AccountAnswer, AccountKind, AccountQuery, valid_login};
use crate::model::IdentityId;

use super::{GiteaHost, parse_json, protocol};

/// The fields of a Gitea user a lookup shows.
#[derive(Debug, Deserialize)]
struct WUserInfo {
    id: i64,
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    full_name: Option<String>,
}

/// `GET /users/search`.
#[derive(Debug, Deserialize)]
struct WSearch {
    #[serde(default)]
    data: Option<Vec<WUserInfo>>,
}

impl WUserInfo {
    /// Gitea's user answers carry no account type. `users/search` lists
    /// individual accounts only (never an organisation), so an answer to
    /// the by-uid search is a user's; a login answer's kind is unknown
    /// (every link is confirmed by uid afterwards).
    fn answer(self, kind: AccountKind) -> AccountAnswer {
        AccountAnswer {
            id: self.id.to_string(),
            login: self.login,
            display: self.full_name,
            kind,
        }
    }
}

impl GiteaHost {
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
                        Request::get(format!("/api/v1/users/search?uid={n}")),
                        ctx,
                        None,
                        false,
                    )
                    .await?;
                let s: WSearch = parse_json(&r, "/api/v1/users/search")?;
                let mut rows = s
                    .data
                    .ok_or_else(|| protocol("/api/v1/users/search: data missing"))?;
                match rows.len() {
                    0 => Ok(None),
                    1 if rows[0].id == n => Ok(Some(rows.remove(0).answer(AccountKind::User))),
                    1 => Err(protocol(format!("asked for user {n}, got {}", rows[0].id))),
                    k => Err(protocol(format!(
                        "/api/v1/users/search: {k} users answered for one uid"
                    ))),
                }
            }
            AccountQuery::Login(login) => {
                if !valid_login(login) {
                    return Err(protocol("lookup: not a login this build asks for"));
                }
                // An identity-wide context, so a 403 stays the host
                // refusing the sync identity (a credential failure, never
                // "no such account": slice-2 review L2); a 404 on this one
                // endpoint is "no such account".
                let path = format!("/api/v1/users/{login}");
                let r = self
                    .call(iid, Request::get(path.clone()), ctx, None, false)
                    .await;
                let r = match r {
                    Ok(r) => r,
                    Err(HostError::Protocol { detail })
                        if detail == format!("GET {path}: 404 on identity-wide call") =>
                    {
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                };
                let u: WUserInfo = parse_json(&r, "/api/v1/users/{username}")?;
                Ok(Some(u.answer(AccountKind::Unknown)))
            }
        }
    }
}
