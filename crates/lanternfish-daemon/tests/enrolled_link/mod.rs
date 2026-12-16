//! R124 B1: enrolled links in the store, as `principal add` and
//! `principal revoke` make them, reconciled into `account_link` the way
//! the sync role does every round (`identity::apply_with`). Shared by the
//! per-kind user-round tests, which then run the adapter's real user round
//! against its fixture transport.

#![allow(dead_code)]

use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_scm::model::{HostAccount, HostId, SnapshotScope, UnixMillis};
use lanternfish_scm::store::{EnrollAdd, EnrollKey, EnrolledDesire, Store, StoredSnapshot};

pub fn key() -> EnrollKey {
    EnrollKey::from_bytes(&[0x5a; 32]).unwrap()
}

/// Make the store's `account_link` rows what the sync role's reconcile
/// makes them, with the enrollment key (static mode), whatever the
/// fixture's auth mode.
pub fn reconcile(store: &mut Store, cfg: &Config) {
    let hosts: Vec<String> = cfg.hosts.iter().map(|h| h.id.clone()).collect();
    let k = key();
    store
        .reconcile_operator_links_with(
            &identity::desired_links(cfg, &NoResolver).unwrap(),
            &EnrolledDesire {
                key: Some(&k),
                hosts: &hosts,
            },
            UnixMillis::now(),
        )
        .unwrap();
}

/// Enroll `eval:<name>` with one link `host=account`, active for a day,
/// and reconcile.
pub fn enroll(store: &mut Store, cfg: &Config, name: &str, host: &str, account: &str) {
    identity::register(store, cfg, UnixMillis::now()).unwrap();
    let k = key();
    let now = UnixMillis::now();
    store
        .enroll_add(
            &EnrollAdd {
                principal_id: format!("eval:{name}"),
                display: name.into(),
                kind: "user".into(),
                token_mac: k.token_mac(&format!("token-of-{name}")),
                expires_at: now.0 + 86_400_000,
                unchecked: true,
                links: vec![(HostId::new(host).unwrap(), account.into())],
            },
            &k,
            now,
        )
        .unwrap();
    reconcile(store, cfg);
}

/// `principal revoke eval:<name>`, then reconcile.
pub fn revoke(store: &mut Store, cfg: &Config, name: &str) {
    assert!(
        store
            .enroll_revoke(&format!("eval:{name}"), &key(), UnixMillis::now())
            .unwrap()
    );
    reconcile(store, cfg);
}

/// The current user snapshot of `host`/`account`, if any.
pub fn user_snap(store: &Store, host: &str, account: &str) -> Option<StoredSnapshot> {
    store
        .current_snapshot(&SnapshotScope::User {
            account: HostAccount {
                host: HostId::new(host).unwrap(),
                account: account.into(),
            },
        })
        .unwrap()
}

/// Whether `eval:<name>`'s link on `host` has a user snapshot: the view's
/// condition for not saying "permissions not yet probed for this
/// principal" (`visibility.rs`). Panics if the principal has no such link.
pub fn probed(store: &Store, name: &str, host: &str) -> bool {
    let f = store
        .perm_facts(&lanternfish_scm::model::PrincipalId(format!("eval:{name}")))
        .unwrap();
    let l = f
        .links
        .iter()
        .find(|l| l.host.as_str() == host)
        .unwrap_or_else(|| panic!("eval:{name} has no link on {host}"));
    l.user_snapshot.is_some()
}
