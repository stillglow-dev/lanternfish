//! Opt-in live contract test against Azure DevOps **Services** (design
//! §20.12, slice A8). Skipped (returns at once, before any transport is
//! built) unless both are set:
//!
//! - `LANTERNFISH_LIVE_ADO_ORG`: the organization name;
//! - `LANTERNFISH_LIVE_ADO_PAT_FILE`: an absolute path to a file holding an
//!   organization-scoped PAT, mode 0600 (checked). The secret is never read
//!   from an environment variable's value and never printed.
//!
//! Optional: `LANTERNFISH_LIVE_ADO_SELF` (the sync identity's storage key):
//! linked, so every repo the identity can list must come back granted to it
//! or disclosed as lossy (the self-applicable half of §20.11 N1).
//!
//! Read-only by default: project and repo listing, the namespace bits, one
//! repo snapshot per repo of the first project (ACL Query full and
//! descriptor-filtered, Identities, entitlements). Prints counts only.
//!
//! **Mutating mode** needs `LANTERNFISH_LIVE_ADO_WRITE=1`,
//! `LANTERNFISH_LIVE_ADO_SCRATCH_PROJECT` (a project GUID),
//! `LANTERNFISH_LIVE_ADO_RECEIVER` (an https receiver URL whose last
//! segment is at least 8 characters) and `LANTERNFISH_LIVE_ADO_HOOK_SECRET_FILE`
//! (mode 0600). In the scratch project only, it creates the subscriptions,
//! reads their health and deletes them. It never touches ACLs or groups.
//!
//! Only the fixed Services origins are reachable from here; this is the
//! one test in the crate that may leave loopback, and only under the gates.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use common::block_on;
use lanternfish_scm::cred::{IdentityRole, SecretRef};
use lanternfish_scm::host::{CodeHost, Identity, ReceiverTarget, SubScope};
use lanternfish_scm::hosts::ado::auth::AdoCred;
use lanternfish_scm::hosts::ado::{
    AdoConfig, AdoHost, AdoIdentity, AdoTransports, REST_TIMEOUT, SERVICES_ORIGIN, VSAEX_ORIGIN,
    VSSPS_ORIGIN,
};
use lanternfish_scm::http::{Transport, UreqTransport};
use lanternfish_scm::model::{HostId, IdentityId, Subject};

const ORG: &str = "LANTERNFISH_LIVE_ADO_ORG";
const PAT_FILE: &str = "LANTERNFISH_LIVE_ADO_PAT_FILE";

fn secret_file(var: &str) -> SecretRef {
    let p = PathBuf::from(std::env::var(var).unwrap_or_else(|_| panic!("{var} not set")));
    assert!(p.is_absolute(), "{var} must be an absolute path");
    let mode = std::fs::metadata(&p).expect(var).permissions().mode() & 0o777;
    assert_eq!(
        mode & 0o077,
        0,
        "{var} must not be readable by group or others (0600)"
    );
    SecretRef::File(p)
}

fn transport(origin: &str) -> Arc<dyn Transport> {
    Arc::new(UreqTransport::new(origin, REST_TIMEOUT, 16 << 20).expect("transport"))
}

#[test]
fn live_services_contract() {
    let (Ok(org), true) = (std::env::var(ORG), std::env::var_os(PAT_FILE).is_some()) else {
        eprintln!("skipped: set {ORG} and {PAT_FILE} to run the live Azure DevOps contract test");
        return;
    };
    let pat = secret_file(PAT_FILE);
    let iid = IdentityId("sync".into());
    let host = AdoHost::new(
        HostId::new("ado-live").unwrap(),
        AdoConfig::services(&org),
        AdoTransports {
            core: transport(SERVICES_ORIGIN),
            login: None,
            imds: None,
            vssps: Some(transport(VSSPS_ORIGIN)),
            vsaex: Some(transport(VSAEX_ORIGIN)),
        },
        BTreeMap::from([(
            iid.clone(),
            AdoIdentity {
                role: IdentityRole::Sync,
                cred: AdoCred::Pat { secret: pat },
            },
        )]),
    )
    .expect("host (the organization name must be valid)");
    let id = Identity {
        id: iid,
        host: HostId::new("ado-live").unwrap(),
    };
    let me = std::env::var("LANTERNFISH_LIVE_ADO_SELF").ok();
    if let Some(s) = &me {
        host.set_links(std::slice::from_ref(s))
            .expect("self is a GUID");
    }

    let projects = block_on(host.list_projects(&id.id)).expect("projects");
    eprintln!("projects: {}", projects.len());
    if projects.is_empty() {
        return;
    }
    let mut repos = Vec::new();
    let mut page = None;
    loop {
        let p = block_on(host.list_repos(&id, page)).expect("list_repos");
        let done = p.next.is_none();
        repos.extend(p.items);
        if done || repos.len() > 50 {
            break;
        }
        page = p.next;
    }
    eprintln!("repos listed (first pages): {}", repos.len());
    host.begin_perm_sweep();
    let (mut snaps, mut lossy, mut unreadable, mut self_granted) = (0, 0, 0, 0);
    for m in repos.iter().take(20) {
        match block_on(host.sync_perms_repo(&id, &m.key.repo)) {
            Ok(s) => {
                snaps += 1;
                if !s.complete {
                    lossy += 1;
                }
                if let Some(me) = &me {
                    let granted = s
                        .grants
                        .iter()
                        .any(|g| g.subject == Subject::Account(me.to_ascii_lowercase()));
                    if granted {
                        self_granted += 1;
                    }
                    assert!(
                        granted || !s.complete || m.disabled,
                        "a listed repo is neither granted to the sync identity nor disclosed lossy"
                    );
                }
            }
            Err(e) => {
                unreadable += 1;
                eprintln!("snapshot error class: {:?}", e.class());
            }
        }
    }
    eprintln!(
        "snapshots: {snaps}, lossy: {lossy}, errors: {unreadable}, self granted: {self_granted}, disagreements: {}",
        host.eval_disagreements()
    );

    if std::env::var("LANTERNFISH_LIVE_ADO_WRITE").as_deref() != Ok("1") {
        return;
    }
    let scratch = std::env::var("LANTERNFISH_LIVE_ADO_SCRATCH_PROJECT").expect("scratch project");
    let receiver = std::env::var("LANTERNFISH_LIVE_ADO_RECEIVER").expect("receiver URL");
    assert!(
        receiver.starts_with("https://"),
        "the receiver must be https"
    );
    let target = ReceiverTarget {
        url: receiver,
        secret: Some(secret_file("LANTERNFISH_LIVE_ADO_HOOK_SECRET_FILE")),
    };
    let sub =
        block_on(host.subscribe(&id, &SubScope::Project(scratch), &target)).expect("subscribe");
    let h = block_on(host.subscription_health(&id, &sub)).expect("health");
    eprintln!("subscription health after create: {}", h.as_str());
    block_on(host.unsubscribe(&id, &sub)).expect("unsubscribe");
}
