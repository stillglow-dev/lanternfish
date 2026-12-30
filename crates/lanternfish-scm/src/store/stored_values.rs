//! R68: the values this build can write into store columns without a
//! `CHECK`, pinned to the schema version (the rule is in `schema.rs`'s
//! module docs).
//!
//! [`listing`] derives every list from the Rust types:
//! - [`every_variant!`] lists a value per variant and matches them with an
//!   exhaustive `match` (no `_`), so a new variant fails to compile until
//!   it is listed; each listed value must match its own arm;
//! - a stored string is produced by the writer's own conversion
//!   (`as_str`, `kind_str`/`id_str`, `serde_json`), and the reader's own
//!   parser must give the value back;
//! - JSON is a serialized sample built with struct literals (a new field
//!   fails to compile) whose optional fields are all set (checked),
//!   plus every variant of each nested enum.
//!
//! [`GOLDEN`] holds one block per schema version (`schema N`, then the
//! listing). The last block must be [`CURRENT_VERSION`]'s and equal the
//! listing. Blocks are appended, never edited:
//! `LANTERNFISH_STORE_VALUES_BLESS=1 cargo test -p lanternfish-scm stored_values`
//! appends a block for a new [`CURRENT_VERSION`] and refuses to rewrite
//! the block of a version that already has one. [`PINNED_BLOCKS`] pins
//! each earlier block's hash in this source, so a hand edit of the golden
//! fails too ([`golden_blocks_are_never_edited`]). A JSON sample leaving an
//! `Option` field `null` fails unless [`NULL_OK`] names it.
//!
//! [`every_text_column_is_classified`] makes a new text or blob column fail
//! until it is classified: pinned here, constrained by a `CHECK`, or opaque
//! with the reason a reader cannot crash on or misread a value it does not
//! know.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;

use super::schema::CURRENT_VERSION;
use super::{RestoreMarker, Store, SubHealth, SyncHoldCause, sub_health_from_row, sub_health_row};
use crate::caps::{
    GroupExpansion, HostCaps, HostKind, LifecycleEvents, PermEvents, RepoCentric, SigScheme,
    Transport, Trust, UserCentric, WebhookKind,
};
use crate::cost::Tier;
use crate::guard::GuardMode;
use crate::host::SubScope;
use crate::model::{
    AclMode, AclUnit, ChangeCause, DropReason, Granularity, GuestAudience, HostId, HostRepoId,
    LossReason, Oid, RefChange, RefTip, RepoEvent, RepoKey, Subject, UnixMillis, Visibility,
};
use crate::sink::{AclDelta, RefClassChange};

const GOLDEN: &str = include_str!("stored_values.golden");
const GOLDEN_PATH: &str = "src/store/stored_values.golden";
const BLESS: &str = "LANTERNFISH_STORE_VALUES_BLESS";

/// One value per variant, in arm order. The `match` below is exhaustive
/// with no `_`: a new variant fails to compile until it has an arm and a
/// value here.
macro_rules! every_variant {
    ($($pat:pat => $val:expr),+ $(,)?) => {{
        let all = vec![$($val),+];
        let mut it = all.iter();
        $(
            let v = it.next().unwrap();
            assert!(matches!(v, $pat), "a listed value is not {}", stringify!($pat));
        )+
        for v in &all {
            match v {
                $($pat => {})+
            }
        }
        all
    }};
}

fn repo() -> RepoKey {
    RepoKey::new(HostId::new("h").unwrap(), HostRepoId::new("g/r").unwrap())
}

fn oid(c: char) -> Oid {
    Oid::new(std::iter::repeat_n(c, 40).collect::<String>()).unwrap()
}

/// A sample's JSON. Every `Option` field of a sample must be set (R68
/// review L3), so a value a newer field can hold is in the listing: the
/// store's types skip no `None` field, so an unset one is a `null`, and a
/// `null` fails here unless [`NULL_OK`] names it.
fn json<T: serde::Serialize>(v: &T) -> String {
    let value = serde_json::to_value(v).unwrap();
    let mut nulls = Vec::new();
    null_paths(&value, String::new(), &mut nulls);
    let ty = std::any::type_name::<T>();
    for path in nulls {
        assert!(
            NULL_OK.contains(&(ty, path.as_str())),
            "the sample {ty} leaves {path:?} unset (null): set it, so the values it can hold \
             are in the listing, or name it in NULL_OK with the reason"
        );
    }
    // Written as the store writes it (field order kept).
    serde_json::to_string(v).unwrap()
}

/// `(sample type, JSON path)` a sample may leave `null`, each with its
/// reason. Empty: every `Option` field of every sample is set.
const NULL_OK: &[(&str, &str)] = &[];

fn null_paths(v: &serde_json::Value, at: String, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Null => out.push(at),
        serde_json::Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                null_paths(x, format!("{at}[{i}]"), out);
            }
        }
        serde_json::Value::Object(o) => {
            for (k, x) in o {
                null_paths(x, format!("{at}.{k}"), out);
            }
        }
        serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

/// `name (where) = a | b | …`.
fn line(out: &mut Vec<String>, name: &str, at: &str, values: &[String]) {
    out.push(format!("{name} ({at}) = {}", values.join(" | ")));
}

/// A value written as a string must also be its serde form wherever the
/// same type is serialized (an outbox payload, `caps_json`).
fn same_as_serde<T: serde::Serialize>(v: &T, s: &str) {
    assert_eq!(json(v), format!("\"{s}\""), "as_str and serde disagree");
}

fn visibilities() -> Vec<Visibility> {
    every_variant!(
        Visibility::Private => Visibility::Private,
        Visibility::Internal => Visibility::Internal,
        Visibility::Limited => Visibility::Limited,
        Visibility::Public => Visibility::Public,
    )
}

fn drop_reasons() -> Vec<DropReason> {
    every_variant!(
        DropReason::HostInternal => DropReason::HostInternal,
        DropReason::PolicyExcluded => DropReason::PolicyExcluded,
        DropReason::NotIncluded => DropReason::NotIncluded,
        DropReason::Inactive => DropReason::Inactive,
        DropReason::RefCap => DropReason::RefCap,
        DropReason::TagCap => DropReason::TagCap,
        DropReason::CaseCollision => DropReason::CaseCollision,
        DropReason::RepoCap => DropReason::RepoCap,
        DropReason::InvalidName => DropReason::InvalidName,
        DropReason::NotCommit => DropReason::NotCommit,
        DropReason::ObjectCheck => DropReason::ObjectCheck,
    )
}

fn host_kinds() -> Vec<HostKind> {
    every_variant!(
        HostKind::PlainGit => HostKind::PlainGit,
        HostKind::Bbdc => HostKind::Bbdc,
        HostKind::Gerrit => HostKind::Gerrit,
        HostKind::GitLab => HostKind::GitLab,
        HostKind::AdoServices => HostKind::AdoServices,
        HostKind::AdoServer => HostKind::AdoServer,
        HostKind::Bbc => HostKind::Bbc,
        HostKind::Gitea => HostKind::Gitea,
        HostKind::Forgejo => HostKind::Forgejo,
        HostKind::GitHub => HostKind::GitHub,
    )
}

fn acl_modes() -> Vec<AclMode> {
    every_variant!(
        AclMode::Repo => AclMode::Repo,
        AclMode::Classes => AclMode::Classes,
    )
}

fn acl_units() -> Vec<AclUnit> {
    every_variant!(
        AclUnit::Repo { .. } => AclUnit::Repo { repo: repo() },
        AclUnit::RepoRefClass { .. } => AclUnit::RepoRefClass {
            repo: repo(),
            class: "c".into(),
        },
    )
}

fn tip() -> RefTip {
    RefTip {
        name: "refs/tags/t".into(),
        oid: oid('a'),
        peeled: Some(oid('b')),
    }
}

/// The full listing (one line per type or shape).
fn listing() -> String {
    let mut out = Vec::new();

    // ---- enum columns ----------------------------------------------------
    let guard = every_variant!(
        GuardMode::FailClosed => GuardMode::FailClosed,
        GuardMode::Hold => GuardMode::Hold,
    );
    for m in &guard {
        assert_eq!(GuardMode::parse(m.as_str()), Some(*m));
        same_as_serde(m, m.as_str());
    }
    let v: Vec<String> = guard.iter().map(|m| m.as_str().into()).collect();
    line(&mut out, "GuardMode", "host.guard_mode", &v);

    let kinds = host_kinds();
    for k in &kinds {
        assert_eq!(HostKind::parse(k.as_str()), Some(*k));
    }
    let all: BTreeSet<HostKind> = HostKind::ALL.into_iter().collect();
    assert_eq!(
        all,
        kinds.iter().copied().collect(),
        "HostKind::ALL lists every variant once"
    );
    assert_eq!(HostKind::ALL.len(), kinds.len());
    let v: Vec<String> = kinds.iter().map(|k| k.as_str().into()).collect();
    line(&mut out, "HostKind", "host.kind", &v);
    // Not the column's form: serde's `snake_case` (`git_lab`).
    let v: Vec<String> = kinds.iter().map(json).collect();
    line(&mut out, "HostKind serde", "host.caps_json .kind", &v);

    let vis = visibilities();
    for x in &vis {
        assert_eq!(Visibility::parse(x.as_str()), Some(*x));
        same_as_serde(x, x.as_str());
    }
    let v: Vec<String> = vis.iter().map(|x| x.as_str().into()).collect();
    line(
        &mut out,
        "Visibility",
        "repo.visibility, perm_snapshot.visibility, outbox repo visibility_changed .from/.to",
        &v,
    );

    let aud = every_variant!(
        GuestAudience::None => GuestAudience::None,
        GuestAudience::NonExternal => GuestAudience::NonExternal,
        GuestAudience::Any => GuestAudience::Any,
    );
    for a in &aud {
        assert_eq!(GuestAudience::parse(a.as_str()), Some(*a));
    }
    let v: Vec<String> = aud.iter().map(|a| a.as_str().into()).collect();
    line(&mut out, "GuestAudience", "repo.guest_audience", &v);

    let drops = drop_reasons();
    for d in &drops {
        assert_eq!(DropReason::parse(d.as_str()), Some(*d));
        same_as_serde(d, d.as_str());
    }
    let v: Vec<String> = drops.iter().map(|d| d.as_str().into()).collect();
    line(
        &mut out,
        "DropReason",
        "ref_dropped.reason, outbox ref .reason",
        &v,
    );

    let tiers = every_variant!(
        Tier::Hint => Tier::Hint,
        Tier::Hot => Tier::Hot,
        Tier::PermActive => Tier::PermActive,
        Tier::Meta => Tier::Meta,
        Tier::WarmCold => Tier::WarmCold,
        Tier::PermSweep => Tier::PermSweep,
        Tier::Bootstrap => Tier::Bootstrap,
    );
    for t in &tiers {
        // The reader (`Store::schedule_rows`) decodes with serde.
        let back: Tier =
            serde_json::from_value(serde_json::Value::String(t.as_str().into())).unwrap();
        assert_eq!(back, *t);
    }
    let all: BTreeSet<Tier> = Tier::ALL.into_iter().collect();
    assert_eq!(
        all,
        tiers.iter().copied().collect(),
        "Tier::ALL lists every variant once"
    );
    assert_eq!(Tier::ALL.len(), tiers.len());
    let v: Vec<String> = tiers.iter().map(|t| t.as_str().into()).collect();
    line(&mut out, "Tier", "schedule.tier", &v);

    let health = every_variant!(
        SubHealth::Healthy => SubHealth::Healthy,
        SubHealth::Degraded(_) => SubHealth::Degraded("d".into()),
        SubHealth::Disabled { by_host: true } => SubHealth::Disabled { by_host: true },
        SubHealth::Disabled { by_host: false } => SubHealth::Disabled { by_host: false },
        SubHealth::Missing => SubHealth::Missing,
        SubHealth::Unmanaged => SubHealth::Unmanaged,
        SubHealth::Unsupported => SubHealth::Unsupported,
    );
    let mut v = Vec::new();
    for h in &health {
        let (state, detail) = sub_health_row(h);
        assert_eq!(sub_health_from_row(state, detail.clone()).as_ref(), Some(h));
        v.push(match detail {
            Some(d) => format!("{state}/{d}"),
            None => state.to_string(),
        });
    }
    line(&mut out, "SubHealth", "subscription.state/state_detail", &v);

    let holds = every_variant!(
        SyncHoldCause::HostMaintenance => SyncHoldCause::HostMaintenance,
        SyncHoldCause::RefCap => SyncHoldCause::RefCap,
    );
    for c in &holds {
        assert_eq!(SyncHoldCause::parse(c.as_str()), Some(*c));
    }
    let v: Vec<String> = holds.iter().map(|c| c.as_str().into()).collect();
    line(&mut out, "SyncHoldCause", "repo_sync_hold.cause", &v);

    use super::StructureHoldCause;
    let causes = every_variant!(
        StructureHoldCause::Classes => StructureHoldCause::Classes,
        StructureHoldCause::ReachBudget => StructureHoldCause::ReachBudget,
        StructureHoldCause::ReachTimeout => StructureHoldCause::ReachTimeout,
    );
    let v = causes
        .iter()
        .map(|cause| cause.as_str().into())
        .collect::<Vec<_>>();
    line(
        &mut out,
        "StructureHoldCause",
        "repo_structure_hold.cause",
        &v,
    );

    let subjects = every_variant!(
        Subject::Account(_) => Subject::Account("a1".into()),
        Subject::Group(_) => Subject::Group("g1".into()),
        Subject::AllAuthenticated => Subject::AllAuthenticated,
        Subject::NonExternalAuthenticated => Subject::NonExternalAuthenticated,
        Subject::NonRestricted => Subject::NonRestricted,
        Subject::Anonymous => Subject::Anonymous,
    );
    let mut v = Vec::new();
    for s in &subjects {
        let (k, i) = (s.kind_str(), s.id_str());
        assert_eq!(Subject::from_parts(k, i).as_ref(), Some(s));
        v.push(format!("{k}/{i}"));
    }
    line(
        &mut out,
        "Subject",
        "perm_grant.subject_kind/subject_id, suspension.subject_kind/subject_id",
        &v,
    );

    // ---- key encodings ---------------------------------------------------
    let k = repo();
    assert_eq!(RepoKey::decode(&k.encode()).unwrap(), k);
    line(
        &mut out,
        "RepoKey::encode",
        "every repo_key column, repo.fork_of",
        &[k.encode()],
    );
    let v: Vec<String> = acl_units().iter().map(AclUnit::unit_id).collect();
    line(
        &mut out,
        "AclUnit::unit_id",
        "acl_unit.unit_id, perm_grant/suspension/explicit_grant.unit_id",
        &v,
    );

    // ---- JSON columns ----------------------------------------------------
    let caps = HostCaps {
        kind: HostKind::Gitea,
        version: Some("v".into()),
        ref_read_acl: true,
        perm_events: PermEvents::Full,
        lifecycle_events: LifecycleEvents {
            create: true,
            delete: true,
            rename: true,
            transfer: true,
            visibility: true,
            archive: true,
        },
        webhook_kinds: vec![WebhookKind::Repo],
        webhook_signature: SigScheme::BasicAuth,
        user_centric_mode: UserCentric::None,
        repo_centric_perms: RepoCentric::Effective,
        group_expansion: GroupExpansion::Complete,
        push_payload_trust: Trust::Never,
        git_transport: vec![Transport::Https],
        default_concurrency: 4,
    };
    line(&mut out, "HostCaps", "host.caps_json", &[json(&caps)]);
    let v: Vec<String> = every_variant!(
        PermEvents::None => PermEvents::None,
        PermEvents::Membership => PermEvents::Membership,
        PermEvents::Full => PermEvents::Full,
    )
    .iter()
    .map(json)
    .collect();
    line(&mut out, "PermEvents", "host.caps_json .perm_events", &v);
    let v: Vec<String> = every_variant!(
        WebhookKind::System => WebhookKind::System,
        WebhookKind::Group => WebhookKind::Group,
        WebhookKind::Workspace => WebhookKind::Workspace,
        WebhookKind::Project => WebhookKind::Project,
        WebhookKind::Repo => WebhookKind::Repo,
        WebhookKind::StreamEvents => WebhookKind::StreamEvents,
        WebhookKind::ServerHook => WebhookKind::ServerHook,
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "WebhookKind",
        "host.caps_json .webhook_kinds[], subscription.kind",
        &v,
    );
    let v: Vec<String> = every_variant!(
        SigScheme::HmacSha256 { .. } => SigScheme::HmacSha256 { header: "x".into() },
        SigScheme::SharedSecretHeader { .. } => SigScheme::SharedSecretHeader { header: "x".into() },
        SigScheme::BasicAuth => SigScheme::BasicAuth,
        SigScheme::StandardWebhooks => SigScheme::StandardWebhooks,
        SigScheme::None => SigScheme::None,
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "SigScheme",
        "host.caps_json .webhook_signature",
        &v,
    );
    let v: Vec<String> = every_variant!(
        UserCentric::None => UserCentric::None,
        UserCentric::DelegatedToken => UserCentric::DelegatedToken,
        UserCentric::Impersonate => UserCentric::Impersonate,
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "UserCentric",
        "host.caps_json .user_centric_mode",
        &v,
    );
    let v: Vec<String> = every_variant!(
        RepoCentric::None => RepoCentric::None,
        RepoCentric::SelfEvaluated => RepoCentric::SelfEvaluated,
        RepoCentric::ExplicitOnly => RepoCentric::ExplicitOnly,
        RepoCentric::Effective => RepoCentric::Effective,
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "RepoCentric",
        "host.caps_json .repo_centric_perms",
        &v,
    );
    let v: Vec<String> = every_variant!(
        GroupExpansion::None => GroupExpansion::None,
        GroupExpansion::Lossy { .. } => GroupExpansion::Lossy { reason: "r".into() },
        GroupExpansion::Complete => GroupExpansion::Complete,
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "GroupExpansion",
        "host.caps_json .group_expansion",
        &v,
    );
    let v: Vec<String> = every_variant!(Trust::Never => Trust::Never)
        .iter()
        .map(json)
        .collect();
    line(&mut out, "Trust", "host.caps_json .push_payload_trust", &v);
    let v: Vec<String> = every_variant!(
        Transport::Https => Transport::Https,
        Transport::Ssh => Transport::Ssh,
        Transport::Git => Transport::Git,
    )
    .iter()
    .map(json)
    .collect();
    line(&mut out, "Transport", "host.caps_json .git_transport[]", &v);

    let v: Vec<String> = every_variant!(
        LossReason::ExternalSubgroupDropped => LossReason::ExternalSubgroupDropped,
        LossReason::NestingUndocumented => LossReason::NestingUndocumented,
        LossReason::GraphDepth1 => LossReason::GraphDepth1,
        LossReason::Other(_) => LossReason::Other("o".into()),
    )
    .iter()
    .map(json)
    .collect();
    line(&mut out, "LossReason", "perm_snapshot.lossy_json []", &v);
    let v: Vec<String> = every_variant!(
        Granularity::Repo => Granularity::Repo,
        Granularity::RepoRef { .. } => Granularity::RepoRef { patterns: vec!["refs/*".into()] },
    )
    .iter()
    .map(json)
    .collect();
    line(
        &mut out,
        "Granularity",
        "perm_snapshot.granularity_json",
        &v,
    );
    let v: Vec<String> = every_variant!(
        SubScope::System => SubScope::System,
        SubScope::Group(_) => SubScope::Group("g".into()),
        SubScope::Workspace(_) => SubScope::Workspace("w".into()),
        SubScope::Project(_) => SubScope::Project("p".into()),
        SubScope::Repo(_) => SubScope::Repo(HostRepoId::new("g/r").unwrap()),
    )
    .iter()
    .map(json)
    .collect();
    line(&mut out, "SubScope", "subscription.scope_json", &v);
    let marker = RestoreMarker {
        source_instance: Some("i".into()),
        epoch: 1,
        taken_at: 2,
    };
    line(
        &mut out,
        "RestoreMarker",
        "store_meta.value of restore_pending",
        &[json(&marker)],
    );
    // `store_meta`: the value form per key. `restored_at` and the sweep
    // floor are parsed strictly (`Store::restore_status`), the clock mark through `CAST`.
    let v = vec![
        format!("{}=32 lowercase hex", super::restore::INSTANCE),
        format!("{}=RestoreMarker", super::restore::MARKER),
        format!("{}=decimal unix ms", super::restore::RESTORED_AT),
        format!("{}=decimal sweep id", super::restore::SWEEP_FLOOR),
        "clock_high_water=decimal unix ms".to_string(),
    ];
    line(&mut out, "store_meta values", "store_meta.key/value", &v);
    let advertised: BTreeMap<String, String> =
        [("refs/heads/a".to_string(), oid('c').as_str().to_string())].into();
    line(
        &mut out,
        "advertised refs",
        "repo_sync_error.advertised_json",
        &[json(&advertised)],
    );

    // ---- outbox payloads (R55 holds what it cannot decode; R68 bumps) ----
    let causes = every_variant!(
        ChangeCause::Bootstrap => ChangeCause::Bootstrap,
        ChangeCause::Poll => ChangeCause::Poll,
        ChangeCause::Hint => ChangeCause::Hint,
        ChangeCause::PolicyChange => ChangeCause::PolicyChange,
        ChangeCause::Repair => ChangeCause::Repair,
    );
    let v: Vec<String> = causes.iter().map(json).collect();
    line(&mut out, "ChangeCause", "outbox ref .cause", &v);
    let change = RefChange {
        id: [7; 32],
        seq: 0,
        repo: repo(),
        repo_id: "g/r".into(),
        r#ref: "refs/tags/t".into(),
        generation: 3,
        old: Some(tip()),
        new: Some(tip()),
        cause: ChangeCause::Poll,
        reason: Some(DropReason::RefCap),
        observed_at: UnixMillis(5),
        mirror: "m".into(),
    };
    line(
        &mut out,
        "RefChange",
        "outbox ref payload",
        &[json(&change)],
    );
    let v: Vec<String> = every_variant!(
        RepoEvent::Discovered { .. } => RepoEvent::Discovered { repo: repo(), repo_id: "g/r".into() },
        RepoEvent::Renamed { .. } => RepoEvent::Renamed { repo: repo(), from: "a".into(), to: "b".into() },
        RepoEvent::Transferred { .. } => RepoEvent::Transferred { repo: repo(), from: "a".into(), to: "b".into() },
        RepoEvent::VisibilityChanged { .. } => RepoEvent::VisibilityChanged {
            repo: repo(),
            from: Visibility::Private,
            to: Visibility::Public,
        },
        RepoEvent::Archived { .. } => RepoEvent::Archived { repo: repo() },
        RepoEvent::Unarchived { .. } => RepoEvent::Unarchived { repo: repo() },
        RepoEvent::DefaultBranchChanged { .. } => RepoEvent::DefaultBranchChanged {
            repo: repo(),
            from: Some("a".into()),
            to: Some("b".into()),
        },
        RepoEvent::Quarantined { .. } => RepoEvent::Quarantined { repo: repo(), reason: "q".into() },
        RepoEvent::Unsynced { .. } => RepoEvent::Unsynced { repo: repo() },
        RepoEvent::Gone { .. } => RepoEvent::Gone { repo: repo() },
    )
    .iter()
    .map(json)
    .collect();
    line(&mut out, "RepoEvent", "outbox repo payload", &v);
    let modes = acl_modes();
    for m in &modes {
        assert_eq!(AclMode::parse(m.as_str()), Some(*m));
        same_as_serde(m, m.as_str());
    }
    let classes = every_variant!(
        RefClassChange::Assigned { .. } => RefClassChange::Assigned {
            repo: repo(),
            r#ref: "refs/heads/a".into(),
            class: "c".into(),
        },
        RefClassChange::Cleared { .. } => RefClassChange::Cleared {
            repo: repo(),
            r#ref: "refs/heads/a".into(),
        },
        RefClassChange::Mode { mode: AclMode::Repo, .. } => RefClassChange::Mode { repo: repo(), mode: modes[0] },
        RefClassChange::Mode { mode: AclMode::Classes, .. } => RefClassChange::Mode { repo: repo(), mode: modes[1] },
    );
    let delta = AclDelta {
        epoch: 9,
        units: acl_units(),
        ref_classes: classes,
    };
    line(&mut out, "AclDelta", "outbox acl payload", &[json(&delta)]);

    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// The golden's blocks: `(schema version, listing)`.
fn blocks(golden: &str) -> Vec<(i64, String)> {
    let mut out: Vec<(i64, String)> = Vec::new();
    for l in golden.lines() {
        if let Some(v) = l.strip_prefix("schema ") {
            out.push((v.trim().parse().expect("schema N"), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            if !l.is_empty() {
                body.push_str(l);
                body.push('\n');
            }
        } else {
            assert!(
                l.is_empty() || l.starts_with('#'),
                "only comments before the first block: {l:?}"
            );
        }
    }
    out
}

fn diff(old: &str, new: &str) -> String {
    let o: BTreeSet<&str> = old.lines().collect();
    let n: BTreeSet<&str> = new.lines().collect();
    let mut d = String::new();
    for l in o.difference(&n) {
        d.push_str(&format!("- {l}\n"));
    }
    for l in n.difference(&o) {
        d.push_str(&format!("+ {l}\n"));
    }
    d
}

/// The rule (`schema.rs` module docs): a release that changes what it can
/// write into an unchecked column bumps the store schema, so an older
/// release refuses the store with `NewerSchema` instead of crashing on a
/// value it does not know.
#[test]
fn stored_values_are_pinned_to_the_schema_version() {
    let now = listing();
    let blocks = blocks(GOLDEN);
    for w in blocks.windows(2) {
        assert!(w[0].0 < w[1].0, "blocks in increasing schema order");
    }
    let last = blocks.last().map(|(v, l)| (*v, l.as_str()));
    if std::env::var_os(BLESS).is_some() {
        match last {
            Some((v, l)) if v == CURRENT_VERSION && l == now => return,
            Some((v, _)) if v >= CURRENT_VERSION => panic!(
                "refusing to rewrite the block of schema {v}: the listing changed without a \
                 schema bump; add a no-op migration to schema.rs MIGRATIONS first"
            ),
            _ => {}
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN_PATH);
        let mut g = GOLDEN.to_string();
        if !g.ends_with('\n') {
            g.push('\n');
        }
        g.push_str(&format!("\nschema {CURRENT_VERSION}\n{now}"));
        std::fs::write(&path, g).unwrap();
        return;
    }
    let Some((v, pinned)) = last else {
        panic!("{GOLDEN_PATH} has no block: bless it ({BLESS}=1)");
    };
    if pinned != now {
        if v == CURRENT_VERSION {
            panic!(
                "the values this build writes into the store's unchecked columns changed under \
                 schema version {v}. An older release would open this store and crash on them. \
                 Add a no-op migration to schema.rs MIGRATIONS (older releases then refuse the \
                 store with NewerSchema), then re-bless: {BLESS}=1 cargo test -p lanternfish-scm \
                 stored_values. Changed:\n{}",
                diff(pinned, &now)
            );
        }
        panic!(
            "the listing changed and CURRENT_VERSION is {CURRENT_VERSION}, the last block is \
             schema {v}: re-bless ({BLESS}=1 cargo test -p lanternfish-scm stored_values) to \
             append a block. Changed:\n{}",
            diff(pinned, &now)
        );
    }
    assert_eq!(
        v, CURRENT_VERSION,
        "the schema version moved to {CURRENT_VERSION} since the last block (schema {v}): \
         re-bless ({BLESS}=1 cargo test -p lanternfish-scm stored_values) to append its block, \
         so a later value change cannot ride on this bump"
    );
}

/// The blake3 of each golden block's listing (R68 review L3). A block is
/// appended by the bless path and never edited; this pins every block
/// below [`CURRENT_VERSION`] (and may pin the current one) in the test
/// source, so a hand edit of the golden file fails. Add an entry when a
/// bless appends a block; the failure message gives it.
const PINNED_BLOCKS: &[(i64, &str)] = &[
    (
        15,
        "9fcf77e8326424c914793668f594b3349b66f304118b07140255e485a75c6f25",
    ),
    (
        16,
        "9fcf77e8326424c914793668f594b3349b66f304118b07140255e485a75c6f25",
    ),
    (
        17,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
    (
        18,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
    (
        19,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
    (
        20,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
    (
        21,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
    (
        22,
        "1e292abc4f1c87e397275528d9b88d79406bcfa6e2220a8c550d7801b1c0a8db",
    ),
];

fn block_hash(listing: &str) -> String {
    blake3::hash(listing.as_bytes()).to_hex().to_string()
}

/// Earlier blocks are append-only: each is pinned by hash in the source,
/// and none is removed.
#[test]
fn golden_blocks_are_never_edited() {
    let blocks = blocks(GOLDEN);
    for (v, listing) in &blocks {
        let got = block_hash(listing);
        match PINNED_BLOCKS.iter().find(|(p, _)| p == v) {
            Some((_, want)) => assert_eq!(
                &got, want,
                "the golden block of schema {v} was edited: blocks are append only (restore it \
                 from git; a changed listing needs a schema bump and a new block)"
            ),
            None => assert!(
                *v >= CURRENT_VERSION,
                "the golden block of schema {v} is not pinned: add ({v}, \"{got}\") to \
                 PINNED_BLOCKS"
            ),
        }
    }
    for (v, _) in PINNED_BLOCKS {
        assert!(
            blocks.iter().any(|(b, _)| b == v),
            "the golden block of schema {v} was removed: blocks are append only"
        );
    }
}

/// How a text or blob column is covered.
enum Class {
    /// Its values are a listing line (the line's name).
    Pinned(&'static [&'static str]),
    /// A `CHECK (<column> IN (…))` in the schema: a new value needs a
    /// migration anyway.
    Check,
    /// Not a closed set, or never read into one; the reason says why an
    /// unknown value cannot crash or mislead an older reader.
    Opaque(&'static str),
}

use Class::{Check, Opaque, Pinned};

const ID: Class = Opaque("an id, name, URL, path or hash, stored as given; never parsed");
const FREE: Class = Opaque("free text for operators; never parsed");
const OID: Class =
    Opaque("a git object id, checked as 40 or 64 hex digits on read (both object formats)");
const NO_WRITER: Class = Opaque("no writer in this build (design table, unused)");

/// Every text and blob column of the migrated schema, with its class.
/// Integer and real columns are left out: they hold counts, times and
/// flags, read as numbers, never as a closed set.
const COLUMNS: &[(&str, Class)] = &[
    ("account_link.account_id", ID),
    ("account_link.host_id", ID),
    ("account_link.link_source", Check),
    ("account_link.principal_id", ID),
    ("acl_mode.mode", Check),
    ("acl_mode.repo_key", Pinned(&["RepoKey::encode"])),
    ("acl_structure.base_url", ID),
    ("acl_structure.repo_id", ID),
    ("acl_structure.repo_key", Pinned(&["RepoKey::encode"])),
    (
        "acl_structure.structure_json",
        Opaque(
            "versioned by acl_structure.version: a row of another version is dropped and \
             derived again (R52)",
        ),
    ),
    ("acl_unit.kind", Check),
    (
        "acl_unit.ref_patterns_json",
        Opaque("an ACL class name taken from the host's rules; never parsed"),
    ),
    ("acl_unit.repo_key", Pinned(&["RepoKey::encode"])),
    ("acl_unit.unit_id", Pinned(&["AclUnit::unit_id"])),
    ("alert.detail", FREE),
    ("alert.host_id", ID),
    (
        "alert.kind",
        Opaque(
            "only counted by equality with a kind this build writes; an unknown kind is not counted",
        ),
    ),
    ("delete_hold.ref_name", ID),
    ("delete_hold.repo_key", Pinned(&["RepoKey::encode"])),
    (
        "explicit_grant.granted_by",
        Opaque(
            "the writer's source name, matched by equality; rows of an unknown source are another writer's",
        ),
    ),
    (
        "explicit_grant.principal_or_group",
        Opaque(
            "matched by equality (explicit_principal_key); an unknown form matches nothing and grants nothing",
        ),
    ),
    ("enroll_meta.key_id", ID),
    ("enrolled_audit.account_id", ID),
    ("enrolled_audit.action", Check),
    ("enrolled_audit.host_id", ID),
    ("enrolled_audit.note", FREE),
    ("enrolled_audit.principal_id", ID),
    ("enrolled_id.principal_id", ID),
    ("enrolled_link.account_id", ID),
    ("enrolled_link.host_id", ID),
    ("enrolled_link.principal_id", ID),
    ("enrolled_principal.display", FREE),
    ("enrolled_principal.kind", Check),
    ("enrolled_principal.principal_id", ID),
    ("enrolled_principal.row_mac", ID),
    ("enrolled_principal.state", Check),
    ("enrolled_principal.suspended_by", Check),
    ("enrolled_principal.token_mac", ID),
    ("enrolled_tombstone.kind", Check),
    ("enrolled_tombstone.principal_id", ID),
    ("enrolled_tombstone.token_mac", ID),
    ("explicit_grant.unit_id", Pinned(&["AclUnit::unit_id"])),
    ("group_member.account_id", ID),
    ("group_member.group_id", ID),
    ("group_member.host_id", ID),
    ("hint.kind", NO_WRITER),
    ("hint.repo_key", NO_WRITER),
    ("hint.subscription_id", NO_WRITER),
    ("host.base_url", ID),
    ("host.caps_json", Pinned(&["HostCaps", "HostKind serde"])),
    ("host.config_json", NO_WRITER),
    ("host.guard_mode", Pinned(&["GuardMode"])),
    ("host.host_id", ID),
    ("host.kind", Pinned(&["HostKind"])),
    ("host.version", FREE),
    ("host_budget.host_id", ID),
    (
        "host_budget.memo_json",
        Opaque(
            "a memo that does not parse is ignored and the configured budget used (sync start_budget)",
        ),
    ),
    ("identity.cred_kind", NO_WRITER),
    ("identity.host_id", NO_WRITER),
    ("identity.identity_id", NO_WRITER),
    ("identity.last_error", NO_WRITER),
    ("identity.principal_id", NO_WRITER),
    ("identity.role", Check),
    ("identity.scopes_json", NO_WRITER),
    ("identity.secret_ref", NO_WRITER),
    ("identity.state", NO_WRITER),
    ("idp_link_order.account_id", ID),
    ("idp_link_order.host_id", ID),
    ("idp_link_order.principal_id", ID),
    ("idp_link_retirement.account_id", ID),
    ("idp_link_retirement.host_id", ID),
    ("idp_link_retirement.principal_id", ID),
    (
        "inventory_cursor.cursor",
        Opaque("the host's own page token, passed back to it"),
    ),
    ("inventory_cursor.host_id", ID),
    ("inventory_cursor.identity_id", ID),
    (
        "outbox.event_id",
        Opaque(
            "R55 writer invariant: 32 bytes (store::tests::\
             every_written_outbox_row_has_a_32_byte_id_and_json); changing it needs a bump",
        ),
    ),
    ("outbox.kind", Check),
    (
        "outbox.payload_json",
        Pinned(&["RefChange", "RepoEvent", "AclDelta"]),
    ),
    ("outbox.ref_name", ID),
    ("outbox.repo_key", Pinned(&["RepoKey::encode"])),
    ("perm_deny_pending.host_id", ID),
    ("perm_deny_pending.repo_key", Pinned(&["RepoKey::encode"])),
    ("perm_deny_pending.subject_id", Pinned(&["Subject"])),
    ("perm_deny_pending.subject_kind", Pinned(&["Subject"])),
    ("perm_deny_pending.unit_id", Pinned(&["AclUnit::unit_id"])),
    ("perm_grant.subject_id", Pinned(&["Subject"])),
    ("perm_grant.subject_kind", Check),
    ("perm_grant.unit_id", Pinned(&["AclUnit::unit_id"])),
    ("perm_snapshot.granularity_json", Pinned(&["Granularity"])),
    ("perm_snapshot.host_id", ID),
    ("perm_snapshot.identity_id", ID),
    ("perm_snapshot.lossy_json", Pinned(&["LossReason"])),
    ("perm_snapshot.scope_kind", Check),
    (
        "perm_snapshot.subject",
        Opaque(
            "matched by equality with SnapshotScope::subject; an unknown form matches no scope (no grants)",
        ),
    ),
    ("perm_snapshot.visibility", Pinned(&["Visibility"])),
    (
        "ref_class.class_id",
        Opaque("an ACL class name taken from the host's rules; never parsed"),
    ),
    ("ref_class.ref_name", ID),
    ("ref_class.repo_key", Pinned(&["RepoKey::encode"])),
    ("ref_dropped.oid", OID),
    ("ref_dropped.reason", Pinned(&["DropReason"])),
    ("ref_dropped.ref_name", ID),
    ("ref_dropped.repo_key", Pinned(&["RepoKey::encode"])),
    ("ref_generation.ref_name", ID),
    ("ref_generation.repo_key", Pinned(&["RepoKey::encode"])),
    ("ref_tip.oid", OID),
    ("ref_tip.peeled", OID),
    ("ref_tip.ref_name", ID),
    ("ref_tip.repo_key", Pinned(&["RepoKey::encode"])),
    ("ref_tip_left.commit_oid", OID),
    ("ref_tip_left.ref_name", ID),
    ("ref_tip_left.repo_key", Pinned(&["RepoKey::encode"])),
    ("repo.clone_url", ID),
    ("repo.default_branch", ID),
    ("repo.fork_of", Pinned(&["RepoKey::encode"])),
    ("repo.guest_audience", Pinned(&["GuestAudience"])),
    ("repo.host_id", ID),
    ("repo.host_repo_id", ID),
    ("repo.meta_etag", ID),
    ("repo.mirror_path", ID),
    ("repo.perm_state", Check),
    ("repo.repo_id", ID),
    ("repo.repo_key", Pinned(&["RepoKey::encode"])),
    ("repo.state", Check),
    ("repo.visibility", Pinned(&["Visibility"])),
    ("repo_structure_hold.cause", Pinned(&["StructureHoldCause"])),
    ("repo_structure_hold.repo_key", Pinned(&["RepoKey::encode"])),
    (
        "repo_sync_error.advertised_json",
        Pinned(&["advertised refs"]),
    ),
    ("repo_sync_error.kind", Check),
    (
        "repo_sync_error.msg_id",
        Opaque("git's fsck message id, shown to operators; never parsed"),
    ),
    ("repo_sync_error.object", OID),
    ("repo_sync_error.repo_key", Pinned(&["RepoKey::encode"])),
    ("repo_sync_hold.cause", Pinned(&["SyncHoldCause"])),
    ("repo_sync_hold.repo_key", Pinned(&["RepoKey::encode"])),
    ("repo_unnameable.repo_key", Pinned(&["RepoKey::encode"])),
    ("schedule.last_error", FREE),
    ("schedule.repo_key", Pinned(&["RepoKey::encode"])),
    ("schedule.tier", Pinned(&["Tier"])),
    (
        "store_meta.key",
        Opaque("readers look up the keys they know; an unknown key is never read"),
    ),
    (
        "store_meta.value",
        Pinned(&["RestoreMarker", "store_meta values"]),
    ),
    ("subscription.created_by", ID),
    ("subscription.host_id", ID),
    ("subscription.host_sub_id", ID),
    ("subscription.kind", Pinned(&["WebhookKind"])),
    ("subscription.recall_window_json", NO_WRITER),
    ("subscription.scope_json", Pinned(&["SubScope"])),
    ("subscription.secret_ref", ID),
    ("subscription.state", Pinned(&["SubHealth"])),
    ("subscription.state_detail", Pinned(&["SubHealth"])),
    ("subscription.sub_token_hash", ID),
    ("subscription.subscription_id", ID),
    ("suspension.reason", FREE),
    ("suspension.scope_host", ID),
    (
        "suspension.scope_kind",
        Opaque(
            "matched by equality with SnapshotScope::kind_str; an unknown kind is never lifted (stays suspended)",
        ),
    ),
    (
        "suspension.scope_subject",
        Opaque(
            "matched by equality with SnapshotScope::subject; an unknown form is never lifted (stays suspended)",
        ),
    ),
    ("suspension.subject_id", Pinned(&["Subject"])),
    ("suspension.subject_kind", Pinned(&["Subject"])),
    ("suspension.unit_id", Pinned(&["AclUnit::unit_id"])),
    ("sweep.host_id", ID),
    ("sweep.identity_id", ID),
    (
        "sweep.kind",
        Opaque(
            "only matched by equality with repo or user; a sweep of an unknown kind counts as no sweep (older freshness)",
        ),
    ),
    ("workspace_pin.host_id", ID),
    (
        "workspace_pin.slug",
        Opaque("a configured workspace slug, lower-cased; matched by equality, never parsed"),
    ),
    ("workspace_pin.source", Check),
    (
        "workspace_pin.uuid",
        Opaque(
            "a Bitbucket uuid in norm_uuid's form; compared by equality, and a form \
             norm_uuid does not know is refused (fails closed)",
        ),
    ),
];

/// A new text or blob column fails here until [`COLUMNS`] classifies it,
/// and every class is checked against the schema or the listing.
#[test]
fn every_text_column_is_classified() {
    let mut conn = Connection::open_in_memory().unwrap();
    Store::migrate(&mut conn).unwrap();
    let mut st = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master WHERE type = 'table'
               AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    let tables: Vec<(String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for (t, sql) in &tables {
        let mut c = conn
            .prepare(&format!("SELECT name, type FROM pragma_table_info('{t}')"))
            .unwrap();
        let cols: Vec<(String, String)> = c
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, ty) in cols {
            if matches!(ty.to_ascii_uppercase().as_str(), "TEXT" | "BLOB" | "") {
                found.insert(format!("{t}.{name}"), sql.clone());
            }
        }
    }
    let classified: BTreeMap<&str, &Class> = COLUMNS.iter().map(|(c, k)| (*c, k)).collect();
    assert_eq!(classified.len(), COLUMNS.len(), "a column is listed once");
    let unclassified: Vec<&String> = found
        .keys()
        .filter(|c| !classified.contains_key(c.as_str()))
        .collect();
    assert!(
        unclassified.is_empty(),
        "classify these store columns in stored_values::COLUMNS (pin their values, or say why \
         a reader cannot crash on or misread a value it does not know): {unclassified:?}"
    );
    let stale: Vec<&&str> = classified
        .keys()
        .filter(|c| !found.contains_key(**c))
        .collect();
    assert!(stale.is_empty(), "no such text column: {stale:?}");
    let listing = listing();
    let names: BTreeSet<&str> = listing
        .lines()
        .map(|l| l.split(" (").next().unwrap())
        .collect();
    for (col, class) in COLUMNS {
        let (_, column) = col.split_once('.').unwrap();
        match class {
            Pinned(lines) => {
                for name in *lines {
                    assert!(names.contains(name), "{col}: no listing line {name:?}");
                }
            }
            Check => {
                let sql = &found[*col];
                assert!(
                    sql.contains(&format!("CHECK ({column} IN")),
                    "{col}: no CHECK ({column} IN …) in its table"
                );
            }
            Opaque(reason) => assert!(!reason.is_empty()),
        }
    }
}

/// The rule's no-op migration: a comment-only batch runs.
#[test]
fn a_comment_only_migration_runs() {
    let mut conn = Connection::open_in_memory().unwrap();
    Store::migrate(&mut conn).unwrap();
    conn.execute_batch("-- R00: no-op, a new stored value")
        .unwrap();
}
