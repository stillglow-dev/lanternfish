//! Opt-in live contract test against the P7 stand's Gerrit (`ops/stand`
//! on lane/test-stand). Skipped unless both variables are set:
//!
//! - `LANTERNFISH_STAND_GERRIT_URL`: a loopback origin, normally
//!   `http://127.0.0.1:8080` (or the tunnel `ops/stand/tunnel.sh` prints);
//! - `LANTERNFISH_STAND_GERRIT_TOKEN`: the stand admin's HTTP password /
//!   auth token (`GERRIT_ADMIN_PASSWORD` in the stand's `secrets.env`). It is
//!   read from the environment and never printed.
//!
//! Optional: `LANTERNFISH_STAND_GERRIT_USER` (default `admin`) and
//! `LANTERNFISH_STAND_EXPECTED` (path to `expected.tsv`; default: the copy
//! vendored under `tests/fixtures/gitea/`). Any non-loopback URL is refused,
//! so the test can never reach a real host.
//!
//! Git over plain http is outside the hardened helpers' protocol allowlist,
//! so the indexed refs and their reachability come from REST instead
//! (`/branches/`, `/tags/`, `/commits/{id}/in`). The stand grants no Run
//! As, so this exercises the "every in-scope project is a candidate" path.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use lanternfish_scm::cred::{IdentityRole, SecretRef};
use lanternfish_scm::host::Identity;
use lanternfish_scm::hosts::gerrit::wire::{enc, strip_xssi};
use lanternfish_scm::hosts::gerrit::{GerritConfig, GerritHost, GerritIdentity, StaticRefs};
use lanternfish_scm::http::{HeaderValue, Request, Transport, UreqTransport, origin_of};
use lanternfish_scm::model::{HostId, HostRepoId, IdentityId, Oid, RefTip, RepoKey};
use lanternfish_scm::readers::parse_expected;

use common::{block_on, loopback};

const URL: &str = "LANTERNFISH_STAND_GERRIT_URL";
const TOKEN: &str = "LANTERNFISH_STAND_GERRIT_TOKEN";

fn get(t: &UreqTransport, auth: &str, path: &str) -> serde_json::Value {
    let mut req = Request::get(path);
    req.headers
        .push(("Authorization".into(), HeaderValue::sensitive(auth)));
    let r = block_on(t.send(req)).expect("stand request");
    assert_eq!(r.status, 200, "GET {path}");
    serde_json::from_slice(strip_xssi(&r.body).expect("xssi")).expect("json")
}

#[test]
fn live_stand_matches_expected_tsv() {
    let (Ok(url), true) = (std::env::var(URL), std::env::var_os(TOKEN).is_some()) else {
        eprintln!("skipped: set {URL} and {TOKEN} to run the live Gerrit contract test");
        return;
    };
    let origin = origin_of(&url).expect("stand URL must be http(s) without userinfo");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let user = std::env::var("LANTERNFISH_STAND_GERRIT_USER").unwrap_or_else(|_| "admin".into());
    let expected_text = match std::env::var("LANTERNFISH_STAND_EXPECTED") {
        Ok(p) => std::fs::read_to_string(p).expect("read expected.tsv"),
        Err(_) => include_str!("fixtures/gitea/expected.tsv").to_string(),
    };
    let expected = parse_expected(&expected_text).expect("parse expected.tsv");

    let transport =
        Arc::new(UreqTransport::new(&origin, Duration::from_secs(30), 16 << 20).unwrap());
    let ident = IdentityId("stand-admin".into());
    let host_id = HostId::new("gerrit").unwrap();
    let refs = Arc::new(StaticRefs::default());
    let host = GerritHost::new(
        host_id.clone(),
        transport.clone(),
        BTreeMap::from([(
            ident.clone(),
            GerritIdentity {
                secret: SecretRef::Env(TOKEN.into()),
                role: IdentityRole::Sync,
                username: user,
            },
        )]),
        GerritConfig::default(),
        refs.clone(),
    )
    .unwrap();
    let id = Identity {
        id: ident.clone(),
        host: host_id.clone(),
    };
    let cred = host.git_cred(&ident).expect("credential");
    let auth = cred.authorization.as_ref().expect("basic auth");
    let auth = auth.expose();

    // Indexed refs and reachability, from REST.
    let mut indexed = BTreeMap::new();
    for m in common::all_repos(&host, &id) {
        if m.disabled {
            continue;
        }
        let p = m.key.repo.as_str().to_string();
        let base = format!("/a/projects/{}", enc(&p));
        let mut tips = Vec::new();
        let mut branches: BTreeMap<String, Oid> = BTreeMap::new();
        for b in get(&transport, auth, &format!("{base}/branches/"))
            .as_array()
            .unwrap()
        {
            let name = b["ref"].as_str().unwrap();
            if let Some(short) = name.strip_prefix("refs/heads/") {
                let o = Oid::new(b["revision"].as_str().unwrap().to_string()).unwrap();
                branches.insert(short.to_string(), o.clone());
                tips.push(RefTip::new(name, o, None).unwrap());
            }
        }
        for t in get(&transport, auth, &format!("{base}/tags/"))
            .as_array()
            .unwrap()
        {
            let name = t["ref"].as_str().unwrap();
            let rev = Oid::new(t["revision"].as_str().unwrap().to_string()).unwrap();
            let commit = t["object"]
                .as_str()
                .map(|o| Oid::new(o.to_string()).unwrap());
            let c = commit.clone().unwrap_or_else(|| rev.clone());
            let inn = get(
                &transport,
                auth,
                &format!("{base}/commits/{}/in", c.as_str()),
            );
            for b in inn["branches"].as_array().into_iter().flatten() {
                let b = b.as_str().unwrap();
                let short = b.strip_prefix("refs/heads/").unwrap_or(b);
                if let Some(tip) = branches.get(short) {
                    refs.reachable(c.clone(), tip.clone());
                }
            }
            tips.push(RefTip::new(name, rev, commit).unwrap());
        }
        indexed.insert(p.clone(), tips.iter().map(|t| t.name.clone()).collect());
        refs.set(
            RepoKey::new(host_id.clone(), HostRepoId::new(&p).unwrap()),
            tips,
        );
    }
    let accounts: BTreeMap<String, i64> = common::USERS
        .iter()
        .map(|u| {
            let a = get(&transport, auth, &format!("/a/accounts/{u}"));
            (u.to_string(), a["_account_id"].as_i64().unwrap())
        })
        .collect();

    let m = common::gerrit_matrix(&host, &id, &expected, &accounts, &indexed);
    assert!(
        m.bad.is_empty(),
        "stand disagrees with expected.tsv:\n{}",
        m.bad.join("\n")
    );
}
