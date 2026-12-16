//! Opt-in live contract test against the P7 stand's Gitea (`ops/stand` on
//! lane/test-stand). Skipped unless both variables are set:
//!
//! - `LANTERNFISH_STAND_GITEA_URL`: a loopback origin, normally the tunnel
//!   `http://127.0.0.1:3000` that `ops/stand/tunnel.sh` prints;
//! - `LANTERNFISH_STAND_GITEA_TOKEN`: a full-scope token of the stand admin
//!   (`stadmin`). It is read from the environment and never printed.
//!
//! Optional: `LANTERNFISH_STAND_GITEA_SCOPES` (comma list, default `all`) and
//! `LANTERNFISH_STAND_EXPECTED` (path to `expected.tsv`; default: the copy
//! vendored under `tests/fixtures/gitea/`). Any non-loopback URL is refused,
//! so the test can never reach a real host.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::host::Identity;
use lanternfish_scm::hosts::gitea::{GiteaConfig, GiteaHost, GiteaIdentity};
use lanternfish_scm::http::{UreqTransport, origin_of};
use lanternfish_scm::model::{HostId, IdentityId};
use lanternfish_scm::readers::parse_expected;

const URL: &str = "LANTERNFISH_STAND_GITEA_URL";
const TOKEN: &str = "LANTERNFISH_STAND_GITEA_TOKEN";

use common::loopback;

#[test]
fn live_stand_matches_expected_tsv() {
    let (Ok(url), true) = (std::env::var(URL), std::env::var_os(TOKEN).is_some()) else {
        eprintln!("skipped: set {URL} and {TOKEN} to run the live Gitea contract test");
        return;
    };
    let origin = origin_of(&url).expect("stand URL must be http(s) without userinfo");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let scopes = std::env::var("LANTERNFISH_STAND_GITEA_SCOPES").unwrap_or_else(|_| "all".into());
    let expected_text = match std::env::var("LANTERNFISH_STAND_EXPECTED") {
        Ok(p) => std::fs::read_to_string(p).expect("read expected.tsv"),
        Err(_) => include_str!("fixtures/gitea/expected.tsv").to_string(),
    };
    let expected = parse_expected(&expected_text).expect("parse expected.tsv");

    let transport = UreqTransport::new(&origin, Duration::from_secs(30), 16 << 20).unwrap();
    let ident = IdentityId("stand-admin".into());
    let host_id = HostId::new("gitea").unwrap();
    let host = GiteaHost::new(
        host_id.clone(),
        HostKind::Gitea,
        Arc::new(transport),
        BTreeMap::from([(
            ident.clone(),
            GiteaIdentity {
                secret: SecretRef::Env(TOKEN.into()),
                scopes: scopes.split(',').map(|s| s.trim().to_string()).collect(),
            },
        )]),
        // The stand keeps REQUIRE_SIGNIN_VIEW at its default (false).
        GiteaConfig {
            anonymous_public: true,
            ..GiteaConfig::default()
        },
    )
    .unwrap();
    let id = Identity {
        id: ident,
        host: host_id,
    };
    let bad = common::matrix_mismatches(&host, &id, &expected);
    assert!(
        bad.is_empty(),
        "stand disagrees with expected.tsv:\n{}",
        bad.join("\n")
    );
}

#[test]
fn loopback_check() {
    assert!(loopback("http://127.0.0.1:3000"));
    assert!(loopback("http://localhost"));
    assert!(loopback("http://[::1]:3000"));
    assert!(!loopback("http://127.0.0.1.example.test:3000"));
    assert!(!loopback("https://gitea.example.test"));
}
