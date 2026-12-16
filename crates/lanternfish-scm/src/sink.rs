//! Outbound seams (design §1.2). The indexer, the query server's ACL layer
//! and the catalog implement these; this crate never calls them directly
//! from a reconcile, only from the outbox dispatcher.
//!
//! `RefFetcher` (also §1.2) lands with the fetcher in a later slice.

use serde::{Deserialize, Serialize};

use crate::model::{AclUnit, HostId, PrincipalId, RefChange, RepoEvent, RepoKey, UnixMillis};

/// Consumer of ref movements. Delivery is at-least-once in outbox order per
/// repo; the sink must treat [`RefChange::id`] as an idempotency key.
///
/// One exception (R55): a row written by a newer release that this build
/// cannot decode is held in place and the rows after it are delivered
/// (`Store::dispatch_pass`), so a sink must not derive state from the
/// sequence of events or rely on seeing every event: it reads the store. After a roll forward the held
/// row arrives after rows that came later.
pub trait RefChangeSink: Send + Sync {
    /// Returning `Ok` acknowledges every event in the batch.
    fn deliver(&self, batch: &[RefChange]) -> anyhow::Result<()>;
}

/// A change in permission state, published at an `acl_epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclDelta {
    pub epoch: u64,
    /// Units whose readers changed (added, removed, suspended, lifted).
    pub units: Vec<AclUnit>,
    /// (Merge item M9.) Ref → ACL-class assignments that changed, on hosts
    /// with `ref_read_acl` (Gerrit). A ref with no assignment is in no unit
    /// and visible to nobody; the index keys dedup and occurrence maps by
    /// class. Empty on every other host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_classes: Vec<RefClassChange>,
}

/// One ref's class assignment changing (M9, design §19.5).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefClassChange {
    /// `ref` is now in `class` (and only there): it is visible exactly to
    /// the readers of `AclUnit::RepoRefClass { repo, class }`.
    Assigned {
        repo: RepoKey,
        r#ref: String,
        class: String,
    },
    /// `ref` is in no class any more: visible to nobody.
    Cleared { repo: RepoKey, r#ref: String },
    /// The repo's layout is now `mode`. In `Repo` mode every ref is
    /// visible exactly to the readers of `AclUnit::Repo { repo }` and no
    /// ref has a class; in `Classes` mode a ref without an assignment is
    /// visible to nobody. Published before the assignments it governs.
    Mode {
        repo: RepoKey,
        mode: crate::model::AclMode,
    },
}

/// Consumer of permission state (published ACL epochs).
///
/// R55: a row written by a newer release that this build cannot decode is
/// held in place and later rows are delivered (`Store::dispatch_pass`), so
/// a sink must not derive state from the order of events or rely on seeing
/// every event: a held row is skipped here and, after a roll forward,
/// arrives after rows that came later. Read state from the store.
pub trait AclSink: Send + Sync {
    fn publish(&self, delta: &AclDelta) -> anyhow::Result<()>;
}

/// What a principal may see right now (design §1.2, §4.6). Carries only
/// facts about the principal's own grants and about hosts as a whole, so it
/// can never reveal another principal's repos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalView {
    pub units: Vec<AclUnit>,
    pub perm_as_of: Option<UnixMillis>,
    pub perm_staleness_s: u64,
    pub incomplete_hosts: Vec<HostId>,
    pub suspended: u32,
}

/// Read side for the query path.
pub trait PermView: Send + Sync {
    fn principal_view(&self, p: &PrincipalId) -> anyhow::Result<PrincipalView>;
    fn acl_epoch(&self) -> u64;
    /// (M9.) The class a ref of a `ref_read_acl` repo is assigned to.
    /// `None` means visible to nobody; the default answers `None` for every
    /// ref, which can only under-grant.
    fn ref_class(&self, _repo: &RepoKey, _ref_name: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    /// (M9.) The layout of a `ref_read_acl` repo (`None`: not derived yet,
    /// so nothing in it is visible).
    fn acl_mode(&self, _repo: &RepoKey) -> anyhow::Result<Option<crate::model::AclMode>> {
        Ok(None)
    }
}

/// Repo lifecycle consumer. Today only the daemon's indexer wake-up
/// implements it (`indexer::Wake`, which marks the index dirty); renames,
/// purges and every other repo change are read from the store, not from
/// these events.
///
/// R55: a row written by a newer release that this build cannot decode is
/// held in place and later rows are delivered (`Store::dispatch_pass`), so
/// a sink must not derive state from the order of events or rely on seeing
/// every event: a held row is skipped here and, after a roll forward,
/// arrives after rows that came later. Read state from the store.
pub trait RepoEventSink: Send + Sync {
    fn deliver(&self, batch: &[RepoEvent]) -> anyhow::Result<()>;
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::Mutex;

    /// An in-memory recorder that dedupes on the idempotency key.
    #[derive(Debug, Default)]
    pub struct Recorder {
        pub seen: Mutex<Vec<RefChange>>,
    }

    impl RefChangeSink for Recorder {
        fn deliver(&self, batch: &[RefChange]) -> anyhow::Result<()> {
            let mut seen = self.seen.lock().unwrap();
            for c in batch {
                if !seen.iter().any(|s| s.id == c.id) {
                    seen.push(c.clone());
                }
            }
            Ok(())
        }
    }

    #[test]
    fn sinks_are_object_safe() {
        let r: Box<dyn RefChangeSink> = Box::new(Recorder::default());
        r.deliver(&[]).unwrap();
    }
}
