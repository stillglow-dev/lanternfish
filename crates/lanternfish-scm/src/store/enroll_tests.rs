//! R124 slice 1: the store side of enrolled principals
//! (`docs/design/team-eval.md` §5.1, tests 1, 3, 4, 6, 7, 12, 13).

use std::path::Path;

use super::*;
use crate::caps::HostKind;
use crate::model::PrincipalId;

const DAY: i64 = 86_400_000;

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn key() -> EnrollKey {
    EnrollKey::from_bytes(&[7u8; 32]).unwrap()
}

fn other_key() -> EnrollKey {
    EnrollKey::from_bytes(&[9u8; 32]).unwrap()
}

fn open(dir: &Path) -> Store {
    let mut s = Store::open(&dir.join("state.sqlite")).unwrap();
    for h in ["gl", "gl2"] {
        s.upsert_host(
            &HostRecord {
                id: hid(h),
                base_url: format!("https://{h}.example.test"),
                caps: HostCaps::defaults(HostKind::GitLab),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
    }
    s
}

fn hosts() -> Vec<String> {
    vec!["gl".into(), "gl2".into()]
}

fn add_req(name: &str, token: &str, links: &[(&str, &str)], expires_at: i64) -> EnrollAdd {
    EnrollAdd {
        principal_id: format!("eval:{name}"),
        display: name.into(),
        kind: "user".into(),
        token_mac: key().token_mac(token),
        expires_at,
        unchecked: true,
        links: links.iter().map(|(h, a)| (hid(h), a.to_string())).collect(),
    }
}

fn add(s: &mut Store, name: &str, links: &[(&str, &str)]) -> Result<AddDone> {
    s.enroll_add(
        &add_req(name, name, links, 30 * DAY),
        &key(),
        UnixMillis(1000),
    )
}

fn refusal(r: Result<impl std::fmt::Debug>) -> EnrollRefusal {
    match r {
        Err(StoreError::Enroll(e)) => e,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Who holds (host, account) in `account_link`.
fn holder(s: &Store, h: &str, a: &str) -> Option<String> {
    s.conn
        .query_row(
            "SELECT principal_id FROM account_link WHERE host_id = ?1 AND account_id = ?2",
            params![h, a],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

fn reconcile(s: &mut Store, config: &[(&str, &str, &str)], now: i64) -> Reconciled {
    reconcile_with(s, &key(), config, now)
}

fn reconcile_with(
    s: &mut Store,
    k: &EnrollKey,
    config: &[(&str, &str, &str)],
    now: i64,
) -> Reconciled {
    let hs = hosts();
    let desired: Vec<OperatorLink> = config
        .iter()
        .map(|(p, h, a)| OperatorLink {
            principal: PrincipalId(p.to_string()),
            host: hid(h),
            account: a.to_string(),
        })
        .collect();
    s.reconcile_operator_links_with(
        &desired,
        &EnrolledDesire {
            key: Some(k),
            hosts: &hs,
        },
        UnixMillis(now),
    )
    .unwrap()
}

#[test]
fn enrolled_ids_are_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "jane", &[("gl", "17")]).unwrap();
    s.enroll_revoke("eval:jane", &key(), UnixMillis(2000))
        .unwrap();
    assert!(s.enrolled_id_reserved("eval:jane").unwrap());
    assert_eq!(
        refusal(add(&mut s, "jane", &[("gl", "18")])),
        EnrollRefusal::NameReused("eval:jane".into())
    );
    // The name rule.
    for bad in ["Jane", "-j", "", "j k", &"a".repeat(64)] {
        assert!(matches!(
            refusal(add(&mut s, bad, &[("gl", "19")])),
            EnrollRefusal::BadName(_)
        ));
    }
    assert!(valid_enrolled_id(&format!("eval:{}", "a".repeat(63))));
}

#[test]
fn add_refuses_reused_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "jane", &[("gl", "17")]).unwrap();
    assert_eq!(
        refusal(add(&mut s, "jane", &[("gl2", "17")])),
        EnrollRefusal::NameReused("eval:jane".into())
    );
}

#[test]
fn add_refuses_account_linked_in_store_but_not_in_cli_config() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    // The running sync role's config gave account 17 to `alice`.
    s.reconcile_operator_links(
        &[OperatorLink {
            principal: PrincipalId("alice".into()),
            host: hid("gl"),
            account: "17".into(),
        }],
        UnixMillis(10),
    )
    .unwrap();
    let e0 = s.acl_epoch().unwrap();
    assert!(matches!(
        refusal(add(&mut s, "jane", &[("gl", "17")])),
        EnrollRefusal::AccountLinked { by, .. } if by == "alice"
    ));
    // Nothing was written: no row, no epoch, the name stays free.
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("alice"));
    assert_eq!(s.acl_epoch().unwrap(), e0);
    assert!(!s.enrolled_id_reserved("eval:jane").unwrap());
    // Two links to one host.
    assert_eq!(
        refusal(add(&mut s, "jane", &[("gl", "1"), ("gl", "2")])),
        EnrollRefusal::TwoLinksOneHost("gl".into())
    );
    // A host the store does not know.
    assert_eq!(
        refusal(add(&mut s, "jane", &[("nope", "1")])),
        EnrollRefusal::UnknownHost("nope".into())
    );
}

#[test]
fn add_refuses_account_with_idp_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    s.assert_idp_link(
        &PrincipalId("oidc:bob".into()),
        &hid("gl"),
        "17",
        UnixMillis(10 * DAY),
        UnixMillis(5),
        UnixMillis(5),
    )
    .unwrap();
    assert!(matches!(
        refusal(add(&mut s, "jane", &[("gl", "17")])),
        EnrollRefusal::AccountLinked { by, .. } if by == "oidc:bob"
    ));
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("oidc:bob"));
}

#[test]
fn revoked_and_expired_accounts_can_be_enrolled_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "a", &[("gl", "17")]).unwrap();
    // Active: refused.
    assert!(matches!(
        refusal(add(&mut s, "b", &[("gl", "17")])),
        EnrollRefusal::AccountHeld { .. }
    ));
    // Revoked: its links are gone, the account is free.
    s.enroll_revoke("eval:a", &key(), UnixMillis(2000)).unwrap();
    assert_eq!(holder(&s, "gl", "17"), None);
    add(&mut s, "b", &[("gl", "17")]).unwrap();
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("eval:b"));
    // Expired: the stale link is taken over, with an audit row.
    s.enroll_add(
        &add_req("c", "c", &[("gl2", "5")], 1500),
        &key(),
        UnixMillis(1000),
    )
    .unwrap();
    let done = s
        .enroll_add(
            &add_req("d", "d", &[("gl2", "5")], 30 * DAY),
            &key(),
            UnixMillis(2000),
        )
        .unwrap();
    assert_eq!(done.taken_over, vec![("eval:c".into(), "gl2".into())]);
    assert_eq!(holder(&s, "gl2", "5").as_deref(), Some("eval:d"));
    assert!(
        s.enrolled_audit()
            .unwrap()
            .iter()
            .any(|a| a.action == "stale_link_takeover" && a.principal_id == "eval:c")
    );
}

#[test]
fn superseded_link_does_not_return() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("eval:x"));
    // The config gains the account: config wins, the enrolled link goes.
    let r = reconcile(&mut s, &[("alice", "gl", "17")], 3000);
    assert_eq!(r.superseded, vec![("eval:x".into(), "gl".into())]);
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("alice"));
    // The config drops it again: A is linked to nobody, in every round.
    for t in [4000, 5000, 6000] {
        let r = reconcile(&mut s, &[], t);
        assert!(r.superseded.is_empty());
        assert_eq!(holder(&s, "gl", "17"), None, "round at {t}");
    }
    assert!(
        s.enrolled_audit()
            .unwrap()
            .iter()
            .any(|a| a.action == "link_superseded")
    );
}

#[test]
fn config_collision_does_not_fail_the_round() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    add(&mut s, "y", &[("gl", "18")]).unwrap();
    // A config link on x's account and another on a free one: the round
    // completes, both config links land, y keeps its own.
    let r = reconcile(&mut s, &[("alice", "gl", "17"), ("bob", "gl", "20")], 3000);
    assert_eq!(r.superseded.len(), 1);
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("alice"));
    assert_eq!(holder(&s, "gl", "20").as_deref(), Some("bob"));
    assert_eq!(holder(&s, "gl", "18").as_deref(), Some("eval:y"));
}

#[test]
fn bad_enrolled_row_does_not_block_config_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    reconcile(&mut s, &[("alice", "gl", "1")], 2000);
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    // Tamper: x's expiry moved without the key (row_mac no longer verifies).
    s.conn
        .execute(
            "UPDATE enrolled_principal SET expires_at = expires_at + 1 WHERE principal_id = 'eval:x'",
            [],
        )
        .unwrap();
    // An enrolled link to an id without the prefix, as a store writer might.
    s.conn
        .execute_batch(
            "INSERT INTO enrolled_principal (principal_id, display, kind, token_mac, created_at,
                 expires_at, state, row_mac)
             VALUES ('mallory', 'm', 'user', zeroblob(32), 1, 9999999999999, 'active', zeroblob(32));
             INSERT INTO enrolled_link VALUES ('mallory', 'gl', '99');",
        )
        .unwrap();
    // The config revokes alice: the round completes.
    let r = reconcile(&mut s, &[], 3000);
    assert_eq!(holder(&s, "gl", "1"), None);
    assert_eq!(
        holder(&s, "gl", "17"),
        None,
        "an unsound row is not desired"
    );
    assert_eq!(holder(&s, "gl", "99"), None);
    assert!(r.enrolled_bad.iter().any(|(p, _)| p == "eval:x"));
    assert!(r.enrolled_bad.iter().any(|(p, _)| p == "mallory"));
    // A wrong key: nothing enrolled is desired, the round completes.
    add(&mut s, "z", &[("gl2", "3")]).unwrap();
    let hs = hosts();
    let r = s
        .reconcile_operator_links_with(
            &[],
            &EnrolledDesire {
                key: Some(&other_key()),
                hosts: &hs,
            },
            UnixMillis(4000),
        )
        .unwrap();
    assert!(r.enrolled_key_mismatch);
    assert_eq!(holder(&s, "gl2", "3"), None);
}

#[test]
fn enrolled_link_on_removed_host_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl2", "17")]).unwrap();
    let only_gl = vec!["gl".to_string()];
    let r = s
        .reconcile_operator_links_with(
            &[],
            &EnrolledDesire {
                key: Some(&key()),
                hosts: &only_gl,
            },
            UnixMillis(3000),
        )
        .unwrap();
    assert_eq!(holder(&s, "gl2", "17"), None);
    assert_eq!(r.enrolled_bad, vec![("eval:x".into(), Some("gl2".into()))]);
}

#[test]
fn eval_principal_links_are_exactly_enrolled_links() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    // Stray rows under eval: ids: an IdP row and an operator row the
    // store holds no enrolled link for.
    s.conn
        .execute_batch(
            "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
               VALUES ('eval:x', 'gl2', '5', 'idp', 1, 99999999999999);
             INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
               VALUES ('eval:ghost', 'gl', '6', 'operator', 1);",
        )
        .unwrap();
    reconcile(&mut s, &[], 3000);
    let rows: Vec<(String, String, String)> = {
        let mut st = s
            .conn
            .prepare(
                "SELECT principal_id, host_id, account_id FROM account_link
                 WHERE substr(principal_id, 1, 5) = 'eval:' ORDER BY 1, 2",
            )
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(rows, vec![("eval:x".into(), "gl".into(), "17".into())]);
    // Under OIDC (no key) every eval: row goes.
    s.reconcile_operator_links_with(&[], &EnrolledDesire::NONE, UnixMillis(4000))
        .unwrap();
    assert_eq!(holder(&s, "gl", "17"), None);
}

#[test]
fn concurrent_round_cannot_resurrect_a_revoked_link() {
    // A sync round and a CLI revoke on two connections, released together
    // by a barrier, many times: whatever the order, the revoked link is
    // gone afterwards and stays gone.
    for i in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let mut s = open(dir.path());
            add(&mut s, "x", &[("gl", "17")]).unwrap();
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (b1, p1) = (barrier.clone(), path.clone());
        let round = std::thread::spawn(move || {
            let mut s = Store::open(&p1).unwrap();
            b1.wait();
            reconcile(&mut s, &[], 3000 + i);
        });
        let (b2, p2) = (barrier.clone(), path.clone());
        let revoke = std::thread::spawn(move || {
            let mut s = Store::open(&p2).unwrap();
            b2.wait();
            s.enroll_revoke("eval:x", &key(), UnixMillis(3000 + i))
                .unwrap();
        });
        round.join().unwrap();
        revoke.join().unwrap();
        let mut s = Store::open(&path).unwrap();
        assert_eq!(holder(&s, "gl", "17"), None, "iteration {i}");
        reconcile(&mut s, &[], 9000);
        assert_eq!(holder(&s, "gl", "17"), None, "iteration {i}, next round");
    }
}

#[test]
fn key_rotation_suspends_in_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    let (ee, ae) = (
        s.load_enrolled(|_| false).unwrap().0.epoch,
        s.acl_epoch().unwrap(),
    );
    assert_eq!(
        s.enroll_rotate_key(&other_key(), UnixMillis(3000)).unwrap(),
        1
    );
    let (snap, _) = s.load_enrolled(|_| true).unwrap();
    assert!(snap.epoch > ee);
    assert!(s.acl_epoch().unwrap() > ae);
    assert_eq!(snap.key_id, Some(other_key().key_id()));
    let r = &snap.rows[0];
    assert_eq!(
        (r.state, r.suspended_by),
        (EnrolledState::Suspended, Some(SuspendedBy::KeyRotation))
    );
    assert_eq!(holder(&s, "gl", "17"), None);
    // The old key can no longer write.
    assert_eq!(
        refusal(add(&mut s, "y", &[("gl", "18")])),
        EnrollRefusal::KeyMismatch
    );
    // A rotate under the new key brings x back with its link.
    let done = s
        .enroll_rotate(
            "eval:x",
            &other_key(),
            other_key().token_mac("x2"),
            30 * DAY,
            false,
            UnixMillis(4000),
        )
        .unwrap();
    assert_eq!(done.kept, vec![("gl".into(), "17".into())]);
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("eval:x"));
}

#[test]
fn extend_keeps_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    let before = s.load_enrolled(|_| true).unwrap().0.rows[0].clone();
    let out = s
        .enroll_extend(
            Some("eval:x"),
            40 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(2000),
        )
        .unwrap();
    assert_eq!(out, vec![("eval:x".into(), 40 * DAY)]);
    let after = s.load_enrolled(|_| true).unwrap().0.rows[0].clone();
    assert_eq!(after.token_mac, before.token_mac);
    assert_eq!(after.created_at, before.created_at);
    assert!(after.sound(&key()));
    // Capped by trial_ends.
    let out = s
        .enroll_extend(None, 80 * DAY, 50 * DAY, true, &key(), UnixMillis(2000))
        .unwrap();
    assert_eq!(out, vec![("eval:x".into(), 50 * DAY)]);
}

#[test]
fn extend_refuses_revoked_and_suspended_and_never_changes_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "r", &[("gl", "1")]).unwrap();
    add(&mut s, "s", &[("gl", "2")]).unwrap();
    add(&mut s, "a", &[("gl", "3")]).unwrap();
    s.enroll_revoke("eval:r", &key(), UnixMillis(2000)).unwrap();
    s.conn
        .execute(
            "UPDATE enrolled_principal SET state = 'suspended', suspended_by = 'restore',
                 row_mac = zeroblob(32) WHERE principal_id = 'eval:s'",
            [],
        )
        .unwrap();
    assert_eq!(
        refusal(s.enroll_extend(
            Some("eval:r"),
            40 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(3000)
        )),
        EnrollRefusal::Revoked("eval:r".into())
    );
    assert_eq!(
        refusal(s.enroll_extend(
            Some("eval:s"),
            40 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(3000)
        )),
        EnrollRefusal::Suspended("eval:s".into())
    );
    // --all acts on the active one only, and no state moves.
    let out = s
        .enroll_extend(None, 40 * DAY, 60 * DAY, true, &key(), UnixMillis(3000))
        .unwrap();
    assert_eq!(out, vec![("eval:a".into(), 40 * DAY)]);
    let states: Vec<(String, EnrolledState)> = s
        .enrolled()
        .unwrap()
        .into_iter()
        .map(|(r, _)| (r.principal_id, r.state))
        .collect();
    assert_eq!(
        states,
        vec![
            ("eval:a".into(), EnrolledState::Active),
            ("eval:r".into(), EnrolledState::Revoked),
            ("eval:s".into(), EnrolledState::Suspended),
        ]
    );
    // An expired principal is extended back to active use.
    s.enroll_add(
        &add_req("e", "e", &[("gl2", "9")], 1500),
        &key(),
        UnixMillis(1000),
    )
    .unwrap();
    let out = s
        .enroll_extend(
            Some("eval:e"),
            40 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(5000),
        )
        .unwrap();
    assert_eq!(out, vec![("eval:e".into(), 40 * DAY)]);
}

#[test]
fn extend_capped_at_90_days_from_issue() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    let out = s
        .enroll_extend(
            Some("eval:x"),
            400 * DAY,
            400 * DAY,
            true,
            &key(),
            UnixMillis(2000),
        )
        .unwrap();
    // created_at is the add's `now` (1000).
    assert_eq!(out, vec![("eval:x".into(), 1000 + MAX_TOKEN_LIFE_MS)]);
}

/// R124 operator UX A5: an `extend` that would move a principal's expiry
/// earlier is refused (nothing written, for `--all` either) unless the
/// shortening is asked for; asked for, it shortens, and a date already
/// past ends the access.
#[test]
fn extend_refuses_a_shortening_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    add(&mut s, "y", &[("gl", "18")]).unwrap();
    s.enroll_extend(None, 40 * DAY, 60 * DAY, false, &key(), UnixMillis(2000))
        .unwrap();
    let before = s.enrolled().unwrap();
    assert_eq!(
        refusal(s.enroll_extend(
            Some("eval:x"),
            10 * DAY,
            60 * DAY,
            false,
            &key(),
            UnixMillis(3000)
        )),
        EnrollRefusal::Shortens {
            id: "eval:x".into(),
            from: 40 * DAY,
            to: 10 * DAY
        }
    );
    assert!(matches!(
        refusal(s.enroll_extend(None, 10 * DAY, 60 * DAY, false, &key(), UnixMillis(3000))),
        EnrollRefusal::Shortens { .. }
    ));
    let after = s.enrolled().unwrap();
    assert_eq!(
        before.iter().map(|(r, _)| r.expires_at).collect::<Vec<_>>(),
        after.iter().map(|(r, _)| r.expires_at).collect::<Vec<_>>(),
        "a refused shortening writes nothing"
    );
    // The same date, or a later one, is not a shortening.
    s.enroll_extend(
        Some("eval:x"),
        40 * DAY,
        60 * DAY,
        false,
        &key(),
        UnixMillis(3000),
    )
    .unwrap();
    // Asked for, it shortens; a past date ends the access.
    let out = s
        .enroll_extend(
            Some("eval:x"),
            10 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(3000),
        )
        .unwrap();
    assert_eq!(out, vec![("eval:x".into(), 10 * DAY)]);
    let out = s
        .enroll_extend(
            Some("eval:y"),
            2000,
            60 * DAY,
            true,
            &key(),
            UnixMillis(3000),
        )
        .unwrap();
    assert_eq!(out, vec![("eval:y".into(), 2000)]);
}

fn backup_of(s_path: &Path, out: &Path) {
    backup(s_path, out, UnixMillis(5000)).unwrap();
}

#[test]
fn hand_copied_backup_suspends_enrolled_principals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17")]).unwrap();
        add(&mut s, "y", &[("gl", "18")]).unwrap();
        s.enroll_revoke("eval:y", &key(), UnixMillis(2000)).unwrap();
        backup_of(&path, &bak);
    }
    // Copied over the store by hand (no `restore`, nothing carried).
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::copy(&bak, &path).unwrap();
    let s = Store::open(&path).unwrap();
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 1);
    let rows = s.enrolled().unwrap();
    let x = &rows[0].0;
    assert_eq!(
        (x.state, x.suspended_by, x.backup_at),
        (
            EnrolledState::Suspended,
            Some(SuspendedBy::Restore),
            Some(5000)
        )
    );
    assert!(
        !x.sound(&key()),
        "the reset holds no key: the MAC is zeroed"
    );
    assert_eq!(rows[1].0.state, EnrolledState::Revoked);
    assert_eq!(holder(&s, "gl", "17"), None);
    // Links are kept for `rotate`; reconcile does not bring them back.
    assert_eq!(rows[0].1, vec![("gl".into(), "17".into())]);
}

/// The `restore` subcommand's order: stage, mark, carry, open.
fn restore_like(live: &Path, bak: &Path, dir: &Path) -> Store {
    let tmp = dir.join("staged.sqlite");
    std::fs::copy(bak, &tmp).unwrap();
    mark_restore_pending(&tmp, UnixMillis(6000)).unwrap();
    carry_forward_idp_retirements(live, &tmp).unwrap();
    carry_forward_enrolled(live, &tmp, UnixMillis(6000)).unwrap();
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", live.display()));
    }
    std::fs::rename(&tmp, live).unwrap();
    Store::open(live).unwrap()
}

#[test]
fn restore_carries_tombstones_and_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "keep", &[("gl", "1")]).unwrap();
        add(&mut s, "late_revoke", &[("gl", "2")]).unwrap();
        add(&mut s, "late_rotate", &[("gl", "3")]).unwrap();
        backup_of(&path, &bak);
        // After the backup: one revoked, one rotated, one added.
        s.enroll_revoke("eval:late_revoke", &key(), UnixMillis(7000))
            .unwrap();
        s.enroll_rotate(
            "eval:late_rotate",
            &key(),
            key().token_mac("new"),
            30 * DAY,
            false,
            UnixMillis(7000),
        )
        .unwrap();
        add(&mut s, "after", &[("gl", "4")]).unwrap();
    }
    let mut s = restore_like(&path, &bak, dir.path());
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 0);
    let rows: std::collections::BTreeMap<String, EnrolledRow> = s
        .enrolled()
        .unwrap()
        .into_iter()
        .map(|(r, _)| (r.principal_id.clone(), r))
        .collect();
    assert_eq!(rows["eval:keep"].state, EnrolledState::Active);
    assert!(rows["eval:keep"].sound(&key()));
    assert_eq!(rows["eval:late_revoke"].state, EnrolledState::Revoked);
    // The rotated principal holds its new token, not the backup's.
    assert_eq!(rows["eval:late_rotate"].token_mac, key().token_mac("new"));
    assert!(!rows.contains_key("eval:after"));
    assert!(s.enrolled_id_reserved("eval:after").unwrap());
    let (snap, _) = s.load_enrolled(|_| true).unwrap();
    for t in ["late_revoke", "late_rotate"] {
        assert!(snap.tombstones.contains(&key().token_mac(t)), "{t}");
    }
    // The revoked one's link does not come back.
    reconcile(&mut s, &[], 9000);
    assert_eq!(holder(&s, "gl", "2"), None);
    assert_eq!(holder(&s, "gl", "1").as_deref(), Some("eval:keep"));
}

#[test]
fn restore_keeps_every_enrolled_id_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "early", &[("gl", "1")]).unwrap();
        backup_of(&path, &bak);
        add(&mut s, "late", &[("gl", "2")]).unwrap();
    }
    let mut s = restore_like(&path, &bak, dir.path());
    for id in ["early", "late"] {
        assert_eq!(
            refusal(add(&mut s, id, &[("gl2", "9")])),
            EnrollRefusal::NameReused(format!("eval:{id}"))
        );
    }
}

#[test]
fn restore_with_a_rotated_key_suspends_everyone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "1")]).unwrap();
        backup_of(&path, &bak);
        s.enroll_rotate_key(&other_key(), UnixMillis(7000)).unwrap();
    }
    let s = restore_like(&path, &bak, dir.path());
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 1);
    assert_eq!(s.enrollment_key_id().unwrap(), Some(other_key().key_id()));
}

#[test]
fn enrolled_migration_is_the_declared_version() {
    assert!(
        schema::MIGRATIONS[ENROLLED_VERSION as usize - 1]
            .contains("CREATE TABLE enrolled_principal")
    );
}

// ---- review of slice 1 (r124-slice1-review.md) ---------------------------

/// The links `enrolled_link` holds for `id`.
fn enrolled_links(s: &Store, id: &str) -> Vec<(String, String)> {
    s.enrolled()
        .unwrap()
        .into_iter()
        .find(|(r, _)| r.principal_id == id)
        .map(|(_, l)| l)
        .unwrap_or_default()
}

/// M-1: a link the live store superseded does not come back with a
/// carried-forward restore of an older backup.
#[test]
fn restore_does_not_bring_back_a_superseded_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17"), ("gl2", "5")]).unwrap();
        backup_of(&path, &bak);
        // The config claims gl 17 (x's link superseded), then lets it go.
        reconcile(&mut s, &[("bob", "gl", "17")], 3000);
        reconcile(&mut s, &[], 4000);
        assert_eq!(holder(&s, "gl", "17"), None);
    }
    let mut s = restore_like(&path, &bak, dir.path());
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 0);
    reconcile(&mut s, &[], 9000);
    assert_eq!(
        holder(&s, "gl", "17"),
        None,
        "the superseded link came back"
    );
    // x itself was carried (active, same token), with the link it kept.
    assert_eq!(holder(&s, "gl2", "5").as_deref(), Some("eval:x"));
    assert_eq!(
        enrolled_links(&s, "eval:x"),
        vec![("gl2".into(), "5".into())]
    );
}

/// M-2, the `extend --all` route: a link the config claimed while its
/// principal was expired is superseded then, and `extend` does not bring
/// it back.
#[test]
fn supersession_applies_while_expired_and_extend_does_not_bring_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    // x expires at 30 days; the config claims the account at 31.
    let r = reconcile(&mut s, &[("bob", "gl", "17")], 31 * DAY);
    assert_eq!(r.superseded, vec![("eval:x".into(), "gl".into())]);
    assert!(enrolled_links(&s, "eval:x").is_empty());
    reconcile(&mut s, &[], 32 * DAY);
    // The documented trial extension makes x live again.
    let out = s
        .enroll_extend(None, 60 * DAY, 60 * DAY, true, &key(), UnixMillis(32 * DAY))
        .unwrap();
    assert_eq!(out, vec![("eval:x".into(), 60 * DAY)]);
    reconcile(&mut s, &[], 33 * DAY);
    assert_eq!(holder(&s, "gl", "17"), None, "the claimed link came back");
}

/// M-2, the key-rotation route: a link the config claimed while its
/// principal was suspended is superseded then, and `rotate` does not
/// bring it back.
#[test]
fn supersession_applies_while_suspended_and_rotate_does_not_bring_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    s.enroll_rotate_key(&other_key(), UnixMillis(2000)).unwrap();
    let r = reconcile_with(&mut s, &other_key(), &[("bob", "gl", "17")], 3000);
    assert_eq!(r.superseded, vec![("eval:x".into(), "gl".into())]);
    reconcile_with(&mut s, &other_key(), &[], 4000);
    s.enroll_rotate(
        "eval:x",
        &other_key(),
        other_key().token_mac("new"),
        30 * DAY,
        false,
        UnixMillis(5000),
    )
    .unwrap();
    reconcile_with(&mut s, &other_key(), &[], 6000);
    assert_eq!(holder(&s, "gl", "17"), None, "the claimed link came back");
}

/// L-1: a restore keeps a live row whose expiry moved (shortened after a
/// suspected leak), not the backup's longer one.
#[test]
fn restore_carries_a_shortened_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17")]).unwrap();
        backup_of(&path, &bak);
        s.enroll_extend(
            Some("eval:x"),
            10 * DAY,
            60 * DAY,
            true,
            &key(),
            UnixMillis(6000),
        )
        .unwrap();
    }
    let s = restore_like(&path, &bak, dir.path());
    let rows = s.enrolled().unwrap();
    assert_eq!(rows[0].0.expires_at, 10 * DAY);
    assert!(rows[0].0.sound(&key()));
}

/// L-2: a principal in the backup but missing from the live store (which
/// was itself restored from an older backup) is suspended, not carried.
#[test]
fn restore_suspends_principals_missing_from_the_live_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let old = dir.path().join("old.sqlite");
    let new = dir.path().join("new.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17")]).unwrap();
        backup_of(&path, &old);
        add(&mut s, "y", &[("gl", "18")]).unwrap();
        backup_of(&path, &new);
    }
    drop(restore_like(&path, &old, dir.path()));
    let mut s = restore_like(&path, &new, dir.path());
    let rows: std::collections::BTreeMap<String, EnrolledRow> = s
        .enrolled()
        .unwrap()
        .into_iter()
        .map(|(r, _)| (r.principal_id.clone(), r))
        .collect();
    assert_eq!(rows["eval:x"].state, EnrolledState::Active);
    assert_eq!(
        (rows["eval:y"].state, rows["eval:y"].suspended_by),
        (EnrolledState::Suspended, Some(SuspendedBy::Restore))
    );
    assert!(!rows["eval:y"].sound(&key()));
    // Audited at the restore's time (R2-L2), not the backup's.
    let a = s
        .enrolled_audit()
        .unwrap()
        .into_iter()
        .find(|a| a.action == "suspended_restore" && a.principal_id == "eval:y")
        .expect("audit row");
    assert_eq!(a.at, 6000);
    reconcile(&mut s, &[], 9000);
    assert_eq!(holder(&s, "gl", "18"), None);
    assert_eq!(holder(&s, "gl", "17").as_deref(), Some("eval:x"));
}

/// L-3: a staged copy that already says `restore_carried` (tampered, or
/// a left-over staging file) does not skip the suspension.
#[test]
fn staging_clears_a_carried_flag_the_backup_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17")]).unwrap();
        backup_of(&path, &bak);
    }
    rusqlite::Connection::open(&bak)
        .unwrap()
        .execute("UPDATE enroll_meta SET restore_carried = 1", [])
        .unwrap();
    // Staged and marked, but nothing carried (no live store to carry from).
    let tmp = dir.path().join("staged.sqlite");
    std::fs::copy(&bak, &tmp).unwrap();
    mark_restore_pending(&tmp, UnixMillis(6000)).unwrap();
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::rename(&tmp, &path).unwrap();
    let s = Store::open(&path).unwrap();
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 1);
}

/// L-4: a revoked principal relabelled `suspended (key rotation)` by a
/// store writer is not brought back by `rotate`.
#[test]
fn rotate_refuses_a_revoked_principal_relabelled_suspended() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "x", &[("gl", "17")]).unwrap();
    s.enroll_revoke("eval:x", &key(), UnixMillis(2000)).unwrap();
    s.conn
        .execute(
            "UPDATE enrolled_principal SET state = 'suspended', suspended_by = 'key_rotation'
             WHERE principal_id = 'eval:x'",
            [],
        )
        .unwrap();
    assert_eq!(
        refusal(s.enroll_rotate(
            "eval:x",
            &key(),
            key().token_mac("new"),
            30 * DAY,
            false,
            UnixMillis(3000),
        )),
        EnrollRefusal::Revoked("eval:x".into())
    );
}

/// L-5: the store caps `add` and `rotate` at 90 days from issue, whatever
/// the caller asks.
#[test]
fn add_and_rotate_capped_at_90_days_from_issue() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    s.enroll_add(
        &add_req("x", "x", &[("gl", "17")], 400 * DAY),
        &key(),
        UnixMillis(1000),
    )
    .unwrap();
    assert_eq!(
        s.enrolled().unwrap()[0].0.expires_at,
        1000 + MAX_TOKEN_LIFE_MS
    );
    s.enroll_rotate(
        "eval:x",
        &key(),
        key().token_mac("new"),
        400 * DAY,
        false,
        UnixMillis(5000),
    )
    .unwrap();
    let r = &s.enrolled().unwrap()[0].0;
    assert_eq!(r.expires_at, r.created_at + MAX_TOKEN_LIFE_MS);
    assert!(r.sound(&key()));
}

/// L-6: no `Debug` prints a token MAC.
#[test]
fn debug_never_prints_a_mac() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    let req = add_req("x", "x", &[("gl", "17")], 30 * DAY);
    let mac = req.token_mac;
    let shown = |v: &[u8; 32]| format!("{v:?}");
    assert!(!format!("{req:?}").contains(&shown(&mac)));
    s.enroll_add(&req, &key(), UnixMillis(1000)).unwrap();
    s.enroll_revoke("eval:x", &key(), UnixMillis(2000)).unwrap();
    let (snap, _) = s.load_enrolled(|_| true).unwrap();
    assert!(snap.tombstones.contains(&mac));
    let dbg = format!("{snap:?}");
    assert!(!dbg.contains(&shown(&mac)), "{dbg}");
    assert!(!dbg.contains(&shown(&key().key_id())), "{dbg}");
}

/// R2-L1: with the key rotated since the backup (nothing carried), a link
/// the config claimed and released after the backup still does not come
/// back when the member is rotated back in.
#[test]
fn restore_with_a_rotated_key_does_not_bring_back_a_released_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let bak = dir.path().join("b.sqlite");
    {
        let mut s = open(dir.path());
        add(&mut s, "x", &[("gl", "17"), ("gl2", "5")]).unwrap();
        backup_of(&path, &bak);
        reconcile(&mut s, &[("bob", "gl", "17")], 3000);
        reconcile(&mut s, &[], 4000);
        s.enroll_rotate_key(&other_key(), UnixMillis(4500)).unwrap();
    }
    let mut s = restore_like(&path, &bak, dir.path());
    assert_eq!(s.reset_on_open().unwrap().enrolled_suspended, 1);
    s.enroll_rotate(
        "eval:x",
        &other_key(),
        other_key().token_mac("new"),
        30 * DAY,
        true,
        UnixMillis(7000),
    )
    .unwrap();
    reconcile_with(&mut s, &other_key(), &[], 8000);
    assert_eq!(holder(&s, "gl", "17"), None, "the released link came back");
    assert_eq!(holder(&s, "gl2", "5").as_deref(), Some("eval:x"));
}

/// R124 B1: the accounts a user round covers (`linked_accounts`) include
/// an active enrolled link, and drop it the moment its principal expires
/// or is revoked, before any reconcile has deleted its `account_link` row,
/// so no user round probes it in between. Config links are unaffected.
#[test]
fn user_round_accounts_follow_enrolled_state_between_reconciles() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    add(&mut s, "a", &[("gl", "1")]).unwrap();
    s.enroll_add(
        &add_req("b", "b", &[("gl", "2")], 60 * DAY),
        &key(),
        UnixMillis(1000),
    )
    .unwrap();
    reconcile(&mut s, &[("cfg", "gl", "3")], 2000);
    let accounts = |s: &Store, now: i64| s.linked_accounts(&hid("gl"), UnixMillis(now)).unwrap();
    assert_eq!(accounts(&s, 2000), ["1", "2", "3"]);
    // a's expiry passes; no reconcile has run since.
    let expiry = 30 * DAY;
    assert_eq!(holder(&s, "gl", "1").as_deref(), Some("eval:a"));
    assert_eq!(accounts(&s, expiry), ["2", "3"]);
    assert_eq!(accounts(&s, expiry - 1), ["1", "2", "3"]);
    // A row marked revoked whose link row is still there (a concurrent
    // round, or a hand edit): not probed either.
    s.conn
        .execute(
            "UPDATE enrolled_principal SET state = 'revoked' WHERE principal_id = 'eval:b'",
            [],
        )
        .unwrap();
    assert_eq!(holder(&s, "gl", "2").as_deref(), Some("eval:b"));
    assert_eq!(accounts(&s, 3000), ["1", "3"]);
}
