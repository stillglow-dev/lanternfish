//! Schema and forward-only migrations (design §11.1, §11.2).
//!
//! Each entry in [`MIGRATIONS`] moves the schema from version `i` to
//! `i + 1` and runs in the same transaction that records the new version.
//! A database newer than [`CURRENT_VERSION`] is refused, never downgraded.
//!
//! # New stored values need a migration (R68)
//!
//! Many columns hold a value a Rust type wrote, with no `CHECK`: an enum
//! stored as text (`host.guard_mode`, `repo.visibility`,
//! `ref_dropped.reason`, `subscription.state`, …), JSON (`host.caps_json`,
//! `perm_snapshot.lossy_json`, …) and the outbox payloads. A release that
//! did not know a value fails on it: every role exits at start (host rows),
//! the sync loop dies, or the serve role answers `internal`. Without a
//! migration the older release opens the store, so it crashes instead of
//! refusing.
//!
//! **The rule.** A release that can write a value an earlier release could
//! not adds a migration, so [`CURRENT_VERSION`] moves. That covers a new
//! variant of a stored enum, a new or renamed field, a new variant of a
//! nested enum in stored JSON, and a new outbox payload variant. A
//! comment-only entry (`"-- R<n>: no-op, <what is new>"`) is enough. Every
//! older release then refuses the store at open with `NewerSchema`, which
//! names the remedy: run the newer release again, or restore the backup
//! taken before the upgrade.
//!
//! - **Outbox payloads too.** A build since R55 holds an outbox row it
//!   cannot decode (it does not crash), but a build before R55 crash-loops
//!   on it. With the migration the reader's age no longer matters. R55's
//!   hold stays the backstop for stores written by releases from before
//!   this rule, or by one that broke it.
//! - **The outbox encoding** belongs to the rule: every row has a 32-byte
//!   `event_id` and a JSON `payload_json`. A build since R55 stops on a row
//!   without them (`StoreError::Corrupt`). Pinned by
//!   `store::tests::every_written_outbox_row_has_a_32_byte_id_and_json`.
//! - **Enforced** by `store::stored_values`:
//!   - **The listing.** Every such column's values, derived from the types
//!     (an exhaustive match per enum, so a new variant fails to compile
//!     until it is listed; the writer's own conversion; serialized samples
//!     with every field and variant). It is pinned per schema version in
//!     `stored_values.golden`.
//!   - **The golden.** A changed listing under an unchanged
//!     [`CURRENT_VERSION`] fails: "add a no-op migration … then re-bless".
//!   - **Every migration** appends a golden block
//!     (`LANTERNFISH_STORE_VALUES_BLESS=1`), even when the values did not
//!     change, so a later change cannot ride on an earlier bump. Blocks are
//!     never edited, and the bless refuses to rewrite one.
//!   - **Every text and blob column is classified**: pinned there,
//!     constrained by a `CHECK` (a new value needs a migration anyway), or
//!     opaque with the reason an unknown value cannot crash or mislead a
//!     reader. A new column fails until it is classified.
//!
//! **What it protects.** A rollback from a store written by a release that
//! follows the rule (R68 or later) to any older release, whatever that
//! release's own guards. It is a check on the **writer**. A store written by
//! a release before R68 that added a value without a migration is not
//! covered: no such release is known, and `DropReason::ObjectCheck` came
//! with V8. Removing a value also changes the listing, and the test asks
//! for a migration then too.

/// Additions to the design's §11.2 schema:
/// - `ref_generation`: the per-(repo, ref) move counter folded into
///   `RefChange` ids (see `model::RefChange`). Never deleted, so a deleted
///   and recreated ref still gets a fresh id.
/// - `outbox.ref_name`, `outbox.generation`: let the store verify that the
///   outbox and `ref_tip` agree.
/// - `repo.perm_as_of`: the `as_of` of the latest committed repo snapshot.
/// - Times are integer unix milliseconds throughout.
/// - V2 `repo.perm_reset_at`: when a visibility narrowing sent the repo
///   back to `pending`; repo snapshots taken before it are stale.
/// - V3 `delete_hold`: deletes the delete guard is holding (design §6.3),
///   with when they were first seen, so a kill never resets the
///   confirmation gap. `schedule.hook_trusted`: whether the repo's hooks
///   have announced every change the poll saw (design §7.1).
/// - V4 `suspension.scope_*`: the snapshot scope whose suspect sweep wrote
///   the suspension, so that scope's next good snapshot lifts exactly its
///   own suspensions. `ref_dropped.tip_time`: the policy time of a dropped
///   ref's tip (design §10.2 step 5), valid while `oid` is unchanged, so a
///   ref dropped as `Inactive`/`RefCap`/`NotCommit` is not refetched on
///   every poll just to learn its time again.
///
/// `perm_state` keeps its V1 values. The design's `unsynced` permission
/// state is represented as `pending` plus `repo.state = 'unsynced'`
/// (`Store::set_repo_state` resets permissions for unsynced, suspended and
/// gone repos), which avoids rebuilding `repo` and its foreign keys.
/// - V5 `ref_class`, `acl_mode` (design §19.5, M9): the ref → ACL-class
///   assignment of `ref_read_acl` repos and the layout it was derived in,
///   so a Repo ↔ class transition is detected after a restart.
/// - V6 `account_link.expires_at` (design `deploy.md` §2.6): when an IdP
///   link lapses (`NULL` for operator links), and an index for a
///   principal's links on one host.
/// - V7 `store_meta` (security-gaps §6, TM-G5): `instance_id` (random,
///   seeded here so an upgraded store gets one too), `restore_pending`
///   (written into a backup copy and by `restore`; any writable open
///   resets permissions while it is present) and `restored_at` (when the
///   last reset ran; which sweeps count since is V23's floor).
/// - V8 `repo_sync_error` (security-gaps §3.3, TM-G8): the open sync error
///   of a repo whose latest fetch was refused by git's object checks.
///   `since` is the first failure (kept across retries); the row goes in
///   the transaction of the next successful reconcile commit.
/// - V9 `idp_link_order` (perm-freshness F5): per (principal, host), the
///   `iat` of the newest token whose link claim was applied and the
///   account it named (`NULL`: none), so a restart does not forget the
///   order and an older, still-valid token cannot restore a link a newer
///   one removed or changed.
/// - V10 `host_budget` (perm-freshness F6): per host, the request budget's
///   running throttles and learned limits (JSON), so a restart does not
///   hit a host that asked it to wait.
/// - V11 `perm_grant.evidence_as_of` (perm-freshness M-C): the time of the
///   stored evidence a derived grant rests on (`NULL`: the snapshot's own
///   read); the grant counts as of the earlier of it and the snapshot.
///   Rows written before it are `NULL`: a derived grant gets its date at
///   the first user round after the upgrade.
/// - V12 `ref_tip_left` (D37 bound, second leak
///   review): per (repo, ref, commit), when the stored tip last stopped
///   being that commit (moved or deleted). The serve role reads it for the
///   commit it serves: how long the caller has been entitled to content
///   the index does not have, durable across restarts and independent of
///   later pushes. The latest [`TIP_LEFT_KEPT`] per ref are kept; a served
///   commit with no row is treated as stale past any bound. (Written as
///   V9 on `lane/index-lag-port` before `lane/perm-freshness` merged:
///   `IF NOT EXISTS`; a dev store that ran it as V9 must be recreated.)
/// - V13 `repo_sync_hold` (D37, third leak review): a repo the sync role
///   skips for a reason the store does not otherwise record (Azure DevOps
///   `isInMaintenance`), with the cause and when it was first skipped, so
///   the serve role can disclose the frozen content as held. The row goes
///   in the transaction of the next successful reconcile commit.
/// - V14 `repo.guest_audience` (F7, D45.1 review): which GitLab Guests read
///   the code (`GuestAudience::as_str`), so a move to a lower audience
///   resets the repo's permissions even where its `visibility` is unchanged
///   (every members-only cell is `private`) or widens. `NULL` (rows written
///   before V14, and never by a later `upsert_repo`) reads as `none`: no
///   version before V14 granted a Guest, so no such row holds a Guest grant.
/// - V15 `acl_structure`, `repo_structure_hold` (R52, Gerrit): the last
///   good ACL structure of a repo, written in the transaction that writes
///   its `ref_class` rows, with the host `base_url`, the `repo_id` and a
///   format version, so a restarted process can load it **unverified**
///   (it grants nothing until fresh probes and a fresh chain read verify
///   it); and the repos whose structure could not be derived
///   (`max_probe_refs`), since when. A restore reset clears
///   `acl_structure` with `ref_class`.
/// - V16 `workspace_pin` (R61 follow-up, Bitbucket Cloud): the uuid each
///   configured workspace slug was pinned to (`source` `config`: the
///   operator's `workspace_uuids`; `first_use`: the first resolution), so a
///   restart never resolves a pinned slug again. Kept across a restore
///   reset: it is identity, not permission state.
/// - V17 records the current cause of each Gerrit structure hold. Existing
///   rows keep their timestamps and acquire their original classes cause.
/// - V18 retains exact IdP link retirements across token assertions and restore.
/// - V19 `schedule.confirmed_at` (R83): the last advertisement taken while
///   the repo's location was confirmed, apart from `last_poll_at` (the
///   scheduler's poll time). NULL in rows written before it; readers then
///   use `last_poll_at`, which the old rule checked at every poll.
/// - V20 `repo_unnameable` (R117): how many branches and tags the repo's
///   last advertisement named in a form lanternfish cannot store (not
///   UTF-8, over the name limit, or a control byte), and since when. Only
///   the count: never a name. Written in the transaction of each
///   successful reconcile commit; no row when there are none. Not cleared
///   by a restore reset (it is derived from the code host, like
///   `repo_sync_hold`).
/// - V21 (R124, [`ENROLLED_VERSION`]) the enrolled principals of team
///   evaluation (`docs/design/team-eval.md` §1.4): `enrolled_principal`,
///   `enrolled_link`, `enrolled_id`, `enrolled_tombstone`, `enrolled_audit`
///   and `enroll_meta`. The clock high-water mark is the store's existing
///   `store_meta.clock_high_water`, not a column of its own.
/// - V22 `perm_deny_pending` (R115, `docs/design/bbc-multi-round-sweep.md`
///   §3.5, M3): the deny keys of a mass-deny suspect batch awaiting
///   `confirm` agreeing re-reads, one row per (repo scope, unit, subject).
///   `last_agreed_as_of` is the `as_of` of the key's last observation (the
///   suspect read, then each agreeing read): an older read never agrees.
///   Cleared by a restore reset with the grants it refers to.
/// - V23 `store_meta.restored_sweep_floor`: the newest `sweep_id` at the
///   last restore reset, written with `restored_at`. A sweep began after the
///   restore exactly when its id is larger. Before V23 its start was compared
///   with `restored_at`, so with the clock behind at the restore the backup's
///   own sweeps counted. A store restored before V23 gets the newest sweep
///   that can be the backup's: begun before `restored_at`, or no later than
///   `taken_at` of the reset's alert. That is when the backup was taken only
///   if the copy had a restore marker: `restore` gave a copy without one the
///   time of the restore, by the clock of the restoring machine. A store that
///   has resynced since keeps its later sweeps and stays ready; one whose
///   backup's sweeps were counted is not ready until its next sweep and
///   round, but for a copy without a marker restored with the clock behind:
///   its sweeps begun after both times still count, and it is ready too early
///   (the operator guide, §7). When `taken_at` cannot be read, no sweep so far
///   counts. A store that was never restored gets no row.
pub const MIGRATIONS: &[&str] = &[
    V1,
    V2,
    V3,
    V4,
    V5,
    V6,
    V7,
    V8,
    V9,
    V10,
    V11,
    V_TIP_LEFT,
    V_SYNC_HOLD,
    V_GUEST_AUDIENCE,
    V_ACL_STRUCTURE,
    V_WORKSPACE_PIN,
    V_STRUCTURE_HOLD_CAUSE,
    V_IDP_LINK_RETIREMENT,
    V_SCHEDULE_CONFIRMED_AT,
    V_UNNAMEABLE,
    V_ENROLLED,
    V_DENY_PENDING,
    V_RESTORED_SWEEP_FLOOR,
];

/// The schema version that adds the enrolled tables (R124). Renumbering
/// the migration is this one line ([`MIGRATIONS`] is checked against it).
pub const ENROLLED_VERSION: i64 = 21;

/// Rows of `ref_tip_left` kept per (repo, ref).
pub const TIP_LEFT_KEPT: i64 = 64;

pub const CURRENT_VERSION: i64 = MIGRATIONS.len() as i64;

const V1: &str = r#"
CREATE TABLE host (
    host_id     TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    base_url    TEXT NOT NULL,
    caps_json   TEXT NOT NULL,
    version     TEXT,
    guard_mode  TEXT NOT NULL DEFAULT 'fail_closed',
    config_json TEXT NOT NULL DEFAULT '{}',
    probed_at   INTEGER
);

CREATE TABLE identity (
    identity_id  TEXT PRIMARY KEY,
    host_id      TEXT NOT NULL REFERENCES host(host_id),
    role         TEXT NOT NULL CHECK (role IN ('sync', 'user')),
    principal_id TEXT,
    cred_kind    TEXT NOT NULL,
    secret_ref   TEXT NOT NULL,
    scopes_json  TEXT NOT NULL DEFAULT '[]',
    expires_at   INTEGER,
    validated_at INTEGER,
    state        TEXT NOT NULL DEFAULT 'unvalidated',
    last_error   TEXT
);

CREATE TABLE repo (
    repo_key       TEXT PRIMARY KEY,
    host_id        TEXT NOT NULL REFERENCES host(host_id),
    host_repo_id   TEXT NOT NULL,
    repo_id        TEXT NOT NULL,
    clone_url      TEXT NOT NULL,
    default_branch TEXT,
    visibility     TEXT NOT NULL,
    archived       INTEGER NOT NULL DEFAULT 0,
    disabled       INTEGER NOT NULL DEFAULT 0,
    fork_of        TEXT,
    state          TEXT NOT NULL DEFAULT 'active'
                   CHECK (state IN ('active', 'quarantined', 'unsynced', 'suspended', 'gone')),
    perm_state     TEXT NOT NULL DEFAULT 'pending' CHECK (perm_state IN ('pending', 'ok', 'suspect')),
    perm_as_of     INTEGER,
    mirror_path    TEXT,
    discovered_at  INTEGER NOT NULL,
    gone_at        INTEGER,
    meta_etag      TEXT,
    UNIQUE (host_id, host_repo_id)
);

CREATE TABLE ref_tip (
    repo_key   TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name   TEXT NOT NULL,
    oid        TEXT NOT NULL,
    peeled     TEXT,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name)
);

CREATE TABLE ref_generation (
    repo_key   TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name   TEXT NOT NULL,
    generation INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name)
);

CREATE TABLE ref_dropped (
    repo_key TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name TEXT NOT NULL,
    oid      TEXT,
    reason   TEXT NOT NULL,
    since    INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name)
);

CREATE TABLE outbox (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind         TEXT NOT NULL CHECK (kind IN ('ref', 'repo', 'acl')),
    event_id     BLOB NOT NULL UNIQUE,
    repo_key     TEXT,
    ref_name     TEXT,
    generation   INTEGER,
    payload_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    delivered_at INTEGER
);
CREATE INDEX outbox_pending ON outbox(seq) WHERE delivered_at IS NULL;

CREATE TABLE schedule (
    repo_key             TEXT PRIMARY KEY REFERENCES repo(repo_key),
    tier                 TEXT NOT NULL,
    next_due             INTEGER NOT NULL,
    interval_s           REAL NOT NULL,
    lambda               REAL NOT NULL DEFAULT 0,
    last_poll_at         INTEGER,
    last_change_at       INTEGER,
    hinted_at            INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    last_error           TEXT
);

CREATE TABLE hint (
    repo_key        TEXT NOT NULL,
    kind            TEXT NOT NULL,
    received_at     INTEGER NOT NULL,
    subscription_id TEXT,
    PRIMARY KEY (repo_key, kind)
);

CREATE TABLE inventory_cursor (
    host_id     TEXT NOT NULL REFERENCES host(host_id),
    identity_id TEXT NOT NULL,
    cursor      TEXT,
    started_at  INTEGER NOT NULL,
    PRIMARY KEY (host_id, identity_id)
);

CREATE TABLE subscription (
    subscription_id    TEXT PRIMARY KEY,
    host_id            TEXT NOT NULL REFERENCES host(host_id),
    host_sub_id        TEXT,
    kind               TEXT NOT NULL,
    scope_json         TEXT NOT NULL,
    sub_token_hash     BLOB NOT NULL UNIQUE,
    secret_ref         TEXT,
    created_by         TEXT,
    created_at         INTEGER NOT NULL,
    last_delivery_at   INTEGER,
    last_verified_at   INTEGER,
    state              TEXT NOT NULL DEFAULT 'degraded',
    state_detail       TEXT,
    recall_window_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE sweep (
    sweep_id         INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id          TEXT NOT NULL,
    identity_id      TEXT NOT NULL,
    kind             TEXT NOT NULL,
    started_at       INTEGER NOT NULL,
    finished_at      INTEGER,
    covered          INTEGER NOT NULL DEFAULT 0,
    deny_transitions INTEGER NOT NULL DEFAULT 0,
    suspect          INTEGER NOT NULL DEFAULT 0,
    confirmed_by     INTEGER
);

CREATE TABLE perm_snapshot (
    snapshot_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id          TEXT NOT NULL,
    scope_kind       TEXT NOT NULL CHECK (scope_kind IN ('repo', 'user')),
    subject          TEXT NOT NULL,
    identity_id      TEXT NOT NULL,
    as_of            INTEGER NOT NULL,
    granularity_json TEXT NOT NULL,
    visibility       TEXT,
    complete         INTEGER NOT NULL,
    lossy_json       TEXT NOT NULL,
    committed_at     INTEGER NOT NULL,
    sweep_id         INTEGER REFERENCES sweep(sweep_id),
    current          INTEGER NOT NULL DEFAULT 1
);
CREATE UNIQUE INDEX perm_snapshot_current ON perm_snapshot(host_id, scope_kind, subject) WHERE current = 1;

CREATE TABLE acl_unit (
    unit_id           TEXT PRIMARY KEY,
    repo_key          TEXT NOT NULL,
    kind              TEXT NOT NULL CHECK (kind IN ('repo', 'ref_class')),
    ref_patterns_json TEXT
);

CREATE TABLE perm_grant (
    snapshot_id  INTEGER NOT NULL REFERENCES perm_snapshot(snapshot_id),
    unit_id      TEXT NOT NULL REFERENCES acl_unit(unit_id),
    subject_kind TEXT NOT NULL CHECK (subject_kind IN ('account', 'group', 'pseudo')),
    subject_id   TEXT NOT NULL,
    level        INTEGER
);
CREATE INDEX perm_grant_snapshot ON perm_grant(snapshot_id);
CREATE INDEX perm_grant_subject ON perm_grant(subject_kind, subject_id);

CREATE TABLE group_member (
    host_id     TEXT NOT NULL,
    group_id    TEXT NOT NULL,
    account_id  TEXT NOT NULL,
    snapshot_id INTEGER REFERENCES perm_snapshot(snapshot_id)
);

CREATE TABLE account_link (
    principal_id TEXT NOT NULL,
    host_id      TEXT NOT NULL,
    account_id   TEXT NOT NULL,
    link_source  TEXT NOT NULL CHECK (link_source IN ('idp', 'operator')),
    linked_at    INTEGER NOT NULL,
    PRIMARY KEY (host_id, account_id)
);

CREATE TABLE explicit_grant (
    grant_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    principal_or_group TEXT NOT NULL,
    unit_id            TEXT NOT NULL REFERENCES acl_unit(unit_id),
    granted_by         TEXT NOT NULL,
    granted_at         INTEGER NOT NULL,
    expires_at         INTEGER
);

CREATE TABLE suspension (
    unit_id      TEXT NOT NULL,
    subject_kind TEXT NOT NULL,
    subject_id   TEXT NOT NULL,
    reason       TEXT NOT NULL,
    since        INTEGER NOT NULL,
    sweep_id     INTEGER,
    PRIMARY KEY (unit_id, subject_kind, subject_id)
);

CREATE TABLE alert (
    alert_id  INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id   TEXT,
    kind      TEXT NOT NULL,
    detail    TEXT NOT NULL,
    raised_at INTEGER NOT NULL,
    acked_at  INTEGER
);

CREATE TABLE acl_epoch (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    epoch INTEGER NOT NULL
);
INSERT INTO acl_epoch (id, epoch) VALUES (1, 0);
"#;

const V2: &str = r#"
ALTER TABLE repo ADD COLUMN perm_reset_at INTEGER;
"#;

const V3: &str = r#"
CREATE TABLE delete_hold (
    repo_key   TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name   TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name)
);
ALTER TABLE schedule ADD COLUMN hook_trusted INTEGER NOT NULL DEFAULT 0;
"#;

const V4: &str = r#"
ALTER TABLE suspension ADD COLUMN scope_host TEXT;
ALTER TABLE suspension ADD COLUMN scope_kind TEXT;
ALTER TABLE suspension ADD COLUMN scope_subject TEXT;
CREATE INDEX suspension_scope ON suspension(scope_host, scope_kind, scope_subject);
ALTER TABLE ref_dropped ADD COLUMN tip_time INTEGER;
"#;

const V5: &str = r#"
CREATE TABLE ref_class (
    repo_key    TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name    TEXT NOT NULL,
    class_id    TEXT NOT NULL,
    assigned_at INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name)
);
CREATE TABLE acl_mode (
    repo_key TEXT PRIMARY KEY REFERENCES repo(repo_key),
    mode     TEXT NOT NULL CHECK (mode IN ('repo', 'classes')),
    set_at   INTEGER NOT NULL
);
"#;

const V6: &str = r#"
ALTER TABLE account_link ADD COLUMN expires_at INTEGER;
CREATE INDEX account_link_principal ON account_link(principal_id, host_id);
"#;

const V7: &str = r#"
CREATE TABLE store_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT INTO store_meta (key, value) VALUES ('instance_id', lower(hex(randomblob(16))));
"#;

const V_SYNC_HOLD: &str = r#"
CREATE TABLE IF NOT EXISTS repo_sync_hold (
    repo_key TEXT PRIMARY KEY REFERENCES repo(repo_key),
    cause    TEXT NOT NULL,
    since    INTEGER NOT NULL
);
"#;

const V_GUEST_AUDIENCE: &str = r#"
ALTER TABLE repo ADD COLUMN guest_audience TEXT;
"#;

const V_TIP_LEFT: &str = r#"
CREATE TABLE IF NOT EXISTS ref_tip_left (
    repo_key TEXT NOT NULL REFERENCES repo(repo_key),
    ref_name TEXT NOT NULL,
    commit_oid TEXT NOT NULL,
    left_at  INTEGER NOT NULL,
    PRIMARY KEY (repo_key, ref_name, commit_oid)
);
CREATE INDEX IF NOT EXISTS ref_tip_left_age ON ref_tip_left (repo_key, ref_name, left_at);
"#;

const V8: &str = r#"
CREATE TABLE repo_sync_error (
    repo_key        TEXT PRIMARY KEY REFERENCES repo(repo_key),
    kind            TEXT NOT NULL CHECK (kind IN ('object_check')),
    msg_id          TEXT NOT NULL,
    object          TEXT NOT NULL,
    since           INTEGER NOT NULL,
    last_at         INTEGER NOT NULL,
    attempts        INTEGER NOT NULL,
    advertised_json TEXT NOT NULL
);
"#;

const V9: &str = r#"
CREATE TABLE idp_link_order (
    principal_id TEXT NOT NULL,
    host_id      TEXT NOT NULL,
    issued_at    INTEGER NOT NULL,
    account_id   TEXT,
    PRIMARY KEY (principal_id, host_id)
);
"#;

const V10: &str = r#"
CREATE TABLE host_budget (
    host_id    TEXT PRIMARY KEY,
    memo_json  TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;

const V11: &str = r#"
ALTER TABLE perm_grant ADD COLUMN evidence_as_of INTEGER;
"#;

const V_WORKSPACE_PIN: &str = r#"
CREATE TABLE IF NOT EXISTS workspace_pin (
    host_id   TEXT NOT NULL,
    slug      TEXT NOT NULL,
    uuid      TEXT NOT NULL,
    source    TEXT NOT NULL CHECK (source IN ('config', 'first_use')),
    pinned_at INTEGER NOT NULL,
    PRIMARY KEY (host_id, slug)
);
"#;

const V_ACL_STRUCTURE: &str = r#"
CREATE TABLE IF NOT EXISTS acl_structure (
    repo_key       TEXT PRIMARY KEY REFERENCES repo(repo_key),
    base_url       TEXT NOT NULL,
    repo_id        TEXT NOT NULL,
    version        INTEGER NOT NULL,
    structure_json TEXT NOT NULL,
    saved_at       INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS repo_structure_hold (
    repo_key TEXT PRIMARY KEY REFERENCES repo(repo_key),
    since    INTEGER NOT NULL,
    last_at  INTEGER NOT NULL
);
"#;

const V_STRUCTURE_HOLD_CAUSE: &str = r#"
ALTER TABLE repo_structure_hold ADD COLUMN cause TEXT NOT NULL DEFAULT 'classes'
    CHECK (cause IN ('classes', 'reach_budget', 'reach_timeout'));
"#;

const V_UNNAMEABLE: &str = r#"
CREATE TABLE IF NOT EXISTS repo_unnameable (
    repo_key TEXT PRIMARY KEY REFERENCES repo(repo_key),
    refs     INTEGER NOT NULL CHECK (refs > 0),
    since    INTEGER NOT NULL
);
"#;

// No host foreign key: a retirement can come from a newer live store
// when restoring a backup from before that host was onboarded.
const V_IDP_LINK_RETIREMENT: &str = r#"
CREATE TABLE idp_link_retirement (
    principal_id TEXT NOT NULL,
    host_id      TEXT NOT NULL,
    account_id   TEXT NOT NULL,
    PRIMARY KEY (principal_id, host_id, account_id)
) WITHOUT ROWID;
"#;

const V_SCHEDULE_CONFIRMED_AT: &str = r#"
ALTER TABLE schedule ADD COLUMN confirmed_at INTEGER;
"#;

// R124: enrolled principals (team-eval.md §1.4). `row_mac` covers
// (principal_id, token_mac, created_at, expires_at, state) under the
// enrollment key, which never enters the store. `enroll_meta.restore_carried`
// is set only in a restore's staged copy whose enrolled state was carried
// forward from the replaced store (§3.2); the reset clears it.
const V_ENROLLED: &str = r#"
CREATE TABLE enrolled_principal (
    principal_id TEXT PRIMARY KEY,
    display      TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('user', 'service')),
    token_mac    BLOB NOT NULL UNIQUE,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('active', 'suspended', 'revoked')),
    unchecked    INTEGER NOT NULL DEFAULT 0,
    suspended_by TEXT CHECK (suspended_by IN ('key_rotation', 'restore')),
    backup_at    INTEGER,
    row_mac      BLOB NOT NULL
);
CREATE TABLE enrolled_link (
    principal_id TEXT NOT NULL REFERENCES enrolled_principal(principal_id),
    host_id      TEXT NOT NULL,
    account_id   TEXT NOT NULL,
    PRIMARY KEY (host_id, account_id),
    UNIQUE (principal_id, host_id)
);
CREATE TABLE enrolled_id (principal_id TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE enrolled_tombstone (
    token_mac    BLOB PRIMARY KEY,
    principal_id TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('rotated', 'revoked')),
    at           INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE enrolled_audit (
    at           INTEGER NOT NULL,
    action       TEXT NOT NULL CHECK (action IN ('add', 'rotate', 'extend', 'revoke',
                     'link_unchecked', 'stale_link_takeover', 'link_superseded', 'link_dropped',
                     'suspended_restore', 'suspended_key_rotation', 'key_set', 'key_rotation',
                     'bad_row')),
    principal_id TEXT NOT NULL,
    host_id      TEXT,
    account_id   TEXT,
    actor_uid    INTEGER NOT NULL,
    note         TEXT
);
CREATE TABLE enroll_meta (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    epoch           INTEGER NOT NULL,
    key_id          BLOB,
    restore_carried INTEGER NOT NULL DEFAULT 0
);
INSERT INTO enroll_meta (id, epoch, key_id, restore_carried) VALUES (1, 0, NULL, 0);
"#;

const V_DENY_PENDING: &str = r#"
CREATE TABLE perm_deny_pending (
    host_id        TEXT NOT NULL,
    repo_key       TEXT NOT NULL,
    unit_id        TEXT NOT NULL,
    subject_kind   TEXT NOT NULL,
    subject_id     TEXT NOT NULL,
    agreements     INTEGER NOT NULL DEFAULT 0,
    confirm        INTEGER NOT NULL,
    joined_at      INTEGER NOT NULL,
    last_agreed_as_of INTEGER NOT NULL,
    PRIMARY KEY (repo_key, unit_id, subject_kind, subject_id)
);
CREATE INDEX perm_deny_pending_host ON perm_deny_pending (host_id);
"#;

// `w.started_at <= NULL` is never true, so the unknown `taken_at` is its
// own case. An id is the floor: every earlier row is under it too.
const V_RESTORED_SWEEP_FLOOR: &str = r#"
INSERT INTO store_meta (key, value)
SELECT 'restored_sweep_floor',
       CAST(COALESCE((SELECT MAX(w.sweep_id) FROM sweep w
                       WHERE b.taken_at IS NULL
                          OR w.started_at <= b.taken_at
                          OR w.started_at < CAST(m.value AS INTEGER)), 0) AS TEXT)
  FROM store_meta m,
       (SELECT (SELECT CASE WHEN json_valid(a.detail)
                            THEN CAST(json_extract(a.detail, '$.taken_at') AS INTEGER) END
                  FROM alert a WHERE a.kind = 'restore'
                 ORDER BY a.alert_id DESC LIMIT 1) AS taken_at) b
 WHERE m.key = 'restored_at';
"#;
