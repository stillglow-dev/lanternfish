use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::caps::HostKind;
use crate::guard::{GuardConfig, SweepObservation, assess};
use crate::model::{Grant, Granularity, HostAccount, IdentityId, Subject};

fn oid(c: char) -> Oid {
    Oid::new(std::iter::repeat_n(c, 40).collect::<String>()).unwrap()
}
fn tip(name: &str, c: char) -> RefTip {
    RefTip::new(name, oid(c), None).unwrap()
}
fn host_id() -> HostId {
    HostId::new("h1").unwrap()
}
fn key(n: &str) -> RepoKey {
    RepoKey::new(host_id(), HostRepoId::new(n).unwrap())
}
fn meta(n: &str) -> RepoMeta {
    RepoMeta {
        key: key(n),
        repo_id: format!("h1/{n}"),
        clone_url: format!("https://git.example.test/{n}.git"),
        default_branch: Some("refs/heads/main".into()),
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    }
}

fn open_with_host(dir: &Path, kind: HostKind) -> Store {
    let mut s = Store::open(&default_path(dir)).unwrap();
    s.upsert_host(
        &HostRecord {
            id: host_id(),
            base_url: "https://git.example.test".into(),
            caps: HostCaps::defaults(kind),
            guard_mode: GuardMode::FailClosed,
        },
        UnixMillis(1),
    )
    .unwrap();
    s
}

fn batch(updates: Vec<TipUpdate>) -> RefBatch {
    RefBatch {
        cause: ChangeCause::Poll,
        observed_at: UnixMillis(10),
        mirror: PathBuf::from("/m"),
        updates,
    }
}
fn set(name: &str, old: Option<RefTip>, new: Option<RefTip>) -> TipUpdate {
    TipUpdate {
        name: name.into(),
        expected_old: old,
        new,
        reason: None,
    }
}

fn ok_assessment() -> Assessment {
    assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    )
}

#[test]
fn open_sets_wal_full_and_migrates_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let p = default_path(dir.path());
    assert!(p.ends_with("scm/state.sqlite"));
    {
        let s = Store::open(&p).unwrap();
        assert_eq!(s.schema_version().unwrap(), CURRENT_VERSION);
        let mode: String = s
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let sync: i64 = s
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "FULL");
        let fk: i64 = s
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        assert_eq!(s.acl_epoch().unwrap(), 0);
    }
    let s = Store::open(&p).unwrap();
    assert_eq!(s.schema_version().unwrap(), CURRENT_VERSION);
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = default_path(dir.path());
    {
        let s = Store::open(&p).unwrap();
        s.conn
            .execute(
                "UPDATE schema_version SET version = ?1",
                params![CURRENT_VERSION + 1],
            )
            .unwrap();
    }
    let err = Store::open(&p).unwrap_err();
    assert!(matches!(err, StoreError::NewerSchema { .. }), "{err:?}");
    // R55: a rollback meets this text first, so it is fixed and names the
    // remedy.
    assert_eq!(
        err.to_string(),
        format!(
            "database schema version {} is newer than supported {}: the store was written \
             by a newer lanternfish release; run that release again, or restore a backup \
             taken by this release (`lanternfish-daemon restore`), or start with an empty \
             data_dir",
            CURRENT_VERSION + 1,
            CURRENT_VERSION
        )
    );
    // The serve role's read-only open refuses it the same way.
    assert!(matches!(
        Store::open_read_only(&p),
        Err(StoreError::NewerSchema { .. })
    ));
    // `backup` gets advice that fits a backup: the writing release.
    let err = backup(&p, &dir.path().join("b.sqlite"), UnixMillis(1)).unwrap_err();
    assert!(
        matches!(err, StoreError::NewerBackupSource { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("release that wrote it"), "{err}");
    assert!(!err.to_string().contains("restore"), "{err}");
}

/// A read-only open of a store the writable open has not migrated yet is
/// refused as older, not "newer" (R55).
#[test]
fn older_schema_is_refused_by_a_read_only_open() {
    let dir = tempfile::tempdir().unwrap();
    let p = default_path(dir.path());
    {
        let s = Store::open(&p).unwrap();
        s.conn
            .execute(
                "UPDATE schema_version SET version = ?1",
                params![CURRENT_VERSION - 1],
            )
            .unwrap();
    }
    let err = Store::open_read_only(&p).unwrap_err();
    assert!(matches!(err, StoreError::OlderSchema { .. }), "{err:?}");
    assert!(err.to_string().contains("is older than supported"), "{err}");
    assert!(err.to_string().contains("migrates the store"), "{err}");
    // `backup` never suggests migrating the copy it was asked for.
    let out = dir.path().join("b.sqlite");
    let err = backup(&p, &out, UnixMillis(1)).unwrap_err();
    assert!(
        matches!(err, StoreError::OlderBackupSource { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("release that wrote it"), "{err}");
    assert!(!err.to_string().contains("migrate"), "{err}");
}

#[test]
fn new_repo_is_pending_and_changes_emit_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    let r = s.upsert_repo(&meta("1"), UnixMillis(5)).unwrap();
    assert!(r.discovered);
    let rec = s.repo(&key("1")).unwrap().unwrap();
    assert_eq!(rec.perm_state, PermState::Pending, "S1: default-deny");
    assert_eq!(rec.state, RepoState::Active);

    let mut m = meta("1");
    m.repo_id = "h1/renamed".into();
    m.visibility = Visibility::Public;
    m.archived = true;
    m.default_branch = Some("refs/heads/trunk".into());
    let r = s.upsert_repo(&m, UnixMillis(6)).unwrap();
    assert!(!r.discovered);
    assert_eq!(r.events.len(), 4);
    assert_eq!(
        s.acl_epoch().unwrap(),
        1,
        "visibility change bumps the epoch"
    );
    // Same meta again: no events.
    assert!(s.upsert_repo(&m, UnixMillis(7)).unwrap().events.is_empty());
    // A public listing is not a permission source (S1).
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending
    );

    let mut other = meta("x");
    other.key = RepoKey::new(
        HostId::new("nohost").unwrap(),
        HostRepoId::new("x").unwrap(),
    );
    assert!(matches!(
        s.upsert_repo(&other, UnixMillis(1)),
        Err(StoreError::UnknownHost(_))
    ));
}

#[test]
fn tips_move_only_with_outbox_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let m = "refs/heads/main";
    let c = s
        .commit_ref_changes(
            &k,
            &batch(vec![
                set(m, None, Some(tip(m, 'a'))),
                set("refs/tags/v1", None, Some(tip("refs/tags/v1", 'b'))),
            ]),
        )
        .unwrap();
    assert_eq!(c.len(), 2);
    assert_eq!(s.ref_tips(&k).unwrap().len(), 2);
    // No-op update emits nothing.
    assert!(
        s.commit_ref_changes(
            &k,
            &batch(vec![set(m, Some(tip(m, 'a')), Some(tip(m, 'a')))])
        )
        .unwrap()
        .is_empty()
    );
    // Stale expected_old fails the whole batch and changes nothing.
    let before = s.outbox_backlog().unwrap();
    let err = s
        .commit_ref_changes(
            &k,
            &batch(vec![
                set("refs/heads/new", None, Some(tip("refs/heads/new", 'c'))),
                set(m, Some(tip(m, 'e')), Some(tip(m, 'd'))),
            ]),
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::TipConflict));
    assert_eq!(s.outbox_backlog().unwrap(), before);
    assert!(!s.ref_tips(&k).unwrap().contains_key("refs/heads/new"));
    // Invalid batches.
    assert!(
        s.commit_ref_changes(
            &k,
            &batch(vec![
                set(m, Some(tip(m, 'a')), None),
                set(m, Some(tip(m, 'a')), None)
            ])
        )
        .is_err()
    );
    assert!(
        s.commit_ref_changes(
            &k,
            &batch(vec![set(
                "refs/heads/x",
                None,
                Some(tip("refs/heads/y", 'a'))
            )])
        )
        .is_err()
    );
    assert!(matches!(
        s.commit_ref_changes(&key("nope"), &batch(vec![])),
        Err(StoreError::UnknownRepo(_))
    ));
}

/// `index_view` (design `e2e.md` §3.3, E1): every repo, with or without
/// tips, ordered by key, each with exactly its own tips.
#[test]
fn index_view_reads_repos_and_tips_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    for n in ["2", "1", "3"] {
        s.upsert_repo(&meta(n), UnixMillis(1)).unwrap();
    }
    let m = "refs/heads/main";
    s.commit_ref_changes(&key("1"), &batch(vec![set(m, None, Some(tip(m, 'a')))]))
        .unwrap();
    s.commit_ref_changes(
        &key("3"),
        &batch(vec![
            set(m, None, Some(tip(m, 'b'))),
            set("refs/tags/v1", None, Some(tip("refs/tags/v1", 'c'))),
        ]),
    )
    .unwrap();
    let v = s.index_view().unwrap();
    let keys: Vec<String> = v.iter().map(|(r, _)| r.key.encode()).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    assert_eq!(v.len(), 3);
    let by: BTreeMap<String, &BTreeMap<String, RefTip>> =
        v.iter().map(|(r, t)| (r.key.encode(), t)).collect();
    assert_eq!(by[&key("1").encode()].len(), 1);
    assert!(by[&key("2").encode()].is_empty());
    assert_eq!(by[&key("3").encode()].len(), 2);
    assert_eq!(by[&key("3").encode()][m], tip(m, 'b'));
}

/// OD-20, store half (ported from `lane/web-ui-followup`): a plain branch
/// move clears every `t:` tag class of the repo, not only the moved
/// ref's, so the tag is visible to nobody until the structure is derived
/// again; a targeted checked apply against the new tips restores it. The
/// daemon half is `engine::moved_refs`, which now asks for that re-derive
/// after any branch or tag move (before: creations only).
#[test]
fn a_branch_move_clears_tag_classes_until_rederived() {
    use crate::model::AclMode;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let (m, t) = ("refs/heads/main", "refs/tags/v1");
    s.commit_ref_changes(
        &k,
        &batch(vec![
            set(m, None, Some(tip(m, 'a'))),
            set(t, None, Some(tip(t, 'a'))),
        ]),
    )
    .unwrap();
    let assign = BTreeMap::from([
        (m.to_string(), "b:main".to_string()),
        (t.to_string(), format!("{REF_CLASS_TAG_PREFIX}main")),
    ]);
    s.apply_ref_classes(&k, AclMode::Classes, &assign, UnixMillis(2), UnixMillis(2))
        .unwrap();
    assert_eq!(s.ref_classes(&k).unwrap().len(), 2);
    // Move main only: the tag's reachability class goes with it.
    s.commit_ref_changes(
        &k,
        &batch(vec![set(m, Some(tip(m, 'a')), Some(tip(m, 'b')))]),
    )
    .unwrap();
    assert_eq!(s.ref_class(&k, t).unwrap(), None, "tag class cleared");
    assert_eq!(s.ref_class(&k, m).unwrap().as_deref(), Some("b:main"));
    // The targeted re-derive against the new tips restores it.
    let requires = BTreeMap::from([(t.to_string(), vec![tip(t, 'a'), tip(m, 'b')])]);
    s.apply_ref_classes_checked(
        &k,
        AclMode::Classes,
        &assign,
        &requires,
        UnixMillis(3),
        UnixMillis(3),
    )
    .unwrap();
    assert_eq!(
        s.ref_class(&k, t).unwrap(),
        Some(format!("{REF_CLASS_TAG_PREFIX}main"))
    );
}

/// R77: a `last_error` an older version wrote with git's stderr or a
/// ref name, or any shape this version does not write, is read as the
/// fixed withheld text (the startup events print
/// it); a current fixed detail reads back as written.
#[test]
fn legacy_git_errors_are_withheld_on_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    let row = |n: &str, e: &str| ScheduleRow {
        repo: key(n),
        tier: crate::cost::Tier::WarmCold,
        next_due: UnixMillis(900),
        interval_s: 120.0,
        lambda: 0.0,
        last_poll_at: None,
        last_change_at: None,
        hinted_at: None,
        consecutive_failures: 1,
        last_error: Some(e.into()),
        hook_trusted: false,
        confirmed_at: None,
    };
    let now = "transient: git fetch failed (exit 128): a requested ref is not on the remote";
    let cases = [
        (
            "transient: git fetch failed: (exit status: 128) fatal: couldn't find remote ref refs/heads/hidden",
            WITHHELD_ERROR,
        ),
        (
            "transient: ls-remote failed (exit status: 128): remote: secret-project is archived",
            WITHHELD_ERROR,
        ),
        (
            "stored tip for refs/heads/hidden does not match the expected old tip; diff is stale",
            WITHHELD_ERROR,
        ),
        (
            "transient: mirror has a fresh lock file /m/refs/heads/hidden.lock",
            WITHHELD_ERROR,
        ),
        (
            "policy: advertisement lists x more than once",
            WITHHELD_ERROR,
        ),
        (now, now),
        (
            "transient: mirror has a fresh lock file",
            "transient: mirror has a fresh lock file",
        ),
        // R77 review LOW 5: an allowlist, so main's name-bearing store
        // shapes without `refs/`, and any shape this version does not
        // write, are withheld.
        (
            "invalid ref update: tip name main under update main",
            WITHHELD_ERROR,
        ),
        (
            "invalid ref update: duplicate ref main in batch",
            WITHHELD_ERROR,
        ),
        ("invalid ref update: class id for main", WITHHELD_ERROR),
        // Unprefixed text (the store's SQLite errors) only when clean.
        ("an unknown shape naming \"main\"", WITHHELD_ERROR),
        ("transient: git something else: hidden", WITHHELD_ERROR),
        (
            "invalid ref update: drop reason on a non-delete",
            "invalid ref update: drop reason on a non-delete",
        ),
        (
            "a stored tip does not match the expected old tip; diff is stale",
            "a stored tip does not match the expected old tip; diff is stale",
        ),
        (
            "transient: GET /repos/o/r: 502 bad gateway",
            "transient: GET /repos/o/r: 502 bad gateway",
        ),
        (
            "transient: git fetch killed: no object data for 30s",
            "transient: git fetch killed: no object data for 30s",
        ),
    ];
    for (i, (stored, _)) in cases.iter().enumerate() {
        let n = i.to_string();
        s.upsert_repo(&meta(&n), UnixMillis(5)).unwrap();
        s.put_schedule(&row(&n, stored)).unwrap();
    }
    let rows = s.schedule_rows().unwrap();
    for (i, (_, want)) in cases.iter().enumerate() {
        let r = rows.iter().find(|r| r.repo == key(&i.to_string())).unwrap();
        assert_eq!(r.last_error.as_deref(), Some(*want), "case {i}");
    }
}

/// R77 review MEDIUM A: every error this version can store as
/// `schedule.last_error` (through `driver::run_one`, which stores a
/// `HostError`'s Display and any other `ReconcileError`'s) reads back as
/// written, built from real values, never typed. The matches below have
/// no wildcard: a new variant fails to compile until it has a sample
/// here, so it cannot be withheld silently. Only the model errors that
/// echo a value in quotes are withheld (they are not written on the
/// reconcile path with a name today; withholding them fails closed).
#[test]
fn every_current_error_reads_back_as_written() {
    use crate::cost::{CostError, Tier};
    use crate::error::{BucketId, HostError, ResourceRef};
    use crate::model::{HostAccount, HostId, IdentityId, ModelError};
    use crate::policy::EvalError;
    use crate::reconcile::ReconcileError;

    fn host_kind(e: &HostError) -> &'static str {
        match e {
            HostError::CredentialFailure { .. } => "credential",
            HostError::PrincipalRevoked { .. } => "principal",
            HostError::ResourceGone { .. } => "gone",
            HostError::PlatformRetired { .. } => "retired",
            HostError::Throttled { .. } => "throttled",
            HostError::Transient { .. } => "transient",
            HostError::Protocol { .. } => "protocol",
            HostError::PermsUnreadable { .. } => "unreadable",
            HostError::ObjectCheck { .. } => "object",
        }
    }
    fn store_kind(e: &StoreError) -> &'static str {
        match e {
            StoreError::NewerSchema { .. } => "newer",
            StoreError::OlderSchema { .. } => "older",
            StoreError::OlderBackupSource { .. } => "older_backup",
            StoreError::NewerBackupSource { .. } => "newer_backup",
            StoreError::NotWal(_) => "not_wal",
            StoreError::UnknownHost(_) => "unknown_host",
            StoreError::UnknownRepo(_) => "unknown_repo",
            StoreError::TipConflict => "tip_conflict",
            StoreError::InvalidUpdate(_) => "invalid_update",
            StoreError::SuspectSweep => "suspect_sweep",
            StoreError::GrantOutOfScope(_) => "out_of_scope",
            StoreError::Corrupt(_) => "corrupt",
            StoreError::RestorePending => "restore_pending",
            StoreError::ForeignWal(_) => "foreign_wal",
            StoreError::Model(_) => "model",
            StoreError::Sql(_) => "sql",
            StoreError::Json(_) => "json",
            StoreError::Enroll(_) => "enroll",
        }
    }
    fn reconcile_kind(e: &ReconcileError) -> &'static str {
        match e {
            ReconcileError::Host(_) => "host",
            ReconcileError::Store(_) => "store",
            ReconcileError::Policy(EvalError::DuplicateRef) => "policy",
            ReconcileError::Cost(c) => match c {
                CostError::BadShare(_) => "cost_share",
                CostError::SharesOverOne(_) => "cost_sum",
                CostError::UnknownBucket(_) => "cost_unknown",
                CostError::BadBucket(_) => "cost_bucket",
                CostError::BadCost { .. } => "cost_amount",
            },
            ReconcileError::UnknownRepo(_) => "r_unknown_repo",
            ReconcileError::WrongHost { .. } => "wrong_host",
        }
    }

    let h = HostId::new("bbc").unwrap();
    let repo = ResourceRef::Repo { repo: key("1") };
    let host_errors = vec![
        HostError::CredentialFailure {
            identity: IdentityId("sync".into()),
            detail: "401 on /2.0/repositories/ws/r".into(),
        },
        HostError::PrincipalRevoked {
            principal: HostAccount {
                host: h.clone(),
                account: "a1".into(),
            },
            resource: repo.clone(),
        },
        HostError::ResourceGone {
            resource: repo.clone(),
            confirmed: false,
        },
        HostError::PlatformRetired {
            endpoint: "/2.0/x".into(),
            code: Some("gone".into()),
        },
        HostError::Throttled {
            retry_after: Some(std::time::Duration::from_secs(5)),
            bucket: BucketId("git".into()),
        },
        crate::gitx::git_failure(
            "git fetch",
            "exit 128",
            "fatal: couldn't find remote ref refs/heads/hidden",
        ),
        HostError::Transient {
            detail: "git fetch killed: no object data for 30s".into(),
        },
        HostError::Transient {
            detail: format!("git fetch could not run: {}", std::io::ErrorKind::NotFound),
        },
        HostError::Transient {
            detail: format!(
                "reading ls-remote: {}",
                std::io::Error::from(std::io::ErrorKind::BrokenPipe)
            ),
        },
        HostError::Transient {
            detail: format!(
                "git stdin: {}",
                std::io::Error::from(std::io::ErrorKind::BrokenPipe)
            ),
        },
        HostError::Transient {
            detail: "mirror has a fresh lock file".into(),
        },
        HostError::Transient {
            detail: "GET /2.0/repositories/ws/r: 503 \"upstream busy\"".into(),
        },
        HostError::Protocol {
            detail: "a ref was advertised twice".into(),
        },
        HostError::PermsUnreadable { resource: repo },
        HostError::ObjectCheck {
            msg_id: "hasDotgit".into(),
            object: "a".repeat(40),
        },
    ];
    let sql = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some("database is locked".into()),
    );
    let json = serde_json::from_str::<u8>("x").unwrap_err();
    // (error, reads back as written)
    let store_errors: Vec<(StoreError, bool)> = vec![
        (
            StoreError::NewerSchema {
                found: 9,
                supported: 8,
            },
            true,
        ),
        (
            StoreError::OlderSchema {
                found: 7,
                supported: 8,
            },
            true,
        ),
        (
            StoreError::OlderBackupSource {
                found: 7,
                supported: 8,
            },
            true,
        ),
        (
            StoreError::NewerBackupSource {
                found: 9,
                supported: 8,
            },
            true,
        ),
        (StoreError::NotWal("delete".into()), true),
        (StoreError::UnknownHost("bbc".into()), true),
        (StoreError::UnknownRepo(key("1").encode()), true),
        (StoreError::TipConflict, true),
        (
            StoreError::InvalidUpdate("drop reason on a non-delete".into()),
            true,
        ),
        (StoreError::SuspectSweep, true),
        (StoreError::GrantOutOfScope("repo|bbc:ws/r".into()), true),
        (StoreError::Corrupt("drop reason \"x\"".into()), true),
        (StoreError::RestorePending, true),
        // Its text holds backticks; it is raised at open, not by a
        // reconcile, so it is withheld (fail closed).
        (
            StoreError::ForeignWal("/d/s.db is a `backup` copy".into()),
            false,
        ),
        (StoreError::Model(ModelError::Time), true),
        (StoreError::Model(ModelError::Oid("zz".into())), false),
        (StoreError::Sql(sql), true),
        (StoreError::Json(json), true),
    ];
    let other: Vec<ReconcileError> = vec![
        ReconcileError::Policy(EvalError::DuplicateRef),
        ReconcileError::Cost(CostError::BadShare(Tier::WarmCold)),
        ReconcileError::Cost(CostError::SharesOverOne(1.5)),
        ReconcileError::Cost(CostError::UnknownBucket(BucketId("git".into()))),
        ReconcileError::Cost(CostError::BadBucket(BucketId("git".into()))),
        ReconcileError::Cost(CostError::BadCost {
            bucket: BucketId("git".into()),
            amount: -1.0,
        }),
        ReconcileError::UnknownRepo(key("1").encode()),
        ReconcileError::WrongHost {
            repo: key("1").encode(),
            host: "other".into(),
        },
    ];

    let mut seen = std::collections::BTreeSet::new();
    let mut cases: Vec<(String, bool)> = Vec::new();
    for e in host_errors {
        seen.insert(host_kind(&e));
        // `driver::run_one` stores a host error's own Display.
        cases.push((e.to_string(), true));
        seen.insert(reconcile_kind(&ReconcileError::Host(e)));
    }
    for (e, ok) in store_errors {
        seen.insert(store_kind(&e));
        let r = ReconcileError::Store(e);
        seen.insert(reconcile_kind(&r));
        cases.push((r.to_string(), ok));
    }
    for r in other {
        seen.insert(reconcile_kind(&r));
        cases.push((r.to_string(), true));
    }
    // Every arm above has a sample: 9 host, 17 store, 2 + 1 + 5 + 2
    // reconcile kinds.
    assert_eq!(seen.len(), 9 + 17 + 10, "{seen:?}");

    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    for (i, (text, _)) in cases.iter().enumerate() {
        let n = format!("e{i}");
        s.upsert_repo(&meta(&n), UnixMillis(5)).unwrap();
        s.put_schedule(&ScheduleRow {
            repo: key(&n),
            tier: crate::cost::Tier::WarmCold,
            next_due: UnixMillis(900),
            interval_s: 120.0,
            lambda: 0.0,
            last_poll_at: None,
            last_change_at: None,
            hinted_at: None,
            consecutive_failures: 1,
            last_error: Some(text.clone()),
            hook_trusted: false,
            confirmed_at: None,
        })
        .unwrap();
    }
    let rows = s.schedule_rows().unwrap();
    for (i, (text, ok)) in cases.iter().enumerate() {
        let r = rows
            .iter()
            .find(|r| r.repo == key(&format!("e{i}")))
            .unwrap();
        let want = if *ok { text.as_str() } else { WITHHELD_ERROR };
        assert_eq!(r.last_error.as_deref(), Some(want), "{text}");
    }
}

/// R77 review MEDIUM A, the deployment case: a REST host's sync token expires;
/// the repository check gets a 401 and `CredentialFailure` is stored. At
/// the next start the repository is not retried (its backoff), and
/// `startup_unserved` prints the stored row's `last_error` as read here
/// (`run.rs` `report_startup`): it must name the credential failure, not
/// read as written by an older version.
#[test]
fn an_expired_token_reads_back_for_the_startup_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(5)).unwrap();
    let e = crate::reconcile::ReconcileError::Host(crate::error::HostError::CredentialFailure {
        identity: crate::model::IdentityId("sync".into()),
        detail: "401 Unauthorized".into(),
    });
    let text = match &e {
        crate::reconcile::ReconcileError::Host(h) => h.to_string(),
        other => other.to_string(),
    };
    s.put_schedule(&ScheduleRow {
        repo: key("1"),
        tier: crate::cost::Tier::WarmCold,
        next_due: UnixMillis(900),
        interval_s: 120.0,
        lambda: 0.0,
        last_poll_at: None,
        last_change_at: None,
        hinted_at: None,
        consecutive_failures: 4,
        last_error: Some(text.clone()),
        hook_trusted: false,
        confirmed_at: None,
    })
    .unwrap();
    let row = s
        .schedule_rows_for_host(&key("1").host)
        .unwrap()
        .into_iter()
        .find(|r| r.repo == key("1"))
        .unwrap();
    assert_eq!(
        row.last_error.as_deref(),
        Some("credential failure for IdentityId(\"sync\"): 401 Unauthorized")
    );
    assert_eq!(row.last_error, Some(text));
}

/// Index-lag port A1/A3: `ref_state` carries each repo's discovery time
/// and its schedule facts, read-only through a `LEFT JOIN`: a repo with no
/// schedule row was never reconciled (`last_poll_at` none, no failures);
/// the row's values otherwise, never its error text.
#[test]
fn ref_state_carries_poll_facts() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(5)).unwrap();
    s.upsert_repo(&meta("2"), UnixMillis(6)).unwrap();
    s.put_schedule(&ScheduleRow {
        repo: key("2"),
        tier: crate::cost::Tier::WarmCold,
        next_due: UnixMillis(900),
        interval_s: 120.0,
        lambda: 0.0,
        last_poll_at: Some(UnixMillis(700)),
        last_change_at: None,
        hinted_at: None,
        consecutive_failures: 3,
        last_error: Some("secret host detail".into()),
        hook_trusted: false,
        confirmed_at: None,
    })
    .unwrap();
    let st = s.ref_state().unwrap();
    let one = &st[&key("1")];
    assert_eq!(one.discovered_at, UnixMillis(5));
    assert_eq!(
        one.poll,
        Some(PollFacts {
            last_poll_at: None,
            interval_s: None,
            consecutive_failures: 0,
            confirmed_at: None,
        })
    );
    let two = &st[&key("2")];
    assert_eq!(two.discovered_at, UnixMillis(6));
    assert_eq!(
        two.poll,
        Some(PollFacts {
            last_poll_at: Some(UnixMillis(700)),
            interval_s: Some(120.0),
            consecutive_failures: 3,
            confirmed_at: None,
        })
    );
    assert!(!format!("{st:?}").contains("secret host detail"));
}

/// D37: `ref_state` carries what makes the code host itself refuse a
/// repo: the `disabled` flag, and an empty clone URL; the flag wins and
/// `set_repo_disabled` (GitLab) moves it.
#[test]
fn ref_state_carries_host_off() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    let mut off = meta("2");
    off.disabled = true;
    let mut no_url = meta("3");
    no_url.clone_url = String::new();
    let mut both = meta("4");
    both.disabled = true;
    both.clone_url = String::new();
    for (m, t) in [(meta("1"), 1), (off, 2), (no_url, 3), (both, 4)] {
        s.upsert_repo(&m, UnixMillis(t)).unwrap();
    }
    let st = s.ref_state().unwrap();
    assert_eq!(st[&key("1")].host_off, None);
    assert_eq!(st[&key("2")].host_off, Some(HostOff::Disabled));
    assert_eq!(st[&key("3")].host_off, Some(HostOff::NoCloneUrl));
    assert_eq!(st[&key("4")].host_off, Some(HostOff::Disabled));
    s.set_repo_disabled(&key("1"), true).unwrap();
    s.set_repo_disabled(&key("2"), false).unwrap();
    let st = s.ref_state().unwrap();
    assert_eq!(st[&key("1")].host_off, Some(HostOff::Disabled));
    assert_eq!(st[&key("2")].host_off, None);
}

#[test]
fn repeated_transitions_get_distinct_ids() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let m = "refs/heads/main";
    let mut ids = Vec::new();
    // Create at A, then A→B, B→A, A→B.
    let seq = [
        (None, Some('a')),
        (Some('a'), Some('b')),
        (Some('b'), Some('a')),
        (Some('a'), Some('b')),
    ];
    for (old, new) in seq {
        let c = s
            .commit_ref_changes(
                &k,
                &batch(vec![set(m, old.map(|o| tip(m, o)), new.map(|n| tip(m, n)))]),
            )
            .unwrap();
        assert_eq!(c.len(), 1);
        ids.push(c[0].id);
    }
    // Delete, then recreate at the same oid.
    let d = s
        .commit_ref_changes(&k, &batch(vec![set(m, Some(tip(m, 'b')), None)]))
        .unwrap();
    let r = s
        .commit_ref_changes(&k, &batch(vec![set(m, None, Some(tip(m, 'b')))]))
        .unwrap();
    ids.push(d[0].id);
    ids.push(r[0].id);
    let uniq: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(
        uniq.len(),
        ids.len(),
        "every real transition has its own id"
    );
    let gens: Vec<u64> = s
        .pending_outbox(100)
        .unwrap()
        .iter()
        .filter_map(|e| {
            if let OutboxEvent::Ref(c) = e {
                Some(c.generation)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(gens, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn policy_drop_records_reason_and_recreate_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let w = "refs/heads/wip/x";
    s.commit_ref_changes(&k, &batch(vec![set(w, None, Some(tip(w, 'a')))]))
        .unwrap();
    let c = s
        .commit_ref_changes(
            &k,
            &batch(vec![TipUpdate {
                name: w.into(),
                expected_old: Some(tip(w, 'a')),
                new: None,
                reason: Some(DropReason::PolicyExcluded),
            }]),
        )
        .unwrap();
    assert_eq!(c[0].reason, Some(DropReason::PolicyExcluded));
    assert_eq!(
        s.dropped_refs(&k).unwrap(),
        vec![(w.to_string(), DropReason::PolicyExcluded)]
    );
    s.commit_ref_changes(&k, &batch(vec![set(w, None, Some(tip(w, 'a')))]))
        .unwrap();
    assert!(s.dropped_refs(&k).unwrap().is_empty());
    // Drop reason on a non-delete is invalid.
    assert!(
        s.commit_ref_changes(
            &k,
            &batch(vec![TipUpdate {
                name: w.into(),
                expected_old: Some(tip(w, 'a')),
                new: Some(tip(w, 'b')),
                reason: Some(DropReason::RefCap)
            }])
        )
        .is_err()
    );
    // Never-selected refs are recorded directly; refs with tips are not.
    s.record_dropped(
        &k,
        &[(
            "refs/heads/dependabot/x".into(),
            Some(oid('c')),
            DropReason::HostInternal,
        )],
        UnixMillis(2),
    )
    .unwrap();
    assert_eq!(s.dropped_refs(&k).unwrap().len(), 1);
    assert!(
        s.record_dropped(&k, &[(w.into(), None, DropReason::RefCap)], UnixMillis(2))
            .is_err()
    );
}

#[derive(Default)]
struct FlakySink {
    fail_first: AtomicUsize,
    got: Mutex<Vec<u64>>,
}
impl RefChangeSink for FlakySink {
    fn deliver(&self, batch: &[RefChange]) -> anyhow::Result<()> {
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            anyhow::bail!("sink down");
        }
        self.got.lock().unwrap().extend(batch.iter().map(|c| c.seq));
        Ok(())
    }
}
#[derive(Default)]
struct Rec<T>(Mutex<Vec<T>>);
impl RepoEventSink for Rec<RepoEvent> {
    fn deliver(&self, batch: &[RepoEvent]) -> anyhow::Result<()> {
        self.0.lock().unwrap().extend_from_slice(batch);
        Ok(())
    }
}
impl AclSink for Rec<AclDelta> {
    fn publish(&self, d: &AclDelta) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(d.clone());
        Ok(())
    }
}

#[test]
fn dispatcher_is_at_least_once_without_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    for (i, c) in ['a', 'b', 'c'].into_iter().enumerate() {
        let m = format!("refs/heads/b{i}");
        s.commit_ref_changes(&k, &batch(vec![set(&m, None, Some(tip(&m, c)))]))
            .unwrap();
    }
    let refs = FlakySink {
        fail_first: AtomicUsize::new(1),
        ..Default::default()
    };
    let repos = Rec::<RepoEvent>(Mutex::new(Vec::new()));
    let acl = Rec::<AclDelta>(Mutex::new(Vec::new()));
    let sinks = Sinks {
        refs: &refs,
        repos: &repos,
        acl: &acl,
    };
    // The Discovered event goes first, then the ref sink fails.
    assert!(s.dispatch_once(&sinks, 100, UnixMillis(20)).is_err());
    assert_eq!(repos.0.lock().unwrap().len(), 1);
    assert_eq!(s.outbox_backlog().unwrap(), 3);
    assert_eq!(s.dispatch_once(&sinks, 100, UnixMillis(21)).unwrap(), 3);
    assert_eq!(*refs.got.lock().unwrap(), vec![2, 3, 4]);
    assert_eq!(s.outbox_backlog().unwrap(), 0);
    assert_eq!(s.prune_delivered(UnixMillis(21)).unwrap(), 1);
    assert_eq!(s.prune_delivered(UnixMillis(22)).unwrap(), 3);
}

#[test]
fn cursors_and_subscriptions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    let h = host_id();
    assert_eq!(s.inventory_cursor(&h, "sync").unwrap(), None);
    s.set_inventory_cursor(&h, "sync", Some(&PageToken("p2".into())), UnixMillis(3))
        .unwrap();
    drop(s);
    let mut s = Store::open(&default_path(dir.path())).unwrap();
    assert_eq!(
        s.inventory_cursor(&h, "sync").unwrap(),
        Some((Some(PageToken("p2".into())), UnixMillis(3))),
        "resumes after restart"
    );
    s.clear_inventory_cursor(&h, "sync").unwrap();
    assert_eq!(s.inventory_cursor(&h, "sync").unwrap(), None);

    let scope = SubScope::Project("PAY".into());
    let secret = SecretRef::parse("env:HOOK_SECRET").unwrap();
    s.register_subscription(
        &NewSubscription {
            id: "sub1",
            host: &h,
            host_sub_id: Some("17"),
            kind: WebhookKind::Project,
            scope: &scope,
            token: b"tok-123",
            secret: Some(&secret),
            created_by: Some("sync"),
        },
        UnixMillis(4),
    )
    .unwrap();
    let raw: Vec<u8> = s
        .conn
        .query_row("SELECT sub_token_hash FROM subscription", [], |r| r.get(0))
        .unwrap();
    assert_ne!(raw, b"tok-123".to_vec(), "token stored hashed");
    assert_eq!(
        s.subscription_by_token(b"tok-123").unwrap().as_deref(),
        Some("sub1")
    );
    assert_eq!(s.subscription_by_token(b"tok-124").unwrap(), None);
    let st = s.subscription_status("sub1").unwrap().unwrap();
    assert!(
        matches!(st.health, SubHealth::Degraded(_)),
        "degraded until first delivery"
    );
    s.record_delivery("sub1", UnixMillis(9)).unwrap();
    s.record_delivery("sub1", UnixMillis(8)).unwrap();
    s.set_subscription_health("sub1", &SubHealth::Healthy, UnixMillis(10))
        .unwrap();
    let st = s.subscription_status("sub1").unwrap().unwrap();
    assert_eq!(st.health, SubHealth::Healthy);
    assert_eq!(
        st.last_delivery_at,
        Some(UnixMillis(9)),
        "delivery time never goes backwards"
    );
    assert_eq!(st.last_verified_at, Some(UnixMillis(10)));
    s.set_subscription_health(
        "sub1",
        &SubHealth::Disabled { by_host: true },
        UnixMillis(11),
    )
    .unwrap();
    assert_eq!(
        s.subscription_status("sub1").unwrap().unwrap().health,
        SubHealth::Disabled { by_host: true }
    );
}

fn repo_snapshot(n: &str, as_of: i64, accounts: &[&str]) -> PermSnapshot {
    PermSnapshot {
        scope: SnapshotScope::Repo { repo: key(n) },
        as_of: UnixMillis(as_of),
        granularity: Granularity::Repo,
        grants: accounts
            .iter()
            .map(|a| Grant {
                subject: Subject::Account((*a).into()),
                unit: AclUnit::Repo { repo: key(n) },
                level: None,
                evidence_as_of: None,
            })
            .collect(),
        visibility: Some(Visibility::Private),
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    }
}

#[test]
fn perm_snapshots_commit_and_never_regress() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    let suspect = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            own_credential_failure: true,
            ..Default::default()
        },
    );
    assert_eq!(
        s.commit_perm_snapshot(
            &repo_snapshot("1", 100, &["alice"]),
            &suspect,
            None,
            UnixMillis(2)
        )
        .unwrap(),
        SnapshotCommit::Suspect {
            suspended: 0,
            epoch: None
        },
        "a suspect sweep commits nothing (and there was nothing to suspend)"
    );
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending
    );

    let c = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 100, &["alice", "bob"]),
            &ok,
            None,
            UnixMillis(2),
        )
        .unwrap();
    assert!(matches!(c, SnapshotCommit::Committed { epoch: 1, .. }));
    let rec = s.repo(&key("1")).unwrap().unwrap();
    assert_eq!(
        (rec.perm_state, rec.perm_as_of),
        (PermState::Ok, Some(UnixMillis(100)))
    );

    // Newer revocation of bob.
    s.commit_perm_snapshot(
        &repo_snapshot("1", 200, &["alice"]),
        &ok,
        None,
        UnixMillis(3),
    )
    .unwrap();
    // A slow sweep that started earlier must not re-grant bob.
    let stale = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 150, &["alice", "bob"]),
            &ok,
            None,
            UnixMillis(4),
        )
        .unwrap();
    assert_eq!(
        stale,
        SnapshotCommit::Stale {
            committed_as_of: UnixMillis(200)
        }
    );
    let cur = s
        .current_snapshot(&SnapshotScope::Repo { repo: key("1") })
        .unwrap()
        .unwrap();
    assert_eq!(cur.as_of, UnixMillis(200));
    assert_eq!(cur.grants.len(), 1);
    assert_eq!(cur.grants[0].subject, Subject::Account("alice".into()));
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_as_of,
        Some(UnixMillis(200))
    );
    assert_eq!(s.acl_epoch().unwrap(), 2);
    // Only one current snapshot per scope.
    let n: i64 = s
        .conn
        .query_row(
            "SELECT COUNT(*) FROM perm_snapshot WHERE current = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn perm_snapshot_scope_checks() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("2"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    // A repo snapshot may not grant another repo.
    let mut snap = repo_snapshot("1", 10, &["alice"]);
    snap.grants.push(Grant {
        subject: Subject::Account("alice".into()),
        unit: AclUnit::Repo { repo: key("2") },
        level: None,
        evidence_as_of: None,
    });
    assert!(matches!(
        s.commit_perm_snapshot(&snap, &ok, None, UnixMillis(2)),
        Err(StoreError::GrantOutOfScope(_))
    ));
    // Ref-class units only on hosts with ref-level ACLs.
    let mut snap = repo_snapshot("1", 10, &[]);
    snap.grants.push(Grant {
        subject: Subject::Group("devs".into()),
        unit: AclUnit::RepoRefClass {
            repo: key("1"),
            class: "c1".into(),
        },
        level: None,
        evidence_as_of: None,
    });
    assert!(matches!(
        s.commit_perm_snapshot(&snap, &ok, None, UnixMillis(2)),
        Err(StoreError::GrantOutOfScope(_))
    ));
    // A user snapshot naming an unknown repo is rejected and rolled back.
    let user = PermSnapshot {
        scope: SnapshotScope::User {
            account: HostAccount {
                host: host_id(),
                account: "alice".into(),
            },
        },
        as_of: UnixMillis(10),
        granularity: Granularity::Repo,
        grants: vec![
            Grant {
                subject: Subject::Account("alice".into()),
                unit: AclUnit::Repo { repo: key("1") },
                level: Some(20),
                evidence_as_of: None,
            },
            Grant {
                subject: Subject::Account("alice".into()),
                unit: AclUnit::Repo { repo: key("404") },
                level: None,
                evidence_as_of: None,
            },
        ],
        visibility: None,
        complete: false,
        lossy: vec![crate::model::LossReason::NestingUndocumented],
        identity: IdentityId("alice-delegated".into()),
    };
    assert!(matches!(
        s.commit_perm_snapshot(&user, &ok, None, UnixMillis(2)),
        Err(StoreError::UnknownRepo(_))
    ));
    assert_eq!(s.acl_epoch().unwrap(), 0);
    assert!(s.current_snapshot(&user.scope).unwrap().is_none());
    let mut user = user;
    user.grants.pop();
    s.commit_perm_snapshot(&user, &ok, None, UnixMillis(2))
        .unwrap();
    let cur = s.current_snapshot(&user.scope).unwrap().unwrap();
    assert!(!cur.complete);
    assert_eq!(
        cur.lossy,
        vec![crate::model::LossReason::NestingUndocumented]
    );
    // A user snapshot does not take a repo out of pending (S1).
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending
    );

    // Gerrit allows ref-class units.
    let dir2 = tempfile::tempdir().unwrap();
    let mut g = open_with_host(dir2.path(), HostKind::Gerrit);
    g.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let mut snap = repo_snapshot("1", 10, &[]);
    snap.grants.push(Grant {
        subject: Subject::Group("devs".into()),
        unit: AclUnit::RepoRefClass {
            repo: key("1"),
            class: "c1".into(),
        },
        level: None,
        evidence_as_of: None,
    });
    g.commit_perm_snapshot(&snap, &ok, None, UnixMillis(2))
        .unwrap();
}

#[test]
fn repo_state_changes_emit_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    s.set_repo_state(
        &key("1"),
        RepoState::Unsynced,
        "self-check failed",
        UnixMillis(2),
    )
    .unwrap();
    s.set_mirror_path(&key("1"), Path::new("/data/m/1.git"))
        .unwrap();
    let rec = s.repo(&key("1")).unwrap().unwrap();
    assert_eq!(rec.state, RepoState::Unsynced);
    assert_eq!(rec.mirror_path, Some(PathBuf::from("/data/m/1.git")));
    let evs: Vec<_> = s.pending_outbox(10).unwrap();
    assert!(evs.iter().any(|e| matches!(
        e,
        OutboxEvent::Repo {
            event: RepoEvent::Unsynced { .. },
            ..
        }
    )));
    assert!(evs.iter().any(|e| matches!(e, OutboxEvent::Acl { .. })));
    assert_eq!(s.repos_for_host(&host_id()).unwrap().len(), 1);
    assert!(
        s.set_repo_state(&key("9"), RepoState::Gone, "", UnixMillis(3))
            .is_err()
    );
}

// ---- kill injection -------------------------------------------------------

const CHILD_ENV: &str = "LANTERNFISH_SCM_KILL_CHILD_DB";

/// Child side of `sigkill_mid_commit_keeps_tips_and_outbox_consistent`: loops
/// committing random ref moves until killed. Ignored so it never runs on
/// its own; the parent runs it with `--ignored --exact`.
#[test]
#[ignore = "child process for the kill-injection test"]
fn kill_child_writer() {
    let Ok(path) = std::env::var(CHILD_ENV) else {
        return;
    };
    let mut s = Store::open(Path::new(&path)).unwrap();
    let k = key("1");
    let mut i: u64 = 0;
    loop {
        i += 1;
        let tips = s.ref_tips(&k).unwrap();
        let mut updates = Vec::new();
        for r in 0..4u64 {
            let name = format!("refs/heads/b{r}");
            let old = tips.get(&name).cloned();
            let new = match (i + r) % 5 {
                0 => None,
                v => {
                    Some(RefTip::new(name.clone(), oid(char::from(b'a' + v as u8)), None).unwrap())
                }
            };
            updates.push(TipUpdate {
                name,
                expected_old: old,
                new,
                reason: None,
            });
        }
        s.commit_ref_changes(
            &k,
            &RefBatch {
                cause: ChangeCause::Poll,
                observed_at: UnixMillis(i as i64),
                mirror: PathBuf::from("/m"),
                updates,
            },
        )
        .unwrap();
    }
}

/// S6: SIGKILL a writer at arbitrary points, then check that replaying the
/// outbox from empty yields exactly the stored tips, and that each ref's
/// generation equals its number of outbox rows (no gaps, no lost moves).
#[test]
fn sigkill_mid_commit_keeps_tips_and_outbox_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    {
        let mut s = open_with_host(dir.path(), HostKind::PlainGit);
        s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    }
    let exe = std::env::current_exe().unwrap();
    for round in 0..6u64 {
        let mut child = std::process::Command::new(&exe)
            .args([
                "--exact",
                "store::tests::kill_child_writer",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150 + 37 * round));
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let s = Store::open(&path).unwrap();
    let k = key("1");
    let mut replay: BTreeMap<String, RefTip> = BTreeMap::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0;
    for e in s.pending_outbox(usize::MAX >> 1).unwrap() {
        let OutboxEvent::Ref(c) = e else { continue };
        total += 1;
        let n = counts.entry(c.r#ref.clone()).or_default();
        *n += 1;
        assert_eq!(c.generation, *n, "generation gap on {}", c.r#ref);
        assert_eq!(
            replay.get(&c.r#ref),
            c.old.as_ref(),
            "old tip mismatch on {} gen {}",
            c.r#ref,
            c.generation
        );
        match c.new {
            Some(t) => replay.insert(c.r#ref.clone(), t),
            None => replay.remove(&c.r#ref),
        };
    }
    assert!(total > 0, "child never committed; increase the sleep");
    eprintln!("kill test: {total} ref events across 6 SIGKILLs");
    assert_eq!(replay, s.ref_tips(&k).unwrap());
    let gens: BTreeMap<String, u64> = {
        let mut st = s
            .conn
            .prepare("SELECT ref_name, generation FROM ref_generation")
            .unwrap();
        st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(gens, counts);
}

#[test]
fn visibility_narrowing_fails_closed_until_a_newer_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    let mut m = meta("1");
    m.visibility = Visibility::Public;
    s.upsert_repo(&m, UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    let mut snap = repo_snapshot("1", 100, &[]);
    snap.grants.push(Grant {
        subject: Subject::Anonymous,
        unit: AclUnit::Repo { repo: key("1") },
        level: None,
        evidence_as_of: None,
    });
    snap.visibility = Some(Visibility::Public);
    s.commit_perm_snapshot(&snap, &ok, None, UnixMillis(100))
        .unwrap();
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Ok
    );

    // Public -> private flip at t=500 without any permission event.
    m.visibility = Visibility::Private;
    s.upsert_repo(&m, UnixMillis(500)).unwrap();
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending,
        "narrowing suspends at once"
    );
    // A sweep that started before the flip cannot restore the public grant.
    let mut old = snap.clone();
    old.as_of = UnixMillis(400);
    assert_eq!(
        s.commit_perm_snapshot(&old, &ok, None, UnixMillis(600))
            .unwrap(),
        SnapshotCommit::Stale {
            committed_as_of: UnixMillis(500)
        }
    );
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
    // A snapshot taken after the flip clears it.
    let newer = repo_snapshot("1", 700, &["alice"]);
    assert!(matches!(
        s.commit_perm_snapshot(&newer, &ok, None, UnixMillis(700))
            .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Ok
    );

    // Widening (private -> public) does not reset.
    m.visibility = Visibility::Public;
    s.upsert_repo(&m, UnixMillis(800)).unwrap();
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    // Internal <-> limited is a narrowing.
    m.visibility = Visibility::Internal;
    s.upsert_repo(&m, UnixMillis(900)).unwrap();
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
}

#[test]
fn migrates_v1_database_to_current() {
    let dir = tempfile::tempdir().unwrap();
    let p = default_path(dir.path());
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch("CREATE TABLE schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)").unwrap();
        conn.execute_batch(schema::MIGRATIONS[0]).unwrap();
        conn.execute("INSERT INTO schema_version (id, version) VALUES (1, 1)", [])
            .unwrap();
        conn.execute("INSERT INTO host (host_id, kind, base_url, caps_json) VALUES ('h1', 'bbdc', 'x', '{}')", []).unwrap();
        conn.execute(
            "INSERT INTO repo (repo_key, host_id, host_repo_id, repo_id, clone_url, visibility, discovered_at) VALUES ('h1:1', 'h1', '1', 'h1/1', 'u', 'private', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&p).unwrap();
    assert_eq!(s.schema_version().unwrap(), CURRENT_VERSION);
    let rec = s.repo(&key("1")).unwrap().unwrap();
    assert_eq!(
        rec.perm_state,
        PermState::Pending,
        "v1 rows survive the migration"
    );
    let reset: Option<i64> = s
        .conn
        .query_row(
            "SELECT perm_reset_at FROM repo WHERE repo_key = 'h1:1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reset, None);
}

#[test]
fn ref_class_units_with_separators_stay_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("a|b"), UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("a"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    for (repo, class) in [("a|b", "c"), ("a", "b|c")] {
        let mut snap = repo_snapshot(repo, 10, &[]);
        snap.grants.push(Grant {
            subject: Subject::Group("devs".into()),
            unit: AclUnit::RepoRefClass {
                repo: key(repo),
                class: class.into(),
            },
            level: None,
            evidence_as_of: None,
        });
        s.commit_perm_snapshot(&snap, &ok, None, UnixMillis(2))
            .unwrap();
    }
    for (repo, class) in [("a|b", "c"), ("a", "b|c")] {
        let cur = s
            .current_snapshot(&SnapshotScope::Repo { repo: key(repo) })
            .unwrap()
            .unwrap();
        assert_eq!(
            cur.grants[0].unit,
            AclUnit::RepoRefClass {
                repo: key(repo),
                class: class.into()
            }
        );
    }
}

fn user_snapshot(account: &str, as_of: i64, repos: &[&str]) -> PermSnapshot {
    PermSnapshot {
        scope: SnapshotScope::User {
            account: HostAccount {
                host: host_id(),
                account: account.into(),
            },
        },
        as_of: UnixMillis(as_of),
        granularity: Granularity::Repo,
        grants: repos
            .iter()
            .map(|r| Grant {
                subject: Subject::Account(account.into()),
                unit: AclUnit::Repo { repo: key(r) },
                level: None,
                evidence_as_of: None,
            })
            .collect(),
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    }
}

fn granted_repos(s: &Store, snap: &PermSnapshot) -> Vec<String> {
    s.current_snapshot(&snap.scope)
        .unwrap()
        .map(|c| {
            let mut v: Vec<String> = c
                .grants
                .iter()
                .map(|g| g.unit.repo().repo.as_str().to_string())
                .collect();
            v.sort();
            v
        })
        .unwrap_or_default()
}

/// The finding's scenario: a user grant earned through the old public
/// visibility must not survive a public -> private flip, and a user sweep
/// that started before the flip must not restore it.
#[test]
fn visibility_narrowing_drops_user_scope_grants() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gitea);
    let mut r = meta("r");
    r.visibility = Visibility::Public;
    s.upsert_repo(&r, UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    // t=300: alice's user sweep sees R (public) and "other".
    let alice = user_snapshot("alice", 300, &["r", "other"]);
    s.commit_perm_snapshot(&alice, &ok, None, UnixMillis(300))
        .unwrap();
    assert_eq!(granted_repos(&s, &alice), ["other", "r"]);

    // t=500: R becomes private.
    r.visibility = Visibility::Private;
    s.upsert_repo(&r, UnixMillis(500)).unwrap();
    assert_eq!(
        granted_repos(&s, &alice),
        ["other"],
        "the user grant on R is gone at the flip"
    );
    // t=700: a repo snapshot without alice; R is ok again, alice has no R.
    s.commit_perm_snapshot(
        &repo_snapshot("r", 700, &["bob"]),
        &ok,
        None,
        UnixMillis(700),
    )
    .unwrap();
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    assert_eq!(granted_repos(&s, &alice), ["other"]);

    // A user sweep that started before the flip (as_of 400) and commits
    // after it may not grant R, but its other grants commit, disclosed as
    // incomplete.
    let slow = user_snapshot("alice", 400, &["r", "other"]);
    assert!(matches!(
        s.commit_perm_snapshot(&slow, &ok, None, UnixMillis(800))
            .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    assert_eq!(granted_repos(&s, &alice), ["other"]);
    let cur = s.current_snapshot(&alice.scope).unwrap().unwrap();
    assert!(!cur.complete, "withheld grants are disclosed");
    // A sweep taken after the flip may grant R (alice really is a member).
    s.commit_perm_snapshot(
        &user_snapshot("alice", 900, &["r"]),
        &ok,
        None,
        UnixMillis(900),
    )
    .unwrap();
    assert_eq!(granted_repos(&s, &alice), ["r"]);
    assert!(s.current_snapshot(&alice.scope).unwrap().unwrap().complete);
}

/// F7 review finding 1: every GitLab members-only cell is `private`, so a
/// project leaving a Guest cell may not change its visibility at all, or
/// may widen it (public members-only -> internal enabled). A lower Guest
/// audience resets like a visibility narrowing, whatever the visibility
/// does: `pending` at once, the user-scope grants gone, older snapshots
/// stale. A wider one does not.
#[test]
fn guest_audience_narrowing_resets_whatever_the_visibility_does() {
    use crate::model::GuestAudience as A;
    let cases = [
        // (from, to, reset)
        (
            (Visibility::Private, A::Any),
            (Visibility::Private, A::NonExternal),
            true,
        ),
        (
            (Visibility::Private, A::Any),
            (Visibility::Private, A::None),
            true,
        ),
        (
            (Visibility::Private, A::NonExternal),
            (Visibility::Private, A::None),
            true,
        ),
        (
            (Visibility::Private, A::Any),
            (Visibility::Internal, A::NonExternal),
            true,
        ),
        (
            (Visibility::Private, A::NonExternal),
            (Visibility::Private, A::Any),
            false,
        ),
        (
            (Visibility::Private, A::Any),
            (Visibility::Public, A::Any),
            false,
        ),
        (
            (Visibility::Private, A::None),
            (Visibility::Private, A::None),
            false,
        ),
    ];
    for ((v0, a0), (v1, a1), reset) in cases {
        let at = format!("{v0:?}/{a0:?} -> {v1:?}/{a1:?}");
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_with_host(dir.path(), HostKind::GitLab);
        let mut r = meta("r");
        r.visibility = v0;
        r.guest_audience = a0;
        s.upsert_repo(&r, UnixMillis(1)).unwrap();
        s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
        let ok = ok_assessment();
        s.commit_perm_snapshot(
            &repo_snapshot("r", 100, &["xavier"]),
            &ok,
            None,
            UnixMillis(100),
        )
        .unwrap();
        // A Guest grant from the user round, dated by its visibility read.
        let mut erin = user_snapshot("erin", 300, &["r", "other"]);
        erin.grants[0].evidence_as_of = Some(UnixMillis(250));
        s.commit_perm_snapshot(&erin, &ok, None, UnixMillis(300))
            .unwrap();
        assert_eq!(granted_repos(&s, &erin), ["other", "r"], "{at}");
        let epoch = s.acl_epoch().unwrap();
        r.visibility = v1;
        r.guest_audience = a1;
        s.upsert_repo(&r, UnixMillis(500)).unwrap();
        let state = s.repo(&key("r")).unwrap().unwrap().perm_state;
        if reset {
            assert_eq!(state, PermState::Pending, "{at}");
            assert_eq!(granted_repos(&s, &erin), ["other"], "{at}");
            assert!(s.acl_epoch().unwrap() > epoch, "{at}");
            // A repo sweep that started before the move cannot restore
            // the old readers.
            assert!(
                matches!(
                    s.commit_perm_snapshot(
                        &repo_snapshot("r", 400, &["xavier"]),
                        &ok,
                        None,
                        UnixMillis(600)
                    )
                    .unwrap(),
                    SnapshotCommit::Stale { .. }
                ),
                "{at}"
            );
        } else {
            assert_eq!(state, PermState::Ok, "{at}");
            assert_eq!(granted_repos(&s, &erin), ["other", "r"], "{at}");
        }
    }
}

/// F7 review 7: a user snapshot taken after a reset still may not grant
/// through evidence read before it (a Guest grant dated by the visibility
/// read), and says so; evidence after the reset grants.
#[test]
fn a_grant_whose_evidence_predates_the_reset_is_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::GitLab);
    let mut r = meta("r");
    r.guest_audience = crate::model::GuestAudience::Any;
    s.upsert_repo(&r, UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    r.guest_audience = crate::model::GuestAudience::NonExternal;
    s.upsert_repo(&r, UnixMillis(500)).unwrap();
    let ok = ok_assessment();
    s.commit_perm_snapshot(&repo_snapshot("r", 700, &[]), &ok, None, UnixMillis(700))
        .unwrap();
    for (evidence, granted) in [(400, false), (500, false), (600, true)] {
        let mut erin = user_snapshot("erin", 900 + evidence, &["r", "other"]);
        erin.grants[0].evidence_as_of = Some(UnixMillis(evidence));
        s.commit_perm_snapshot(&erin, &ok, None, UnixMillis(900 + evidence))
            .unwrap();
        let cur = s.current_snapshot(&erin.scope).unwrap().unwrap();
        let want: &[&str] = if granted { &["other", "r"] } else { &["other"] };
        assert_eq!(granted_repos(&s, &erin), want, "evidence {evidence}");
        assert_eq!(cur.complete, granted, "evidence {evidence}: disclosed");
    }
}

/// F7 review, follow-up: a repo read that sees a lower Guest audience
/// before any listing resets at once (user-scope grants gone, pending),
/// dated just before the read, so the read's own snapshot still commits;
/// a user grant dated before the read is withheld if committed later. An
/// equal or wider audience changes nothing.
#[test]
fn a_repo_read_that_sees_a_narrowing_resets() {
    use crate::model::GuestAudience as A;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::GitLab);
    let mut r = meta("r");
    r.guest_audience = A::Any;
    s.upsert_repo(&r, UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    s.commit_perm_snapshot(
        &repo_snapshot("r", 100, &["xavier"]),
        &ok,
        None,
        UnixMillis(100),
    )
    .unwrap();
    let mut xavier = user_snapshot("xavier", 300, &["r", "other"]);
    xavier.grants[0].evidence_as_of = Some(UnixMillis(250));
    s.commit_perm_snapshot(&xavier, &ok, None, UnixMillis(300))
        .unwrap();
    // Equal or wider: nothing.
    assert!(
        !s.narrow_on_read(
            &key("r"),
            Visibility::Private,
            A::Any,
            UnixMillis(400),
            UnixMillis(401)
        )
        .unwrap()
    );
    assert_eq!(granted_repos(&s, &xavier), ["other", "r"]);
    // Lower, seen by a read that started at 500.
    let epoch = s.acl_epoch().unwrap();
    assert!(
        s.narrow_on_read(
            &key("r"),
            Visibility::Private,
            A::NonExternal,
            UnixMillis(500),
            UnixMillis(510)
        )
        .unwrap()
    );
    assert_eq!(granted_repos(&s, &xavier), ["other"]);
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
    assert!(s.acl_epoch().unwrap() > epoch);
    // The same read's snapshot (as_of 500) commits and clears pending.
    assert!(matches!(
        s.commit_perm_snapshot(&repo_snapshot("r", 500, &[]), &ok, None, UnixMillis(520))
            .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    // A user snapshot committed later but dated by an older read: withheld.
    let mut late = user_snapshot("xavier", 600, &["r", "other"]);
    late.grants[0].evidence_as_of = Some(UnixMillis(450));
    s.commit_perm_snapshot(&late, &ok, None, UnixMillis(600))
        .unwrap();
    assert_eq!(granted_repos(&s, &xavier), ["other"]);
    // The listing that follows, with the same audience, does not reset.
    r.guest_audience = A::NonExternal;
    s.upsert_repo(&r, UnixMillis(700)).unwrap();
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    // A visibility narrowing seen by a read resets too (internal ->
    // private, the audience unchanged), stores the visibility with its
    // event, and the listing that follows finds nothing to reset.
    let mut i = meta("i");
    i.visibility = Visibility::Internal;
    i.guest_audience = A::NonExternal;
    s.upsert_repo(&i, UnixMillis(1)).unwrap();
    s.commit_perm_snapshot(&repo_snapshot("i", 100, &[]), &ok, None, UnixMillis(100))
        .unwrap();
    let mut carol = user_snapshot("carol", 300, &["i"]);
    carol.grants[0].evidence_as_of = Some(UnixMillis(200));
    s.commit_perm_snapshot(&carol, &ok, None, UnixMillis(300))
        .unwrap();
    assert_eq!(granted_repos(&s, &carol), ["i"]);
    assert!(
        !s.narrow_on_read(
            &key("i"),
            Visibility::Public,
            A::Any,
            UnixMillis(350),
            UnixMillis(351)
        )
        .unwrap(),
        "a widening does not reset"
    );
    // ...but it is recorded (re-review M1).
    assert_eq!(
        s.repo(&key("i")).unwrap().unwrap().visibility,
        Visibility::Public
    );
    assert!(
        s.narrow_on_read(
            &key("i"),
            Visibility::Private,
            A::None,
            UnixMillis(400),
            UnixMillis(410)
        )
        .unwrap()
    );
    assert!(granted_repos(&s, &carol).is_empty());
    let rec = s.repo(&key("i")).unwrap().unwrap();
    assert_eq!(
        (rec.visibility, rec.perm_state),
        (Visibility::Private, PermState::Pending)
    );
    i.visibility = Visibility::Private;
    i.guest_audience = A::None;
    let up = s.upsert_repo(&i, UnixMillis(500)).unwrap();
    assert!(up.events.is_empty(), "{:?}", up.events);
    // An unknown repo is an error, not a silent no-op.
    assert!(
        s.narrow_on_read(
            &key("nope"),
            Visibility::Private,
            A::None,
            UnixMillis(1),
            UnixMillis(1)
        )
        .is_err()
    );
}

/// F7 re-review M1: a widening seen only by a read is recorded, so the
/// narrowing back resets, whether a read or a listing sees it first.
/// Private -> internal members-only (a Guest is granted from the read),
/// then back to private; and the pre-existing Anonymous case, private ->
/// public -> private.
#[test]
fn widen_then_narrow_seen_by_a_read_resets() {
    use crate::model::GuestAudience as A;
    for listing_first in [false, true] {
        for (wide_vis, wide_aud) in [
            (Visibility::Private, A::NonExternal),
            (Visibility::Public, A::Any),
        ] {
            let at = format!("listing_first={listing_first} {wide_vis:?}/{wide_aud:?}");
            let dir = tempfile::tempdir().unwrap();
            let mut s = open_with_host(dir.path(), HostKind::GitLab);
            let r = meta("r");
            s.upsert_repo(&r, UnixMillis(1)).unwrap();
            let ok = ok_assessment();
            s.commit_perm_snapshot(&repo_snapshot("r", 100, &[]), &ok, None, UnixMillis(100))
                .unwrap();
            // The read sees the widening; nothing resets, the store records it.
            assert!(
                !s.narrow_on_read(
                    &key("r"),
                    wide_vis,
                    wide_aud,
                    UnixMillis(200),
                    UnixMillis(201)
                )
                .unwrap(),
                "{at}"
            );
            let rec = s.repo(&key("r")).unwrap().unwrap();
            assert_eq!(rec.visibility, wide_vis, "{at}");
            s.commit_perm_snapshot(&repo_snapshot("r", 200, &[]), &ok, None, UnixMillis(202))
                .unwrap();
            // erin is granted from that read at her user round.
            let mut erin = user_snapshot("erin", 300, &["r"]);
            erin.grants[0].evidence_as_of = Some(UnixMillis(200));
            s.commit_perm_snapshot(&erin, &ok, None, UnixMillis(300))
                .unwrap();
            assert_eq!(granted_repos(&s, &erin), ["r"], "{at}");
            // Back to private (no Guest), seen first by a read or a listing.
            if listing_first {
                s.upsert_repo(&r, UnixMillis(400)).unwrap();
            } else {
                assert!(
                    s.narrow_on_read(
                        &key("r"),
                        Visibility::Private,
                        A::None,
                        UnixMillis(400),
                        UnixMillis(401)
                    )
                    .unwrap(),
                    "{at}"
                );
            }
            assert!(granted_repos(&s, &erin).is_empty(), "{at}: reset at once");
            assert_eq!(
                s.repo(&key("r")).unwrap().unwrap().perm_state,
                PermState::Pending,
                "{at}"
            );
        }
    }
}

/// A row written before V14 (`guest_audience` NULL) reads as no Guest
/// audience: no earlier version granted a Guest, so nothing to reset.
#[test]
fn a_pre_v14_row_has_no_guest_audience() {
    use crate::model::GuestAudience as A;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::GitLab);
    let mut r = meta("r");
    s.upsert_repo(&r, UnixMillis(1)).unwrap();
    s.conn
        .execute("UPDATE repo SET guest_audience = NULL", [])
        .unwrap();
    s.commit_perm_snapshot(
        &repo_snapshot("r", 100, &["alice"]),
        &ok_assessment(),
        None,
        UnixMillis(100),
    )
    .unwrap();
    r.guest_audience = A::None;
    s.upsert_repo(&r, UnixMillis(200)).unwrap();
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    r.guest_audience = A::Any;
    s.upsert_repo(&r, UnixMillis(300)).unwrap();
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    r.guest_audience = A::NonExternal;
    s.upsert_repo(&r, UnixMillis(400)).unwrap();
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
}

/// Unsynced, suspended and gone repos fail closed; quarantine does not
/// touch permissions.
#[test]
fn unsynced_and_suspended_repos_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    let ok = ok_assessment();
    for (n, state, fails_closed) in [
        ("u", RepoState::Unsynced, true),
        ("s", RepoState::Suspended, true),
        ("g", RepoState::Gone, true),
        ("q", RepoState::Quarantined, false),
    ] {
        s.upsert_repo(&meta(n), UnixMillis(1)).unwrap();
        s.commit_perm_snapshot(&repo_snapshot(n, 10, &["alice"]), &ok, None, UnixMillis(10))
            .unwrap();
        let carol = user_snapshot("carol", 10, &[n]);
        s.commit_perm_snapshot(&carol, &ok, None, UnixMillis(10))
            .unwrap();
        s.set_repo_state(&key(n), state, "x", UnixMillis(20))
            .unwrap();
        let rec = s.repo(&key(n)).unwrap().unwrap();
        if fails_closed {
            assert_eq!(rec.perm_state, PermState::Pending, "{state:?}");
            assert!(granted_repos(&s, &carol).is_empty(), "{state:?}");
            // An older repo snapshot cannot clear it.
            assert!(matches!(
                s.commit_perm_snapshot(
                    &repo_snapshot(n, 15, &["alice"]),
                    &ok,
                    None,
                    UnixMillis(30)
                )
                .unwrap(),
                SnapshotCommit::Stale { .. }
            ));
        } else {
            assert_eq!(rec.perm_state, PermState::Ok, "{state:?}");
            assert_eq!(granted_repos(&s, &carol), [n]);
        }
    }
}

/// A suspect sweep's deny evidence is applied as suspension at once (fail
/// closed), commits nothing, raises an alert; `hold` mode suspends
/// nothing; the scope's next good snapshot lifts its suspensions.
#[test]
fn suspect_sweeps_suspend_and_good_snapshots_lift() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbdc);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    s.commit_perm_snapshot(
        &repo_snapshot("1", 100, &["alice", "bob"]),
        &ok,
        None,
        UnixMillis(100),
    )
    .unwrap();
    let unit = AclUnit::Repo { repo: key("1") };
    let mass = assess(
        &GuardConfig {
            min: 0,
            fraction: 0.1,
            ..GuardConfig::default()
        },
        &SweepObservation {
            covered: 2,
            deny_transitions: 1,
            ..Default::default()
        },
    );
    assert!(mass.is_suspect() && mass.apply_suspensions);
    let epoch0 = s.acl_epoch().unwrap();
    let r = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 200, &["alice", "mallory"]),
            &mass,
            None,
            UnixMillis(200),
        )
        .unwrap();
    assert!(
        matches!(
            r,
            SnapshotCommit::Suspect {
                suspended: 1,
                epoch: Some(_)
            }
        ),
        "{r:?}"
    );
    assert!(s.acl_epoch().unwrap() > epoch0);
    assert_eq!(
        s.suspensions(&unit).unwrap(),
        [("account".to_string(), "bob".to_string())]
    );
    // Nothing committed: still alice + bob, no mallory, as_of unchanged.
    let cur = s
        .current_snapshot(&SnapshotScope::Repo { repo: key("1") })
        .unwrap()
        .unwrap();
    assert_eq!(cur.as_of, UnixMillis(100));
    assert_eq!(cur.grants.len(), 2);
    let rec = s.repo(&key("1")).unwrap().unwrap();
    assert_eq!(
        (rec.perm_state, rec.perm_as_of),
        (PermState::Suspect, Some(UnixMillis(100)))
    );
    let alerts: i64 = s
        .conn
        .query_row(
            "SELECT COUNT(*) FROM alert WHERE kind = 'suspect_sweep'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(alerts, 1);

    // The sweep's own credential failed: nothing observed, every grant
    // of the scope is suspended.
    let cred = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 2,
            own_credential_failure: true,
            ..Default::default()
        },
    );
    let r = s
        .record_suspect_sweep(
            &SnapshotScope::Repo { repo: key("1") },
            None,
            &cred,
            None,
            UnixMillis(250),
        )
        .unwrap();
    assert_eq!(r.suspended, 1, "alice newly suspended (bob already was)");
    assert_eq!(s.suspensions(&unit).unwrap().len(), 2);

    // Hold mode records the alert but suspends nothing.
    let dir2 = tempfile::tempdir().unwrap();
    let mut h = open_with_host(dir2.path(), HostKind::Bbdc);
    h.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    h.commit_perm_snapshot(
        &repo_snapshot("1", 100, &["alice"]),
        &ok,
        None,
        UnixMillis(100),
    )
    .unwrap();
    let held = assess(
        &GuardConfig {
            mode: GuardMode::Hold,
            ..GuardConfig::default()
        },
        &SweepObservation {
            own_credential_failure: true,
            ..Default::default()
        },
    );
    let r = h
        .record_suspect_sweep(
            &SnapshotScope::Repo { repo: key("1") },
            None,
            &held,
            None,
            UnixMillis(200),
        )
        .unwrap();
    assert_eq!(
        r,
        SuspectRecord {
            suspended: 0,
            epoch: None
        }
    );
    assert!(h.suspensions(&unit).unwrap().is_empty());

    // A slow good sweep whose evidence predates the deny (as_of 150 <
    // the suspect sweep's 200 and the credential failure at 250) lifts
    // nothing, even though it re-grants bob.
    assert!(matches!(
        s.commit_perm_snapshot(
            &repo_snapshot("1", 150, &["alice", "bob"]),
            &ok,
            None,
            UnixMillis(260)
        )
        .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    assert_eq!(
        s.suspensions(&unit).unwrap().len(),
        2,
        "bob stays suspended"
    );
    // A good snapshot newer than every deny lifts the suspensions.
    s.commit_perm_snapshot(
        &repo_snapshot("1", 300, &["alice"]),
        &ok,
        None,
        UnixMillis(300),
    )
    .unwrap();
    assert!(s.suspensions(&unit).unwrap().is_empty());
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    // A pending repo never becomes `suspect` (that would take it out of
    // pending).
    s.upsert_repo(&meta("2"), UnixMillis(1)).unwrap();
    s.record_suspect_sweep(
        &SnapshotScope::Repo { repo: key("2") },
        None,
        &cred,
        None,
        UnixMillis(400),
    )
    .unwrap();
    assert_eq!(
        s.repo(&key("2")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
}

fn class_grant(account: &str, repo: &str, class: &str) -> Grant {
    Grant {
        subject: Subject::Account(account.into()),
        unit: AclUnit::RepoRefClass {
            repo: key(repo),
            class: class.into(),
        },
        level: None,
        evidence_as_of: None,
    }
}

fn acl_deltas(s: &Store) -> Vec<AclDelta> {
    s.pending_outbox(1000)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            OutboxEvent::Acl { delta, .. } => Some(delta),
            _ => None,
        })
        .collect()
}

/// M9 / design §19.5: assignments are diffed and published; a moved ref
/// leaves its old class; a layout change resets permissions (fail closed).
#[test]
fn ref_classes_diff_publish_and_reset_on_mode_change() {
    use crate::model::AclMode;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("mono"), UnixMillis(2)).unwrap();
    let r = key("mono");
    let assign: BTreeMap<String, String> = [
        ("refs/heads/main".to_string(), "b:1".to_string()),
        ("refs/heads/release/1.0".to_string(), "b:2".to_string()),
    ]
    .into();
    let a = s
        .apply_ref_classes(&r, AclMode::Classes, &assign, UnixMillis(5), UnixMillis(5))
        .unwrap();
    assert!(!a.mode_reset, "first layout is not a transition");
    // The layout is published first, then the two assignments.
    assert_eq!(a.changes.len(), 3);
    assert_eq!(
        a.changes[0],
        RefClassChange::Mode {
            repo: r.clone(),
            mode: AclMode::Classes
        }
    );
    assert_eq!(
        s.ref_class(&r, "refs/heads/main").unwrap().as_deref(),
        Some("b:1")
    );
    assert_eq!(s.ref_class(&r, "refs/heads/nope").unwrap(), None);
    assert_eq!(s.acl_mode(&r).unwrap(), Some(AclMode::Classes));
    // Same assignment: nothing published.
    let again = s
        .apply_ref_classes(&r, AclMode::Classes, &assign, UnixMillis(6), UnixMillis(6))
        .unwrap();
    assert!(again.changes.is_empty() && again.epoch.is_none());

    // A structure snapshot and a user grant on class b:2.
    let mut st = repo_snapshot("mono", 7, &[]);
    st.granularity = Granularity::RepoRef {
        patterns: vec!["refs/*".into()],
    };
    s.commit_perm_snapshot(&st, &ok_assessment(), None, UnixMillis(7))
        .unwrap();
    let mut u = user_snapshot("1000001", 8, &[]);
    u.grants = vec![class_grant("1000001", "mono", "b:2")];
    s.commit_perm_snapshot(&u, &ok_assessment(), None, UnixMillis(8))
        .unwrap();

    // release/1.0 moves to b:3 and main is cleared.
    let moved: BTreeMap<String, String> =
        [("refs/heads/release/1.0".to_string(), "b:3".to_string())].into();
    let m = s
        .apply_ref_classes(&r, AclMode::Classes, &moved, UnixMillis(9), UnixMillis(9))
        .unwrap();
    assert!(m.changes.contains(&RefClassChange::Cleared {
        repo: r.clone(),
        r#ref: "refs/heads/main".into()
    }));
    assert!(m.changes.contains(&RefClassChange::Assigned {
        repo: r.clone(),
        r#ref: "refs/heads/release/1.0".into(),
        class: "b:3".into()
    }));
    let last = acl_deltas(&s).pop().unwrap();
    assert_eq!(last.ref_classes, m.changes);
    assert!(
        last.units
            .iter()
            .any(|u| matches!(u, AclUnit::RepoRefClass { class, .. } if class == "b:2"))
    );

    // Classes -> Repo: a transition. User grants on the repo's units go and
    // the repo is pending until a snapshot at or after the reset commits.
    let t = s
        .apply_ref_classes(
            &r,
            AclMode::Repo,
            &BTreeMap::new(),
            UnixMillis(20),
            UnixMillis(20),
        )
        .unwrap();
    assert!(t.mode_reset);
    assert_eq!(
        t.changes[0],
        RefClassChange::Mode {
            repo: r.clone(),
            mode: AclMode::Repo
        }
    );
    assert!(s.ref_classes(&r).unwrap().is_empty());
    assert_eq!(s.repo(&r).unwrap().unwrap().perm_state, PermState::Pending);
    assert!(
        granted_repos(&s, &u).is_empty(),
        "user class grant survived a reset"
    );
    let old = repo_snapshot("mono", 19, &[]);
    assert!(matches!(
        s.commit_perm_snapshot(&old, &ok_assessment(), None, UnixMillis(21))
            .unwrap(),
        SnapshotCommit::Stale { .. }
    ));
    let at = repo_snapshot("mono", 20, &[]);
    assert!(matches!(
        s.commit_perm_snapshot(&at, &ok_assessment(), None, UnixMillis(21))
            .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    assert_eq!(s.repo(&r).unwrap().unwrap().perm_state, PermState::Ok);

    // Repo mode with classes is refused; unknown repos too.
    let bad = s.apply_ref_classes(&r, AclMode::Repo, &moved, UnixMillis(22), UnixMillis(22));
    assert!(bad.is_err());
    assert!(
        s.apply_ref_classes(
            &key("nope"),
            AclMode::Classes,
            &moved,
            UnixMillis(22),
            UnixMillis(22)
        )
        .is_err()
    );
}

/// A ref batch that moves anything clears every tag class (reachability
/// may have shrunk) and the class of each deleted ref, before the ref
/// changes in outbox order.
#[test]
fn ref_moves_clear_tag_and_deleted_classes_first() {
    use crate::model::AclMode;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("mono"), UnixMillis(2)).unwrap();
    let r = key("mono");
    s.commit_ref_changes(
        &r,
        &batch(vec![
            set("refs/heads/main", None, Some(tip("refs/heads/main", 'a'))),
            set("refs/heads/old", None, Some(tip("refs/heads/old", 'a'))),
            set("refs/tags/v1", None, Some(tip("refs/tags/v1", 'a'))),
        ]),
    )
    .unwrap();
    let assign: BTreeMap<String, String> = [
        ("refs/heads/main".to_string(), "b:1".to_string()),
        ("refs/heads/old".to_string(), "b:1".to_string()),
        ("refs/tags/v1".to_string(), "t:x".to_string()),
    ]
    .into();
    s.apply_ref_classes(&r, AclMode::Classes, &assign, UnixMillis(5), UnixMillis(5))
        .unwrap();
    let before = s.pending_outbox(1000).unwrap().len();
    // A no-op batch clears nothing.
    s.commit_ref_changes(
        &r,
        &batch(vec![set(
            "refs/heads/main",
            Some(tip("refs/heads/main", 'a')),
            Some(tip("refs/heads/main", 'a')),
        )]),
    )
    .unwrap();
    assert_eq!(s.ref_classes(&r).unwrap().len(), 3);
    s.commit_ref_changes(
        &r,
        &batch(vec![
            set(
                "refs/heads/main",
                Some(tip("refs/heads/main", 'a')),
                Some(tip("refs/heads/main", 'b')),
            ),
            set("refs/heads/old", Some(tip("refs/heads/old", 'a')), None),
        ]),
    )
    .unwrap();
    let left = s.ref_classes(&r).unwrap();
    assert_eq!(
        left,
        [("refs/heads/main".to_string(), "b:1".to_string())].into()
    );
    let events = s.pending_outbox(1000).unwrap();
    let new: Vec<&OutboxEvent> = events[before..].iter().collect();
    assert!(
        matches!(new[0], OutboxEvent::Acl { delta, .. } if delta.ref_classes.len() == 2),
        "the clear must precede the ref changes: {new:?}"
    );
    assert!(new[1..].iter().all(|e| matches!(e, OutboxEvent::Ref(_))));
}

/// `suspend_grant` (deny evidence from a user listing, §18.5/§21.5):
/// suspends one (unit, subject) pair without touching the snapshot or
/// `perm_state`. It is owned by the user scope whose listing is the
/// evidence: a newer repo snapshot (the source the evidence contradicts)
/// never lifts it; a user snapshot at or after `since` does, an older one
/// does not; an unknown repo or a foreign owner is refused.
#[test]
fn suspend_grant_is_lifted_only_by_its_owner_scope() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Bbc);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    s.commit_perm_snapshot(
        &repo_snapshot("1", 100, &["alice", "bob"]),
        &ok,
        None,
        UnixMillis(100),
    )
    .unwrap();
    let unit = AclUnit::Repo { repo: key("1") };
    let epoch = s.acl_epoch().unwrap();
    let bob = Subject::Account("bob".into());
    let owner = SnapshotScope::User {
        account: HostAccount {
            host: host_id(),
            account: "bob".into(),
        },
    };
    assert!(
        s.suspend_grant(
            &owner,
            &key("1"),
            &bob,
            "user_listing",
            UnixMillis(151),
            UnixMillis(151)
        )
        .unwrap()
    );
    assert!(s.acl_epoch().unwrap() > epoch, "readers changed");
    assert_eq!(
        s.suspensions(&unit).unwrap(),
        vec![("account".to_string(), "bob".to_string())]
    );
    // Repeating it only advances `since`.
    assert!(
        !s.suspend_grant(
            &owner,
            &key("1"),
            &bob,
            "user_listing",
            UnixMillis(161),
            UnixMillis(161)
        )
        .unwrap()
    );
    assert_eq!(
        s.repo(&key("1")).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    // The repo sweep still grants bob: it does not lift the suspension.
    s.commit_perm_snapshot(
        &repo_snapshot("1", 500, &["alice", "bob"]),
        &ok,
        None,
        UnixMillis(500),
    )
    .unwrap();
    assert_eq!(s.suspensions(&unit).unwrap().len(), 1);
    // A user snapshot older than the evidence lifts nothing; a newer one
    // (the listing names the repo again) does.
    s.commit_perm_snapshot(
        &user_snapshot("bob", 160, &["1"]),
        &ok,
        None,
        UnixMillis(501),
    )
    .unwrap();
    assert_eq!(s.suspensions(&unit).unwrap().len(), 1);
    s.commit_perm_snapshot(
        &user_snapshot("bob", 600, &["1"]),
        &ok,
        None,
        UnixMillis(601),
    )
    .unwrap();
    assert!(s.suspensions(&unit).unwrap().is_empty());
    assert!(
        s.suspend_grant(&owner, &key("9"), &bob, "x", UnixMillis(1), UnixMillis(1))
            .is_err()
    );
    let foreign = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("other").unwrap(),
            account: "bob".into(),
        },
    };
    assert!(
        s.suspend_grant(&foreign, &key("1"), &bob, "x", UnixMillis(1), UnixMillis(1))
            .is_err()
    );
}

/// GitLab user rounds cover operator links and unexpired IdP links of the
/// host only (GL§7.8): an expired IdP link, a link on another host and an
/// unknown host are not counted.
#[test]
fn linked_accounts_are_operator_and_live_idp_links_of_the_host() {
    use crate::model::PrincipalId;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::GitLab);
    let other = HostId::new("h2").unwrap();
    s.upsert_host(
        &HostRecord {
            id: other.clone(),
            base_url: "https://other.example.test".into(),
            caps: HostCaps::defaults(HostKind::GitLab),
            guard_mode: GuardMode::FailClosed,
        },
        UnixMillis(1),
    )
    .unwrap();
    let p = |n: &str| PrincipalId(n.into());
    s.reconcile_operator_links(
        &[
            OperatorLink {
                principal: p("alice"),
                host: host_id(),
                account: "17".into(),
            },
            OperatorLink {
                principal: p("zed"),
                host: other.clone(),
                account: "99".into(),
            },
        ],
        UnixMillis(10),
    )
    .unwrap();
    s.assert_idp_link(
        &p("bob"),
        &host_id(),
        "23",
        UnixMillis(1_000),
        UnixMillis(1016),
        UnixMillis(10),
    )
    .unwrap();
    s.assert_idp_link(
        &p("carol"),
        &host_id(),
        "5",
        UnixMillis(100),
        UnixMillis(1017),
        UnixMillis(10),
    )
    .unwrap();
    assert_eq!(
        s.linked_accounts(&host_id(), UnixMillis(50)).unwrap(),
        vec!["17", "23", "5"]
    );
    // carol's link expired at 100: not covered, even before the expiry
    // sweep deletes it.
    assert_eq!(
        s.linked_accounts(&host_id(), UnixMillis(100)).unwrap(),
        vec!["17", "23"]
    );
    assert_eq!(
        s.linked_accounts(&other, UnixMillis(50)).unwrap(),
        vec!["99"]
    );
    assert!(
        s.linked_accounts(&HostId::new("nope").unwrap(), UnixMillis(50))
            .unwrap()
            .is_empty()
    );
}

/// TM-G8: a v7 store migrates to v8 (the `repo_sync_error` table), keeps
/// its data, and starts with no sync errors.
#[test]
fn v7_store_migrates_to_v8() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
        )
        .unwrap();
        for m in &schema::MIGRATIONS[..7] {
            c.execute_batch(m).unwrap();
        }
        c.execute("INSERT INTO schema_version (id, version) VALUES (1, 7)", [])
            .unwrap();
    }
    let s = Store::open(&path).unwrap();
    // To the current version (V8 and on).
    assert_eq!(s.schema_version().unwrap(), schema::CURRENT_VERSION);
    assert!(s.sync_errors().unwrap().is_empty());
}

/// F5 (perm-freshness): the IdP link order is kept in the store, so a
/// reopen (a restart) does not forget it. A v8 store migrates to v9 with
/// its links and no order. An older token changes nothing after a
/// reopen; a token issued at the same instant naming another account
/// unlinks until a later token; remaps and removal then re-add follow the
/// newest token (review M1).
#[test]
fn idp_link_order_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
        )
        .unwrap();
        for m in &schema::MIGRATIONS[..8] {
            c.execute_batch(m).unwrap();
        }
        c.execute("INSERT INTO schema_version (id, version) VALUES (1, 8)", [])
            .unwrap();
    }
    let p = crate::model::PrincipalId("oidc:a".into());
    let far = UnixMillis(10_000_000);
    let t = UnixMillis;
    let links =
        |s: &Store| -> Vec<String> { s.linked_accounts(&host_id(), UnixMillis(20)).unwrap() };
    {
        let mut s = Store::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), schema::CURRENT_VERSION);
        s.upsert_host(
            &HostRecord {
                id: host_id(),
                base_url: "https://h.example.test".into(),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
        assert_eq!(
            s.assert_idp_link(&p, &host_id(), "7", far, t(100), UnixMillis(10))
                .unwrap(),
            IdpLinkOutcome::Inserted
        );
        // The newer token drops the claim.
        assert_eq!(
            s.remove_idp_links(&p, &host_id(), t(200), UnixMillis(11))
                .unwrap(),
            1
        );
    }
    // A restart: the older, still-valid token comes back first.
    let mut s = Store::open(&path).unwrap();
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "7", far, t(100), UnixMillis(12))
            .unwrap(),
        IdpLinkOutcome::Older
    );
    assert!(links(&s).is_empty(), "an older token restored the link");
    // The same instant, another account: unlinked.
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "7", far, t(200), UnixMillis(13))
            .unwrap(),
        IdpLinkOutcome::TieConflict
    );
    assert!(links(&s).is_empty());
    // Review M1: the tie is not permanent. The next token (a later iat)
    // links again.
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "7", far, t(300), UnixMillis(14))
            .unwrap(),
        IdpLinkOutcome::Inserted
    );
    assert_eq!(links(&s), ["7"]);
    // An older removal does nothing.
    assert_eq!(
        s.remove_idp_links(&p, &host_id(), t(250), UnixMillis(15))
            .unwrap(),
        0
    );
    assert_eq!(links(&s), ["7"]);
    // Review M1: the IdP remaps the account (7 to 8): the newer token moves
    // the link; the older one cannot move it back.
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "8", far, t(400), UnixMillis(16))
            .unwrap(),
        IdpLinkOutcome::Inserted
    );
    assert_eq!(links(&s), ["8"]);
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "7", far, t(300), UnixMillis(17))
            .unwrap(),
        IdpLinkOutcome::Older
    );
    assert_eq!(links(&s), ["8"]);
    // Review M1: removal, then the same account re-added by a later token.
    assert_eq!(
        s.remove_idp_links(&p, &host_id(), t(500), UnixMillis(18))
            .unwrap(),
        1
    );
    assert!(links(&s).is_empty());
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "8", far, t(400), UnixMillis(19))
            .unwrap(),
        IdpLinkOutcome::Older,
        "an older token restored a removed link"
    );
    assert_eq!(
        s.assert_idp_link(&p, &host_id(), "8", far, t(600), UnixMillis(20))
            .unwrap(),
        IdpLinkOutcome::Inserted
    );
    assert_eq!(links(&s), ["8"]);
}

/// TM-G8: the sync-error row keeps `since` across retries, counts
/// attempts, alerts once per object, records only never-indexed refs as
/// `object_check`, refuses ids that are not git's, and goes in the
/// transaction of the next successful reconcile commit.
#[test]
fn sync_error_rows_record_and_clear() {
    let d = tempfile::tempdir().unwrap();
    let mut s = open_with_host(d.path(), HostKind::PlainGit);
    let k = key("r");
    s.upsert_repo(&meta("r"), UnixMillis(1)).unwrap();
    s.commit_ref_changes(
        &k,
        &batch(vec![TipUpdate {
            name: "refs/heads/main".into(),
            expected_old: None,
            new: Some(tip("refs/heads/main", 'a')),
            reason: None,
        }]),
    )
    .unwrap();
    let obj = "b".repeat(40);
    let adv: BTreeMap<String, String> = [("refs/heads/main".to_string(), "c".repeat(40))].into();
    let never = vec![
        ("refs/heads/main".to_string(), Some(oid('c'))),
        ("refs/heads/new".to_string(), Some(oid('c'))),
    ];
    let r1 = s
        .record_sync_error(&k, "hasDotgit", &obj, &adv, &never, UnixMillis(100))
        .unwrap();
    assert_eq!((r1.alerted, r1.attempts), (true, 1));
    let r2 = s
        .record_sync_error(&k, "hasDotgit", &obj, &adv, &never, UnixMillis(200))
        .unwrap();
    assert_eq!((r2.alerted, r2.attempts), (false, 2));
    let row = s.sync_error(&k).unwrap().unwrap();
    assert_eq!(
        (row.since, row.last_at, row.attempts),
        (UnixMillis(100), UnixMillis(200), 2)
    );
    assert_eq!(row.advertised, adv);
    assert_eq!(s.alert_count("object_check").unwrap(), 1);
    // Another object alerts again.
    let r3 = s
        .record_sync_error(&k, "hasDotgit", &"d".repeat(40), &adv, &[], UnixMillis(300))
        .unwrap();
    assert!(r3.alerted);
    // The stored ref is not dropped; the new one is.
    let dropped = s.dropped_refs(&k).unwrap();
    assert_eq!(
        dropped,
        vec![("refs/heads/new".to_string(), DropReason::ObjectCheck)]
    );
    for (id, o) in [
        ("has-dot", obj.as_str()),
        ("hasDotgit", "zz"),
        ("hasDotgit", &"g".repeat(40)),
    ] {
        let e = s
            .record_sync_error(&k, id, o, &adv, &[], UnixMillis(400))
            .unwrap_err();
        // R116 (R77 review LOW 2): the text is one of the store's fixed
        // forms, so a stored copy reads back as written.
        assert_eq!(
            withhold_legacy_error(e.to_string()),
            e.to_string(),
            "{id} {o}"
        );
    }
    // The other refusal's fixed text (unreachable: a map of strings
    // always serializes) reads back as written too.
    let enc = StoreError::InvalidUpdate("advertised refs could not be encoded".into());
    assert_eq!(withhold_legacy_error(enc.to_string()), enc.to_string());
    s.commit_reconcile(&k, &batch(vec![]), &BTreeMap::new(), None, None, None, 0)
        .unwrap();
    assert!(s.sync_error(&k).unwrap().is_none());
    assert!(s.sync_errors().unwrap().is_empty());
}

/// D37 (second leak review, MEDIUM 2): every move or delete records when
/// the tip left its commit; a commit left twice keeps the latest; the
/// record survives a reopen; the latest `TIP_LEFT_KEPT` per ref are kept.
#[test]
fn ref_tip_left_records_when_a_tip_left_its_commit() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let (k, m) = (key("1"), "refs/heads/main");
    let mut cur: Option<RefTip> = None;
    let mut mv = |s: &mut Store, new: Option<char>, at: i64| {
        let new = new.map(|c| tip(m, c));
        let mut b = batch(vec![set(m, cur.clone(), new.clone())]);
        b.observed_at = UnixMillis(at);
        s.commit_ref_changes(&k, &b).unwrap();
        cur = new;
    };
    for (c, at) in [
        (Some('a'), 10),
        (Some('b'), 20),
        (Some('c'), 30),
        (Some('a'), 40),
        (Some('d'), 50),
        (None, 60),
    ] {
        mv(&mut s, c, at);
    }
    let q = |c: char| (k.clone(), m.to_string(), oid(c).as_str().to_string());
    let want = vec![
        Some(UnixMillis(50)),
        Some(UnixMillis(30)),
        Some(UnixMillis(40)),
        Some(UnixMillis(60)),
        None,
    ];
    assert_eq!(
        s.tip_left_at(&[q('a'), q('b'), q('c'), q('d'), q('e')])
            .unwrap(),
        want
    );
    drop(s);
    let r = Store::open_read_only(&default_path(dir.path())).unwrap();
    assert_eq!(
        r.tip_left_at(&[q('a'), q('b'), q('c'), q('d'), q('e')])
            .unwrap(),
        want
    );
    drop(r);
    // Pruning: the oldest beyond the kept count go.
    let mut s = Store::open(&default_path(dir.path())).unwrap();
    let kept = schema::TIP_LEFT_KEPT;
    let mut cur: Option<RefTip> = None;
    for i in 0..(kept + 6) {
        let new =
            Some(RefTip::new(m, Oid::new(format!("{:040x}", 0x1000 + i)).unwrap(), None).unwrap());
        let mut b = batch(vec![set(m, cur.clone(), new.clone())]);
        b.observed_at = UnixMillis(1_000 + i);
        s.commit_ref_changes(&k, &b).unwrap();
        cur = new;
    }
    let n: i64 = s
        .conn
        .query_row(
            "SELECT COUNT(*) FROM ref_tip_left WHERE ref_name = ?1",
            [m],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, kept);
    let first = (k.clone(), m.to_string(), format!("{:040x}", 0x1000));
    let last = (
        k.clone(),
        m.to_string(),
        format!("{:040x}", 0x1000 + kept + 4),
    );
    assert_eq!(
        s.tip_left_at(&[first, last]).unwrap(),
        vec![None, Some(UnixMillis(1_000 + kept + 5))]
    );
}

/// F4 (perm-freshness): evidence taken in the same millisecond as a reset
/// or a deny may have read the state that just ended, so a tie is
/// withheld, at every site that compares them: a repo snapshot against
/// `perm_reset_at`, a user snapshot's grants against `perm_reset_at`, and
/// a good snapshot lifting a suspension against its `since`. One
/// millisecond later each goes through (a healthy sync waits one round at
/// most, never for good).
#[test]
fn ties_with_a_reset_or_a_deny_are_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gitea);
    let mut r = meta("r");
    r.visibility = Visibility::Public;
    s.upsert_repo(&r, UnixMillis(1)).unwrap();
    s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    let ok = ok_assessment();
    s.commit_perm_snapshot(
        &repo_snapshot("r", 100, &["alice"]),
        &ok,
        None,
        UnixMillis(100),
    )
    .unwrap();
    // t=500: a narrowing resets r.
    r.visibility = Visibility::Private;
    s.upsert_repo(&r, UnixMillis(500)).unwrap();
    // A repo snapshot from the same millisecond: stale.
    assert_eq!(
        s.commit_perm_snapshot(
            &repo_snapshot("r", 500, &["alice"]),
            &ok,
            None,
            UnixMillis(500)
        )
        .unwrap(),
        SnapshotCommit::Stale {
            committed_as_of: UnixMillis(500)
        }
    );
    assert_eq!(
        s.repo(&key("r")).unwrap().unwrap().perm_state,
        PermState::Pending
    );
    // A user snapshot from the same millisecond: its grant on r withheld.
    let tie = user_snapshot("bob", 500, &["r", "other"]);
    s.commit_perm_snapshot(&tie, &ok, None, UnixMillis(500))
        .unwrap();
    assert_eq!(granted_repos(&s, &tie), ["other"]);
    assert!(!s.current_snapshot(&tie.scope).unwrap().unwrap().complete);
    // One millisecond later both go through.
    assert!(matches!(
        s.commit_perm_snapshot(
            &repo_snapshot("r", 501, &["alice"]),
            &ok,
            None,
            UnixMillis(501)
        )
        .unwrap(),
        SnapshotCommit::Committed { .. }
    ));
    let later = user_snapshot("bob", 501, &["r", "other"]);
    s.commit_perm_snapshot(&later, &ok, None, UnixMillis(501))
        .unwrap();
    assert_eq!(granted_repos(&s, &later), ["other", "r"]);

    // A suspension whose deny evidence is from t=600: a good snapshot of
    // its scope from the same millisecond does not lift it.
    let unit = AclUnit::Repo { repo: key("r") };
    let alice = Subject::Account("alice".into());
    let owner = SnapshotScope::User {
        account: HostAccount {
            host: host_id(),
            account: "alice".into(),
        },
    };
    assert!(
        s.suspend_grant(
            &owner,
            &key("r"),
            &alice,
            "user_listing",
            UnixMillis(600),
            UnixMillis(600)
        )
        .unwrap()
    );
    s.commit_perm_snapshot(
        &user_snapshot("alice", 600, &["other"]),
        &ok,
        None,
        UnixMillis(600),
    )
    .unwrap();
    assert_eq!(
        s.suspensions(&unit).unwrap(),
        vec![("account".to_string(), "alice".to_string())],
        "a tie with the deny lifts nothing"
    );
    s.commit_perm_snapshot(
        &user_snapshot("alice", 601, &["other"]),
        &ok,
        None,
        UnixMillis(601),
    )
    .unwrap();
    assert!(
        s.suspensions(&unit).unwrap().is_empty(),
        "a later snapshot lifts it"
    );
}

// ---- R52: saved structures (acl_structure, repo_structure_hold) ----------

fn structure_store(dir: &std::path::Path) -> (Store, RepoKey, BTreeMap<String, String>) {
    let mut s = open_with_host(dir, HostKind::Gerrit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let assign = BTreeMap::from([("refs/heads/main".to_string(), "b:main".to_string())]);
    (s, k, assign)
}

/// Upgrading a v17 store preserves existing IdP links and their ordering.
#[test]
fn v17_links_start_without_operator_retirements() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version (id INTEGER PRIMARY KEY, version INTEGER NOT NULL)",
    )
    .unwrap();
    for migration in &schema::MIGRATIONS[..17] {
        c.execute_batch(migration).unwrap();
    }
    c.execute_batch("INSERT INTO schema_version VALUES (1, 17);
        INSERT INTO host (host_id, kind, base_url, caps_json) VALUES ('h1', 'gitea', 'https://example.test', '{}');
        INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
        VALUES ('oidc:old','h1','7','idp',10,1000);
        INSERT INTO idp_link_order (principal_id, host_id, issued_at, account_id)
        VALUES ('oidc:old','h1',10,'7');").unwrap();
    drop(c);
    let mut store = Store::open(&path).unwrap();
    let old = crate::model::PrincipalId("oidc:old".into());
    let h = HostId::new("h1").unwrap();
    assert_eq!(store.linked_accounts(&h, UnixMillis(100)).unwrap(), ["7"]);
    assert_eq!(
        store
            .assert_idp_link(
                &old,
                &h,
                "7",
                UnixMillis(1000),
                UnixMillis(9),
                UnixMillis(100)
            )
            .unwrap(),
        IdpLinkOutcome::Older
    );
    assert_eq!(
        store
            .assert_idp_link(
                &old,
                &h,
                "7",
                UnixMillis(1000),
                UnixMillis(11),
                UnixMillis(100)
            )
            .unwrap(),
        IdpLinkOutcome::Unchanged
    );
}

/// A hold predating the cause column remains an uninterrupted classes hold.
#[test]
fn v16_structure_hold_retains_its_age_and_classes_cause() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version (id INTEGER PRIMARY KEY, version INTEGER NOT NULL)",
    )
    .unwrap();
    for migration in &schema::MIGRATIONS[..16] {
        c.execute_batch(migration).unwrap();
    }
    c.execute("INSERT INTO schema_version VALUES (1, 16)", [])
        .unwrap();
    c.execute_batch("PRAGMA foreign_keys = ON;
        INSERT INTO host (host_id, kind, base_url, caps_json) VALUES ('h1', 'gerrit', 'https://example.test', '{}');
        INSERT INTO repo (repo_key, host_id, host_repo_id, repo_id, clone_url, visibility, discovered_at)
        VALUES ('h1:1', 'h1', '1', 'h1/1', 'https://example.test/1.git', 'private', 1);").unwrap();
    c.execute("INSERT INTO repo_structure_hold VALUES ('h1:1', 7, 10)", [])
        .unwrap();
    drop(c);
    let mut s = Store::open(&path).unwrap();
    let held: (i64, i64, String) = s
        .conn
        .query_row(
            "SELECT since, last_at, cause FROM repo_structure_hold WHERE repo_key = 'h1:1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(held, (7, 10, "classes".into()));
    for cause in [
        StructureHoldCause::ReachBudget,
        StructureHoldCause::ReachTimeout,
    ] {
        s.hold_structure_for(&key("1"), UnixMillis(11), cause)
            .unwrap();
        assert_eq!(
            s.structure_hold_counts().unwrap()["h1"],
            BTreeMap::from([(cause.as_str().to_owned(), 1)])
        );
        assert_eq!(
            s.structure_held_since(&key("1")).unwrap(),
            Some(UnixMillis(7))
        );
    }
}

/// behind-day: the ref state carries a structure hold's first start, kept
/// across later holds of any cause, and none once the hold ends; the
/// serve role dates the behind signal by it, so no later sweep may move it.
#[test]
fn ref_state_carries_the_structure_hold_start() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, k, assign) = structure_store(dir.path());
    assert_eq!(s.ref_state().unwrap()[&k].structure_held_since, None);
    s.hold_structure(&k, UnixMillis(7)).unwrap();
    for (at, cause) in [
        (UnixMillis(9), StructureHoldCause::ReachBudget),
        (UnixMillis(11), StructureHoldCause::Classes),
    ] {
        s.hold_structure_for(&k, at, cause).unwrap();
        assert_eq!(
            s.ref_state().unwrap()[&k].structure_held_since,
            Some(UnixMillis(7))
        );
    }
    s.apply_ref_classes_persisted(
        &k,
        crate::model::AclMode::Classes,
        &assign,
        &BTreeMap::new(),
        UnixMillis(12),
        UnixMillis(12),
        Some(&rec("{\"a\":1}")),
    )
    .unwrap();
    assert_eq!(s.ref_state().unwrap()[&k].structure_held_since, None);
    s.hold_structure(&k, UnixMillis(20)).unwrap();
    assert_eq!(
        s.ref_state().unwrap()[&k].structure_held_since,
        Some(UnixMillis(20))
    );
}

/// The separate serve role can open the migrated file before a sync role
/// ever loads saved structures. At that point a v1 layout must already be gone.
#[test]
fn migration_revokes_obsolete_gerrit_permissions_before_the_first_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    let (mut writer, project, assign) = structure_store(dir.path());
    writer.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    writer
        .apply_ref_classes_persisted(
            &project,
            crate::model::AclMode::Classes,
            &assign,
            &BTreeMap::new(),
            UnixMillis(2),
            UnixMillis(2),
            Some(&rec("{}")),
        )
        .unwrap();
    writer
        .commit_perm_snapshot(
            &repo_snapshot("1", 3, &[]),
            &ok_assessment(),
            None,
            UnixMillis(3),
        )
        .unwrap();
    let mut user = user_snapshot("alice", 4, &["other"]);
    user.grants.push(class_grant("alice", "1", "b:main"));
    writer
        .commit_perm_snapshot(&user, &ok_assessment(), None, UnixMillis(4))
        .unwrap();
    assert_eq!(granted_repos(&writer, &user), ["1", "other"]);
    let before = writer.acl_epoch().unwrap();
    writer
        .conn
        .execute_batch(
            "DROP TABLE perm_deny_pending;
             DROP TABLE enrolled_link;
             DROP TABLE enrolled_principal;
             DROP TABLE enrolled_id;
             DROP TABLE enrolled_tombstone;
             DROP TABLE enrolled_audit;
             DROP TABLE enroll_meta;
             DROP TABLE idp_link_retirement;
             ALTER TABLE repo_structure_hold DROP COLUMN cause;
             ALTER TABLE schedule DROP COLUMN confirmed_at;
             UPDATE schema_version SET version = 16",
        )
        .unwrap();
    drop(writer);
    drop(Store::open(&path).unwrap());
    let reader = Store::open_read_only(&path).unwrap();
    assert_eq!(granted_repos(&reader, &user), ["other"]);
    assert!(reader.ref_classes(&project).unwrap().is_empty());
    assert_eq!(
        reader.repo(&project).unwrap().unwrap().perm_state,
        PermState::Pending
    );
    assert!(reader.acl_epoch().unwrap() > before);
}

/// A user snapshot that finished after invalidation may have collected its
/// evidence before it. Preserve its independent grant on another project.
#[test]
fn a_late_gerrit_snapshot_cannot_restore_obsolete_layout_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, project, _) = structure_store(dir.path());
    s.upsert_repo(&meta("other"), UnixMillis(1)).unwrap();
    let mut stale = user_snapshot("alice", 30, &["other"]);
    let mut g = class_grant("alice", "1", "class");
    g.evidence_as_of = Some(UnixMillis(19));
    stale.grants.push(g);
    s.invalidate_gerrit_layout(&project, UnixMillis(20))
        .unwrap();
    let outcome = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 20, &[]),
            &ok_assessment(),
            None,
            UnixMillis(30),
        )
        .unwrap();
    assert!(matches!(outcome, SnapshotCommit::Stale { .. }));
    s.commit_perm_snapshot(&stale, &ok_assessment(), None, UnixMillis(31))
        .unwrap();
    assert_eq!(granted_repos(&s, &stale), ["other"]);
}

fn rec(json: &str) -> StructureRecord {
    StructureRecord {
        version: 1,
        json: json.into(),
    }
}

fn saved(s: &mut Store) -> Vec<(String, UnixMillis)> {
    s.acl_structures(&host_id())
        .unwrap()
        .into_iter()
        .map(|r| (r.json, r.saved_at))
        .collect()
}

/// The structure is written in the class rows' transaction: a write that
/// fails leaves neither; a successful one saves both and ends a hold.
#[test]
fn a_structure_is_saved_with_its_class_rows_or_not_at_all() {
    use crate::model::AclMode;
    let dir = tempfile::tempdir().unwrap();
    let (mut s, k, assign) = structure_store(dir.path());
    s.hold_structure(&k, UnixMillis(1)).unwrap();
    // An invalid class id fails the whole write.
    let bad = BTreeMap::from([("refs/heads/main".to_string(), String::new())]);
    assert!(
        s.apply_ref_classes_persisted(
            &k,
            AclMode::Classes,
            &bad,
            &BTreeMap::new(),
            UnixMillis(2),
            UnixMillis(2),
            Some(&rec("{\"a\":1}")),
        )
        .is_err()
    );
    assert!(saved(&mut s).is_empty());
    assert!(s.structure_held_since(&k).unwrap().is_some());
    s.apply_ref_classes_persisted(
        &k,
        AclMode::Classes,
        &assign,
        &BTreeMap::new(),
        UnixMillis(3),
        UnixMillis(3),
        Some(&rec("{\"a\":1}")),
    )
    .unwrap();
    assert_eq!(saved(&mut s), vec![("{\"a\":1}".into(), UnixMillis(3))]);
    assert_eq!(s.ref_classes(&k).unwrap(), assign);
    assert_eq!(s.structure_held_since(&k).unwrap(), None, "the hold ended");
    // Review L2: an unchanged structure is not rewritten.
    s.apply_ref_classes_persisted(
        &k,
        AclMode::Classes,
        &assign,
        &BTreeMap::new(),
        UnixMillis(4),
        UnixMillis(4),
        Some(&rec("{\"a\":1}")),
    )
    .unwrap();
    assert_eq!(saved(&mut s), vec![("{\"a\":1}".into(), UnixMillis(3))]);
    s.apply_ref_classes_persisted(
        &k,
        AclMode::Classes,
        &assign,
        &BTreeMap::new(),
        UnixMillis(5),
        UnixMillis(5),
        Some(&rec("{\"a\":2}")),
    )
    .unwrap();
    assert_eq!(saved(&mut s), vec![("{\"a\":2}".into(), UnixMillis(5))]);
}

/// A restore drops every saved structure and every structure hold (they
/// described the old layout); a gone repo keeps neither (review L7).
#[test]
fn a_restore_or_a_gone_repo_drops_saved_structures_and_holds() {
    use crate::model::AclMode;
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    let (mut s, k, assign) = structure_store(dir.path());
    s.apply_ref_classes_persisted(
        &k,
        AclMode::Classes,
        &assign,
        &BTreeMap::new(),
        UnixMillis(2),
        UnixMillis(2),
        Some(&rec("{}")),
    )
    .unwrap();
    s.hold_structure(&k, UnixMillis(3)).unwrap();
    assert_eq!(saved(&mut s).len(), 1);
    drop(s);
    let copy = dir.path().join("copy.sqlite");
    std::fs::copy(&path, &copy).unwrap();

    let mut s = Store::open(&path).unwrap();
    s.set_repo_state(&k, RepoState::Gone, "", UnixMillis(4))
        .unwrap();
    assert!(saved(&mut s).is_empty(), "a gone repo kept its structure");
    assert_eq!(s.structure_held_since(&k).unwrap(), None);

    super::mark_restore_pending(&copy, UnixMillis(5)).unwrap();
    let mut r = Store::open(&copy).unwrap();
    assert!(r.reset_on_open().is_some());
    assert!(saved(&mut r).is_empty(), "a restore kept a structure");
    assert_eq!(r.structure_held_since(&k).unwrap(), None);
}

/// R49 review L4: a sync hold's `since` is kept while its cause is
/// unchanged and restarts when the cause changes, through either writer
/// (`set_sync_hold`, and the ref-cap hold in `commit_reconcile`); a
/// reconcile without a hold ends it.
#[test]
fn a_sync_holds_since_restarts_on_a_cause_change() {
    let maint = StoredHoldCause::Known(SyncHoldCause::HostMaintenance);
    let ref_cap = StoredHoldCause::Known(SyncHoldCause::RefCap);
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let hold = |s: &Store| s.ref_state().unwrap()[&k].sync_hold;
    let at = |t: i64| RefBatch {
        observed_at: UnixMillis(t),
        ..batch(vec![])
    };
    s.set_sync_hold(&k, SyncHoldCause::HostMaintenance, UnixMillis(5))
        .unwrap();
    s.set_sync_hold(&k, SyncHoldCause::HostMaintenance, UnixMillis(6))
        .unwrap();
    assert_eq!(hold(&s), Some((maint, UnixMillis(5))));
    let cap = Some(SyncHoldCause::RefCap);
    s.commit_reconcile(&k, &at(20), &BTreeMap::new(), None, None, cap, 0)
        .unwrap();
    assert_eq!(hold(&s), Some((ref_cap, UnixMillis(20))));
    s.commit_reconcile(&k, &at(30), &BTreeMap::new(), None, None, cap, 0)
        .unwrap();
    assert_eq!(hold(&s), Some((ref_cap, UnixMillis(20))));
    s.set_sync_hold(&k, SyncHoldCause::HostMaintenance, UnixMillis(40))
        .unwrap();
    assert_eq!(hold(&s), Some((maint, UnixMillis(40))));
    s.commit_reconcile(&k, &at(50), &BTreeMap::new(), None, None, None, 0)
        .unwrap();
    assert_eq!(hold(&s), None);
}

/// R117: each reconcile commit stores the advertisement's count of
/// unnameable refs with its tips (`since` kept while some remain), and a
/// commit with none removes it.
#[test]
fn unnameable_refs_are_counted_with_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    let n = |s: &Store| s.ref_state().unwrap()[&k].unnameable;
    let since = |s: &Store| -> Option<i64> {
        s.conn
            .query_row(
                "SELECT since FROM repo_unnameable WHERE repo_key = ?1",
                [k.encode()],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
    };
    let at = |t: i64| RefBatch {
        observed_at: UnixMillis(t),
        ..batch(vec![])
    };
    assert_eq!(n(&s), 0);
    s.commit_reconcile(&k, &at(20), &BTreeMap::new(), None, None, None, 3)
        .unwrap();
    assert_eq!((n(&s), since(&s)), (3, Some(20)));
    s.commit_reconcile(&k, &at(30), &BTreeMap::new(), None, None, None, 2)
        .unwrap();
    assert_eq!((n(&s), since(&s)), (2, Some(20)));
    s.commit_reconcile(&k, &at(40), &BTreeMap::new(), None, None, None, 0)
        .unwrap();
    assert_eq!((n(&s), since(&s)), (0, None));
}

// ---- R55: outbox rows of a newer release ---------------------------------

/// A raw outbox row as a newer release could write it.
fn raw_outbox(s: &Store, kind: &str, tag: &str, payload: &str) -> u64 {
    let id = *blake3::hash(format!("r55/{tag}").as_bytes()).as_bytes();
    s.conn
        .execute(
            "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES (?1, ?2, ?3, 1)",
            params![kind, id.to_vec(), payload],
        )
        .unwrap();
    s.conn.last_insert_rowid() as u64
}

/// Every column of every undelivered row, to show held rows untouched.
fn outbox_rows(s: &Store, seqs: &[u64]) -> Vec<String> {
    seqs.iter()
        .map(|q| {
            s.conn
                .query_row(
                    "SELECT kind, hex(event_id), repo_key, ref_name, generation, payload_json, created_at, delivered_at FROM outbox WHERE seq = ?1",
                    params![*q as i64],
                    |r| {
                        Ok(format!(
                            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                        ))
                    },
                )
                .unwrap()
        })
        .collect()
}

#[derive(Default)]
struct SeqSink(Mutex<Vec<u64>>);
impl RefChangeSink for SeqSink {
    fn deliver(&self, batch: &[RefChange]) -> anyhow::Result<()> {
        self.0.lock().unwrap().extend(batch.iter().map(|c| c.seq));
        Ok(())
    }
}

/// R55: rows a newer release wrote (a repo-event kind this build does not
/// know, a new variant inside a known kind, an outer kind the schema's
/// `CHECK` would refuse) are left undelivered in place, never an error;
/// the known rows around them are delivered in `seq` order; the held rows
/// survive delivery, retention and later passes byte for byte.
#[test]
fn rows_of_a_newer_release_are_held_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    s.commit_ref_changes(
        &k,
        &batch(vec![set(
            "refs/heads/a",
            None,
            Some(tip("refs/heads/a", 'a')),
        )]),
    )
    .unwrap();
    let known_before = s.pending_outbox(100).unwrap();
    let ref_payload: String = s
        .conn
        .query_row(
            "SELECT payload_json FROM outbox WHERE kind = 'ref' ORDER BY seq LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // A repo event of a kind this build does not know.
    let h1 = raw_outbox(
        &s,
        "repo",
        "repo",
        &format!(
            r#"{{"kind":"unquarantined","repo":{},"extra":1}}"#,
            serde_json::to_string(&k).unwrap()
        ),
    );
    // A ref event whose change cause is a variant this build does not know.
    let mut v: serde_json::Value = serde_json::from_str(&ref_payload).unwrap();
    v["cause"] = "teleport".into();
    let h2 = raw_outbox(&s, "ref", "ref", &v.to_string());
    // An outer kind the `CHECK` refuses (a newer schema would allow it).
    s.conn
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    let h3 = raw_outbox(&s, "sbom", "sbom", r#"{"anything":true}"#);
    s.conn
        .pragma_update(None, "ignore_check_constraints", false)
        .unwrap();
    // A known event after the held ones.
    s.commit_ref_changes(
        &k,
        &batch(vec![set(
            "refs/heads/b",
            None,
            Some(tip("refs/heads/b", 'b')),
        )]),
    )
    .unwrap();
    let held = [h1, h2, h3];
    let before = outbox_rows(&s, &held);

    // `pending_outbox` skips them and returns the known rows in order.
    let pending: Vec<u64> = s
        .pending_outbox(100)
        .unwrap()
        .iter()
        .map(OutboxEvent::seq)
        .collect();
    assert_eq!(pending.len(), known_before.len() + 1);
    assert!(pending.windows(2).all(|w| w[0] < w[1]));
    assert!(
        pending.last().unwrap() > &h3,
        "the known row after them is pending"
    );

    let refs = SeqSink::default();
    let repos = Rec::<RepoEvent>(Mutex::new(Vec::new()));
    let acl = Rec::<AclDelta>(Mutex::new(Vec::new()));
    let sinks = Sinks {
        refs: &refs,
        repos: &repos,
        acl: &acl,
    };
    // A batch limit of 1: the pass walks past every held row.
    let d = s.dispatch_pass(&sinks, 1, UnixMillis(20)).unwrap();
    assert_eq!(d.acked, pending.len());
    let last_ref = *refs.0.lock().unwrap().last().unwrap();
    assert!(
        last_ref > h3,
        "the ref row after the held rows is delivered"
    );
    assert_eq!(
        d.held,
        vec![
            HeldRows {
                label: "ref".into(),
                reason: HeldReason::NewerPayload,
                first_seq: h2,
                count: 1
            },
            HeldRows {
                label: "repo/unquarantined".into(),
                reason: HeldReason::NewerPayload,
                first_seq: h1,
                count: 1
            },
            HeldRows {
                label: "sbom".into(),
                reason: HeldReason::UnknownKind,
                first_seq: h3,
                count: 1
            },
        ]
    );
    assert_eq!(
        s.outbox_backlog().unwrap(),
        3,
        "only the held rows are pending"
    );
    assert_eq!(outbox_rows(&s, &held), before, "held rows untouched");
    // Retention deletes delivered rows only.
    assert!(s.prune_delivered(UnixMillis(i64::MAX)).unwrap() > 0);
    assert_eq!(
        outbox_rows(&s, &held),
        before,
        "held rows survive retention"
    );
    // Later passes hold them again and deliver nothing twice.
    let again = s.dispatch_pass(&sinks, 512, UnixMillis(30)).unwrap();
    assert_eq!(again.acked, 0);
    assert_eq!(again.held, d.held);
    assert_eq!(s.dispatch_once(&sinks, 512, UnixMillis(31)).unwrap(), 0);
    assert_eq!(outbox_rows(&s, &held), before);
}

/// R55: a row no release writes (a known kind whose payload is not JSON, an
/// event id of the wrong length, a ref payload whose id differs from the
/// row's) is store damage: it stays fatal, names its `seq`, and nothing of
/// its batch is delivered.
#[test]
fn a_corrupt_row_of_a_known_kind_stays_fatal() {
    for case in ["not_json", "short_id", "id_mismatch"] {
        let dir = tempfile::tempdir().unwrap();
        let s = open_with_host(dir.path(), HostKind::PlainGit);
        let mut s = s;
        s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
        s.commit_ref_changes(
            &key("1"),
            &batch(vec![set(
                "refs/heads/a",
                None,
                Some(tip("refs/heads/a", 'a')),
            )]),
        )
        .unwrap();
        let seq = match case {
            "not_json" => raw_outbox(&s, "repo", case, r#"{"kind":"gone","repo"#),
            "short_id" => {
                s.conn
                    .execute(
                        "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES ('acl', x'0102', '{}', 1)",
                        [],
                    )
                    .unwrap();
                s.conn.last_insert_rowid() as u64
            }
            _ => {
                let p: String = s
                    .conn
                    .query_row(
                        "SELECT payload_json FROM outbox WHERE kind = 'ref'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                raw_outbox(&s, "ref", case, &p)
            }
        };
        let backlog = s.outbox_backlog().unwrap();
        let refs = SeqSink::default();
        let repos = Rec::<RepoEvent>(Mutex::new(Vec::new()));
        let acl = Rec::<AclDelta>(Mutex::new(Vec::new()));
        let sinks = Sinks {
            refs: &refs,
            repos: &repos,
            acl: &acl,
        };
        let err = s.dispatch_pass(&sinks, 512, UnixMillis(20)).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(
                err.downcast_ref::<StoreError>(),
                Some(StoreError::Corrupt(_))
            ),
            "{case}: {msg}"
        );
        assert!(msg.contains(&format!("outbox {seq}:")), "{case}: {msg}");
        assert!(
            !msg.contains("\"kind\":\"gone\""),
            "{case}: no payload text: {msg}"
        );
        assert!(refs.0.lock().unwrap().is_empty(), "{case}");
        assert!(repos.0.lock().unwrap().is_empty(), "{case}");
        assert_eq!(s.outbox_backlog().unwrap(), backlog, "{case}");
        assert!(s.pending_outbox(100).is_err(), "{case}");
    }
}

/// R55 writer invariant: every row the store writes to the outbox, of each
/// kind, has a 32-byte `event_id` and a JSON `payload_json`. A build since
/// R55 stops on a row without them (`decode_outbox_row`), so a release that
/// changes either must bump the schema.
#[test]
fn every_written_outbox_row_has_a_32_byte_id_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::Gerrit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    s.commit_ref_changes(
        &key("1"),
        &batch(vec![set(
            "refs/heads/a",
            None,
            Some(tip("refs/heads/a", 'a')),
        )]),
    )
    .unwrap();
    s.set_repo_state(&key("1"), RepoState::Unsynced, "x", UnixMillis(2))
        .unwrap();
    let mut st = s
        .conn
        .prepare("SELECT kind, length(event_id), json_valid(payload_json) FROM outbox")
        .unwrap();
    let rows: Vec<(String, i64, i64)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for k in ["ref", "repo", "acl"] {
        assert!(
            rows.iter().any(|r| r.0 == k),
            "a {k} row was written: {rows:?}"
        );
    }
    for r in &rows {
        assert_eq!((r.1, r.2), (32, 1), "{r:?}");
    }
    assert!(s.pending_outbox(1000).unwrap().len() == rows.len());
}

/// R68: `outbox_counts` (the operator's `lf_outbox_pending` and
/// `lf_outbox_held`) splits the undelivered rows as the dispatcher does:
/// known rows are pending; R55's raw-SQL rows of a newer release (an unknown
/// repo event kind, an unknown change cause, an unknown outer kind) are
/// held; a damaged row is pending, never counted as drained. Delivery takes
/// the pending count to 0 and leaves the held count, as retention does.
#[test]
fn outbox_counts_split_pending_and_held_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    assert_eq!(s.outbox_counts().unwrap(), OutboxCounts::default());
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    s.commit_ref_changes(
        &k,
        &batch(vec![set(
            "refs/heads/a",
            None,
            Some(tip("refs/heads/a", 'a')),
        )]),
    )
    .unwrap();
    let known = s.outbox_backlog().unwrap();
    assert!(known >= 2, "a repo event and a ref event");
    assert_eq!(
        s.outbox_counts().unwrap(),
        OutboxCounts {
            pending: known,
            held: 0
        }
    );
    let ref_payload: String = s
        .conn
        .query_row(
            "SELECT payload_json FROM outbox WHERE kind = 'ref' ORDER BY seq LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    raw_outbox(
        &s,
        "repo",
        "repo",
        &format!(
            r#"{{"kind":"unquarantined","repo":{},"extra":1}}"#,
            serde_json::to_string(&k).unwrap()
        ),
    );
    let mut v: serde_json::Value = serde_json::from_str(&ref_payload).unwrap();
    v["cause"] = "teleport".into();
    raw_outbox(&s, "ref", "ref", &v.to_string());
    s.conn
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    raw_outbox(&s, "sbom", "sbom", r#"{"anything":true}"#);
    s.conn
        .pragma_update(None, "ignore_check_constraints", false)
        .unwrap();
    assert_eq!(
        s.outbox_counts().unwrap(),
        OutboxCounts {
            pending: known,
            held: 3
        }
    );
    // A damaged row (an id no release writes) is undelivered and not held.
    s.conn
        .execute(
            "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES ('acl', x'0102', '{}', 1)",
            [],
        )
        .unwrap();
    let damaged = s.conn.last_insert_rowid();
    assert_eq!(
        s.outbox_counts().unwrap(),
        OutboxCounts {
            pending: known + 1,
            held: 3
        }
    );
    // R68 review L2: the decode is capped, oldest rows first. Rows past
    // the cap count as pending, so the sum stays exact, pending never
    // reads lower than it is, and held never higher.
    let total = known + 4;
    for (cap, held) in [
        (0, 0),
        (known, 0),
        (known + 2, 2),
        (known + 3, 3),
        (total, 3),
    ] {
        assert_eq!(
            s.outbox_counts_capped(cap).unwrap(),
            OutboxCounts {
                pending: total - held,
                held
            },
            "cap {cap}"
        );
    }
    s.conn
        .execute("DELETE FROM outbox WHERE seq = ?1", params![damaged])
        .unwrap();

    let refs = SeqSink::default();
    let repos = Rec::<RepoEvent>(Mutex::new(Vec::new()));
    let acl = Rec::<AclDelta>(Mutex::new(Vec::new()));
    let sinks = Sinks {
        refs: &refs,
        repos: &repos,
        acl: &acl,
    };
    let d = s.dispatch_pass(&sinks, 1, UnixMillis(20)).unwrap();
    assert_eq!(d.acked as u64, known);
    let drained = OutboxCounts {
        pending: 0,
        held: 3,
    };
    assert_eq!(s.outbox_counts().unwrap(), drained);
    assert_eq!(
        d.held.iter().map(|h| h.count).sum::<u64>(),
        drained.held,
        "the gauge and the dispatcher's report agree"
    );
    s.prune_delivered(UnixMillis(i64::MAX)).unwrap();
    assert_eq!(s.outbox_counts().unwrap(), drained);
    // The read-only open the operator listener uses sees the same.
    drop(s);
    let ro = Store::open_read_only(&default_path(dir.path())).unwrap();
    assert_eq!(ro.outbox_counts().unwrap(), drained);
}

/// R68 review L1: a `repo_sync_hold.cause` this build does not know (a
/// newer release's) reads as `Unknown`, never as a known cause.
#[test]
fn an_unknown_sync_hold_cause_reads_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open_with_host(dir.path(), HostKind::PlainGit);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    let k = key("1");
    for (cause, want) in [
        (
            "host_maintenance",
            StoredHoldCause::Known(SyncHoldCause::HostMaintenance),
        ),
        ("ref_cap", StoredHoldCause::Known(SyncHoldCause::RefCap)),
        ("hidden_ref_cap", StoredHoldCause::Unknown),
        ("", StoredHoldCause::Unknown),
    ] {
        s.conn
            .execute(
                "INSERT INTO repo_sync_hold (repo_key, cause, since) VALUES (?1, ?2, 7)
                 ON CONFLICT(repo_key) DO UPDATE SET cause = excluded.cause",
                params![k.encode(), cause],
            )
            .unwrap();
        assert_eq!(
            s.ref_state().unwrap()[&k].sync_hold,
            Some((want, UnixMillis(7))),
            "{cause:?}"
        );
    }
}

// ---- R115 (c): pending deny keys (M3, N2, N5) ---------------------------

fn mass_deny() -> Assessment {
    assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            deny_transitions: 6,
            ..Default::default()
        },
    )
}

/// A store with repo "1" granted to a, b, c, d at as_of 100.
fn pending_fixture(dir: &Path) -> Store {
    let mut s = open_with_host(dir, HostKind::Bbc);
    s.upsert_repo(&meta("1"), UnixMillis(1)).unwrap();
    s.commit_perm_snapshot(
        &repo_snapshot("1", 100, &["a", "b", "c", "d"]),
        &ok_assessment(),
        None,
        UnixMillis(2),
    )
    .unwrap();
    s
}

fn readers(s: &Store) -> Vec<String> {
    let mut v: Vec<String> = s
        .current_snapshot(&SnapshotScope::Repo { repo: key("1") })
        .unwrap()
        .unwrap()
        .grants
        .iter()
        .map(|g| g.subject.id_str().to_string())
        .collect();
    v.sort();
    v
}

fn suspended(s: &Store) -> Vec<String> {
    s.suspensions(&AclUnit::Repo { repo: key("1") })
        .unwrap()
        .into_iter()
        .map(|(_, id)| id)
        .collect()
}

/// Item 22 (store half): a mass-deny batch records its deny keys; the
/// first agreeing re-read keeps the pending grants in the snapshot and
/// suspended (N2); the second confirms them destructively; a re-grant
/// drops its key and lifts its suspension. The batch's own sweep row is
/// finished and suspect (H1).
#[test]
fn a_mass_deny_batch_is_confirmed_by_two_agreeing_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    let (sweep, n) = s
        .commit_suspect_batch(
            &host_id(),
            "sync",
            &[repo_snapshot("1", 200, &["a"])],
            &mass_deny(),
            UnixMillis(150),
            2,
            UnixMillis(3),
        )
        .unwrap();
    assert_eq!(n, 3, "b, c and d are pending");
    assert_eq!(suspended(&s), ["b", "c", "d"]);
    let (suspect, finished): (bool, Option<i64>) = s
        .conn
        .query_row(
            "SELECT suspect, finished_at FROM sweep WHERE sweep_id = ?1",
            params![sweep],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        suspect && finished.is_some(),
        "its own row, finished and suspect"
    );
    // First agreeing read; b is granted again.
    let c = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 300, &["a", "b"]),
            &ok_assessment(),
            None,
            UnixMillis(4),
        )
        .unwrap();
    assert!(matches!(c, SnapshotCommit::Committed { .. }));
    assert_eq!(
        readers(&s),
        ["a", "b", "c", "d"],
        "pending grants kept (N2)"
    );
    assert_eq!(
        suspended(&s),
        ["c", "d"],
        "b lifted, c and d still suspended"
    );
    assert_eq!(s.deny_pending(&key("1")).unwrap().len(), 2);
    // Second agreeing read: confirmed.
    s.commit_perm_snapshot(
        &repo_snapshot("1", 400, &["a", "b"]),
        &ok_assessment(),
        None,
        UnixMillis(5),
    )
    .unwrap();
    assert_eq!(readers(&s), ["a", "b"], "confirmed: destroyed");
    assert!(suspended(&s).is_empty());
    assert!(s.deny_pending(&key("1")).unwrap().is_empty());
}

/// N2: a credential-failure batch records no pending keys (its
/// observation says nothing about the repo's readers). Mutation: "record
/// pending keys for a credential-failure batch".
#[test]
fn a_credential_failure_batch_records_no_pending_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    for a in [
        assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                deny_transitions: 6,
                own_credential_failure: true,
                ..Default::default()
            },
        ),
        assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                own_credential_failure: true,
                ..Default::default()
            },
        ),
    ] {
        let (_, n) = s
            .commit_suspect_batch(
                &host_id(),
                "sync",
                &[repo_snapshot("1", 200, &[])],
                &a,
                UnixMillis(150),
                2,
                UnixMillis(3),
            )
            .unwrap();
        assert_eq!(n, 0);
    }
    assert!(s.deny_pending_repos(&host_id()).unwrap().is_empty());
}

/// N5 and the confirm commit's transaction: a fault inside either leaves
/// all of it or none of it.
#[test]
fn a_fault_inside_the_suspect_batch_or_the_confirm_commit_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    let sweeps = |s: &Store| -> i64 {
        s.conn
            .query_row("SELECT COUNT(*) FROM sweep", [], |r| r.get(0))
            .unwrap()
    };
    let before = sweeps(&s);
    deny_pending::FAIL_AT.with(|f| f.set(Some("suspect_batch")));
    assert!(
        s.commit_suspect_batch(
            &host_id(),
            "sync",
            &[repo_snapshot("1", 200, &["a"])],
            &mass_deny(),
            UnixMillis(150),
            2,
            UnixMillis(3),
        )
        .is_err()
    );
    deny_pending::FAIL_AT.with(|f| f.set(None));
    assert_eq!(sweeps(&s), before, "no sweep row left behind (N5)");
    assert!(suspended(&s).is_empty());
    assert!(s.deny_pending(&key("1")).unwrap().is_empty());
    // Now for real, then one agreement, then a fault in the confirming one.
    s.commit_suspect_batch(
        &host_id(),
        "sync",
        &[repo_snapshot("1", 200, &["a"])],
        &mass_deny(),
        UnixMillis(150),
        2,
        UnixMillis(3),
    )
    .unwrap();
    s.commit_perm_snapshot(
        &repo_snapshot("1", 300, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(4),
    )
    .unwrap();
    deny_pending::FAIL_AT.with(|f| f.set(Some("observe_pending")));
    assert!(
        s.commit_perm_snapshot(
            &repo_snapshot("1", 400, &["a"]),
            &ok_assessment(),
            None,
            UnixMillis(5),
        )
        .is_err()
    );
    deny_pending::FAIL_AT.with(|f| f.set(None));
    assert_eq!(readers(&s), ["a", "b", "c", "d"], "nothing destroyed");
    assert_eq!(suspended(&s), ["b", "c", "d"], "nothing lifted");
    assert_eq!(s.deny_pending(&key("1")).unwrap().len(), 3, "still pending");
}

/// The agreements recorded for subject `id`'s pending key on repo "1".
fn agreements_of(s: &Store, id: &str) -> i64 {
    s.conn
        .query_row(
            "SELECT agreements FROM perm_deny_pending WHERE repo_key = ?1 AND subject_id = ?2",
            params![key("1").encode(), id],
            |r| r.get(0),
        )
        .unwrap()
}

/// The suspect batch of the pending tests: repo "1" read at `as_of` 200
/// granting only a, so b, c and d are pending.
fn suspect_200(s: &mut Store) {
    s.commit_suspect_batch(
        &host_id(),
        "sync",
        &[repo_snapshot("1", 200, &["a"])],
        &mass_deny(),
        UnixMillis(150),
        2,
        UnixMillis(3),
    )
    .unwrap();
}

/// (c) review LOW-2: an agreement counts only from a read not older than
/// the key's last observation (the suspect read, then each agreeing read):
/// a read that began before the suspect batch never agrees with it.
/// Mutation: "count every non-suspect commit".
#[test]
fn an_agreement_never_counts_from_a_read_older_than_the_last_observation() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    suspect_200(&mut s);
    // Newer than the committed snapshot (100), older than the suspect read.
    let c = s
        .commit_perm_snapshot(
            &repo_snapshot("1", 150, &["a"]),
            &ok_assessment(),
            None,
            UnixMillis(4),
        )
        .unwrap();
    assert!(matches!(c, SnapshotCommit::Committed { .. }));
    assert_eq!(agreements_of(&s, "b"), 0, "older than the suspect read");
    assert_eq!(readers(&s), ["a", "b", "c", "d"], "kept, not dropped");
    assert_eq!(suspended(&s), ["b", "c", "d"]);
    s.commit_perm_snapshot(
        &repo_snapshot("1", 300, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(5),
    )
    .unwrap();
    assert_eq!(agreements_of(&s, "b"), 1);
    s.commit_perm_snapshot(
        &repo_snapshot("1", 400, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(6),
    )
    .unwrap();
    assert_eq!(readers(&s), ["a"], "confirmed by two later reads");
}

/// (c) review LOW-3: a suspect batch that re-reports a key already
/// pending does not reset its agreements (a co-batched repo's new denies
/// say nothing against this one). Mutation: "reset on conflict".
#[test]
fn a_re_reported_pending_key_keeps_its_agreements() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    suspect_200(&mut s);
    s.commit_perm_snapshot(
        &repo_snapshot("1", 300, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(4),
    )
    .unwrap();
    assert_eq!(agreements_of(&s, "b"), 1);
    s.commit_suspect_batch(
        &host_id(),
        "sync",
        &[repo_snapshot("1", 350, &["a"])],
        &mass_deny(),
        UnixMillis(340),
        2,
        UnixMillis(5),
    )
    .unwrap();
    assert_eq!(agreements_of(&s, "b"), 1, "not reset by the re-report");
    s.commit_perm_snapshot(
        &repo_snapshot("1", 400, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(6),
    )
    .unwrap();
    assert_eq!(readers(&s), ["a"], "confirmed at the second agreement");
}

/// (c) review LOW-1: a grant kept while its key is pending keeps the
/// evidence age of the snapshot that last granted it, so an agreeing read
/// does not make it look freshly evidenced (D4). Mutation: "re-insert the
/// kept grant as it was".
#[test]
fn a_kept_pending_grant_keeps_its_old_evidence_age() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = pending_fixture(dir.path());
    suspect_200(&mut s);
    s.commit_perm_snapshot(
        &repo_snapshot("1", 300, &["a"]),
        &ok_assessment(),
        None,
        UnixMillis(4),
    )
    .unwrap();
    let evidence = |s: &Store, id: &str| -> Option<i64> {
        s.conn
            .query_row(
                "SELECT g.evidence_as_of FROM perm_snapshot p JOIN perm_grant g USING (snapshot_id)
                 WHERE p.current = 1 AND p.scope_kind = 'repo' AND g.subject_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(evidence(&s, "b"), Some(100), "aged from the as_of-100 read");
    assert_eq!(evidence(&s, "a"), None, "a read granted it now");
}
