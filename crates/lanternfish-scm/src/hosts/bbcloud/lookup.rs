//! Account lookups for enrollment (R124 slice 2, `team-eval.md` §1.2,
//! §1.3): `GET /2.0/users/{uuid}` and the bounded member listing
//! `GET /2.0/workspaces/{W}/members`, through the perms identity. There is
//! no login lookup (nicknames are not stable). Answers are untrusted
//! ([`crate::lookup`]); the listing's paging links are held to this origin,
//! this path and the next page ([`BbcHost::check_next`]) and never
//! followed.

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::error::{HostError, RequestContext};
use crate::http::Request;
use crate::lookup::{AccountAnswer, AccountKind, AccountQuery, MEMBER_PAGES_MAX, MemberListing};
use crate::model::IdentityId;

use super::wire::{Paged, encode, norm_uuid};
use super::{BbcHost, PLAIN, parse_json, protocol};

/// The fields of a Bitbucket Cloud user a lookup shows.
#[derive(Debug, Deserialize)]
struct WUserInfo {
    uuid: String,
    #[serde(default)]
    nickname: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    /// `user`, `team` (a workspace) or `app_user`.
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

/// One `workspace_membership` row.
#[derive(Debug, Deserialize)]
struct WMembership {
    #[serde(default)]
    user: Option<WUserInfo>,
}

impl WUserInfo {
    fn answer(self) -> AccountAnswer {
        let kind = match self.kind.as_deref() {
            Some("user") => AccountKind::User,
            Some("team") => AccountKind::Organization,
            Some("app_user") => AccountKind::Bot,
            _ => AccountKind::Unknown,
        };
        AccountAnswer {
            id: self.uuid,
            login: self.nickname,
            display: self.display_name,
            kind,
        }
    }
}

impl BbcHost {
    /// Every REST call sent so far, on every bucket (a lookup logs this
    /// count and nothing else, §1.2).
    pub fn calls_sent_total(&self) -> u64 {
        self.sent.lock().expect("sent").values().sum()
    }

    /// What the host says account `q` is, through identity `iid`.
    /// `Ok(None)`: no such account. By uuid only. The answer is untrusted
    /// ([`crate::lookup`]).
    pub async fn lookup_account(
        &self,
        iid: &IdentityId,
        q: &AccountQuery,
    ) -> Result<Option<AccountAnswer>, HostError> {
        let uuid = match q {
            AccountQuery::Id(u) => u,
            AccountQuery::Login(_) => {
                return Err(protocol(
                    "lookup: Bitbucket Cloud has no login lookup (list the workspace's members)",
                ));
            }
        };
        if norm_uuid(uuid).as_deref() != Some(uuid.as_str()) {
            return Err(protocol("lookup: not a canonical account uuid"));
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call(
                iid,
                Request::get(format!("/2.0/users/{}", encode(uuid))),
                ctx,
                PLAIN,
                &[404],
            )
            .await?;
        if r.status == 404 {
            return Ok(None);
        }
        let u: WUserInfo = parse_json(&r, "/2.0/users/{user}")?;
        if norm_uuid(&u.uuid).as_deref() != Some(uuid.as_str()) {
            return Err(protocol("/2.0/users/{user}: another account answered"));
        }
        Ok(Some(u.answer()))
    }

    /// The members of configured workspace `workspace` (its slug), at most
    /// [`MEMBER_PAGES_MAX`] pages, through the perms identity `iid` (§1.2).
    /// A listing with more pages is returned with `more` set, never as if
    /// whole. Any other anomaly (a next link off this origin or path, a
    /// page that is not the one asked, a repeated row, a row without a
    /// user) fails the listing.
    pub async fn list_members(
        &self,
        iid: &IdentityId,
        workspace: &str,
    ) -> Result<MemberListing, HostError> {
        let i = self
            .cfg
            .workspaces
            .iter()
            .position(|w| w == workspace)
            .ok_or_else(|| protocol("lookup: not a configured workspace"))?;
        let before = self.calls_sent_total();
        let ws = self.ws_uuid(iid, i).await?;
        let path = format!("/2.0/workspaces/{}/members", encode(&ws));
        let params = [("pagelen", self.cfg.page_len.to_string())];
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let mut out = MemberListing::default();
        let mut seen = BTreeSet::new();
        let mut page = 1u64;
        loop {
            let url = Self::page_url(&path, &params, page);
            let r = self
                .call(iid, Request::get(url), ctx.clone(), PLAIN, &[])
                .await?;
            let p: Paged<WMembership> = parse_json(&r, "/2.0/workspaces/{w}/members")?;
            if p.page.is_some_and(|n| n != page) {
                return Err(protocol(format!("{path}: asked page {page}")));
            }
            let values = p
                .values
                .ok_or_else(|| protocol(format!("{path}: values missing")))?;
            if values.len() > self.cfg.page_len as usize {
                return Err(protocol(format!("{path}: page larger than asked")));
            }
            if page == 1 {
                out.size = p.size;
            }
            for m in values {
                let u = m
                    .user
                    .ok_or_else(|| protocol(format!("{path}: membership without a user")))?;
                if !seen.insert(u.uuid.clone()) {
                    return Err(protocol(format!("{path}: a member listed twice")));
                }
                out.rows.push(u.answer());
            }
            match p.next {
                None => break,
                Some(n) => {
                    self.check_next(&n, &path, &params, page)?;
                    if page >= u64::from(MEMBER_PAGES_MAX) {
                        out.more = true;
                        break;
                    }
                    page += 1;
                }
            }
        }
        out.calls = self.calls_sent_total() - before;
        Ok(out)
    }
}
