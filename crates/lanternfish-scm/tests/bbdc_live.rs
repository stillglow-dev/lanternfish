//! Opt-in live contract test against a Bitbucket DC stand (design §18.8,
//! slice 10e). Skipped unless both variables are set:
//!
//! - `LANTERNFISH_STAND_BITBUCKET_URL`: a loopback origin, normally the
//!   tunnel `http://127.0.0.1:7990` from `ops/stand/tunnel.sh`;
//! - `LANTERNFISH_STAND_BITBUCKET_TOKEN`: a user-scope HTTP access token of
//!   the stand admin (`stadmin`). Read from the environment, never printed.
//!
//! The stand needs a user-supplied evaluation (or 3-hour timebomb [BD28])
//! licence and a seeded matrix (`ops/stand/seed-bitbucket.sh`, a stub on
//! lane/test-stand until a licence exists), so this test has **not run
//! yet**. When it does, it confirms the shapes `fixtures/bbdc/gen.py` marks
//! as inferred.
//!
//! Optional:
//! - `LANTERNFISH_STAND_BITBUCKET_ADMIN` (default `stadmin`) and
//!   `LANTERNFISH_STAND_BITBUCKET_TOKEN_ID` (to read the token's expiry);
//! - `LANTERNFISH_STAND_BITBUCKET_PUBLIC` (`1`/`0`, default `1`): whether
//!   the stand has `feature.public.access` on;
//! - `LANTERNFISH_STAND_BITBUCKET_USER_TOKEN_<NAME>` (e.g. `..._ALICE`): a
//!   user's own REPO_READ token; each one set adds the user-centric
//!   cross-check for that user (ground truth: that user's own `/repos`);
//! - `LANTERNFISH_STAND_EXPECTED`: path to `expected.tsv` (default: the copy
//!   vendored under `tests/fixtures/gitea/`).

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{USERS, bbdc_matrix_mismatches, block_on, loopback};
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::host::{CodeHost, Identity};
use lanternfish_scm::hosts::bbdc::{BbdcConfig, BbdcHost, BbdcIdentity, GitAuth, RestAuth, loss};
use lanternfish_scm::http::{UreqTransport, origin_of};
use lanternfish_scm::model::{HostId, IdentityId};
use lanternfish_scm::readers::parse_expected;

const URL: &str = "LANTERNFISH_STAND_BITBUCKET_URL";
const TOKEN: &str = "LANTERNFISH_STAND_BITBUCKET_TOKEN";

#[test]
fn live_stand_matches_expected_tsv() {
    let (Ok(url), true) = (std::env::var(URL), std::env::var_os(TOKEN).is_some()) else {
        eprintln!("skipped: set {URL} and {TOKEN} to run the live Bitbucket DC contract test");
        return;
    };
    let origin = origin_of(&url).expect("stand URL must be http(s) without userinfo");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let expected_text = match std::env::var("LANTERNFISH_STAND_EXPECTED") {
        Ok(p) => std::fs::read_to_string(p).expect("read expected.tsv"),
        Err(_) => include_str!("fixtures/gitea/expected.tsv").to_string(),
    };
    let expected = parse_expected(&expected_text).expect("parse expected.tsv");
    let admin =
        std::env::var("LANTERNFISH_STAND_BITBUCKET_ADMIN").unwrap_or_else(|_| "stadmin".into());
    let public = std::env::var("LANTERNFISH_STAND_BITBUCKET_PUBLIC").map_or(true, |v| v != "0");

    let sid = IdentityId("stand-admin".into());
    let mut idents = BTreeMap::from([(
        sid.clone(),
        BbdcIdentity {
            secret: SecretRef::Env(TOKEN.into()),
            role: IdentityRole::Sync,
            auth: RestAuth::Bearer,
            username: Some(admin),
            token_id: std::env::var("LANTERNFISH_STAND_BITBUCKET_TOKEN_ID").ok(),
            scopes: vec![],
            git_auth: GitAuth::default(),
        },
    )]);
    let mut users = BTreeMap::new();
    for u in USERS {
        let var = format!(
            "LANTERNFISH_STAND_BITBUCKET_USER_TOKEN_{}",
            u.to_ascii_uppercase()
        );
        if std::env::var_os(&var).is_some() {
            let iid = IdentityId(format!("user-{u}"));
            idents.insert(
                iid.clone(),
                BbdcIdentity {
                    secret: SecretRef::Env(var),
                    role: IdentityRole::User,
                    auth: RestAuth::Bearer,
                    username: Some(u.into()),
                    token_id: None,
                    scopes: vec!["REPO_READ".into()],
                    git_auth: GitAuth::Bearer,
                },
            );
            users.insert(u.to_string(), iid);
        }
    }
    let transport = UreqTransport::new(&origin, Duration::from_secs(30), 16 << 20).unwrap();
    let host_id = HostId::new("bbdc").unwrap();
    let host = BbdcHost::new(
        host_id.clone(),
        Arc::new(transport),
        idents,
        BbdcConfig {
            public_access: public,
            ..BbdcConfig::default()
        },
    )
    .unwrap();
    let id = Identity {
        id: sid.clone(),
        host: host_id.clone(),
    };
    let report = block_on(host.validate_credential(&CredentialRecord {
        id: sid,
        host: host_id,
        role: IdentityRole::Sync,
        principal: None,
        kind: CredKind::HttpAccessToken,
        secret: SecretRef::Env(TOKEN.into()),
        scopes: vec![],
        expires_at: None,
    }))
    .expect("validate_credential");
    eprintln!("credential report: {report:?}");
    assert!(report.accepted, "{report:?}");
    let bad = bbdc_matrix_mismatches(
        &host,
        &id,
        &expected,
        &[
            loss::GLOBAL_IMPLIED,
            loss::PERSONAL_OWNER,
            loss::SEARCH_DIVERGENCE,
        ],
        &users,
    );
    assert!(
        bad.is_empty(),
        "stand disagrees with expected.tsv:\n{}",
        bad.join("\n")
    );
}
