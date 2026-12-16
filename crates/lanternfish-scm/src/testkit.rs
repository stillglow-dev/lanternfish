//! Test-only building blocks shared by the reconciler, scheduler and driver
//! tests: a store with one host, a generous budget, the default policy, and
//! an in-memory remote/fetcher pair for scale tests (the real-git paths use
//! [`crate::testgit`] bare remotes instead).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::advertise::{Advertisement, Advertiser};
use crate::caps::{HostCaps, HostKind};
use crate::cost::{Bucket, BucketKind, Budget, LimitSource, TierShares};
use crate::error::{BucketId, HostError};
use crate::fetch::{FetchOutcome, LocalTip, MirrorHandle, MirrorLock, RefFetcher};
use crate::gitx::GitCred;
use crate::guard::GuardMode;
use crate::host::{GitRemote, Identity};
use crate::model::{HostId, IdentityId, Oid, RefTip, RepoKey};
use crate::policy::{PolicyDoc, PolicySet};
use crate::store::{HostRecord, Store, default_path};

pub fn open_store(dir: &Path, host: &HostId) -> Store {
    let mut s = Store::open(&default_path(dir)).unwrap();
    s.upsert_host(
        &HostRecord {
            id: host.clone(),
            base_url: String::new(),
            caps: HostCaps::defaults(HostKind::PlainGit),
            guard_mode: GuardMode::FailClosed,
        },
        crate::model::UnixMillis(1),
    )
    .unwrap();
    s
}

/// A budget that never refuses (one huge token bucket named `bucket`).
pub fn budget(bucket: &str) -> Budget {
    Budget::new(
        vec![Bucket {
            id: BucketId(bucket.into()),
            kind: BucketKind::TokenBucket {
                capacity: 1e12,
                refill_per_s: 1e12,
            },
            source: LimitSource::Configured,
        }],
        TierShares::default(),
        0.0,
    )
    .unwrap()
}

pub fn default_policy() -> PolicySet {
    PolicySet::compile(&PolicyDoc::default()).unwrap()
}

pub fn policy(json: &str) -> PolicySet {
    PolicySet::compile(&serde_json::from_str(json).unwrap()).unwrap()
}

pub fn identity(host: &HostId) -> Identity {
    Identity {
        id: IdentityId("sync".into()),
        host: host.clone(),
    }
}

/// A deterministic 40-hex oid for `n`.
pub fn oid(n: u64) -> Oid {
    Oid::new(format!("{n:040x}")).unwrap()
}

/// In-memory remotes keyed by URL: ref name to oid. Every value is a
/// commit; there are no tags of non-commits here.
#[derive(Debug, Default)]
pub struct FakeRemotes {
    pub refs: Mutex<BTreeMap<String, BTreeMap<String, Oid>>>,
    /// URLs whose fetches go over the mirror cap.
    pub over_cap: Mutex<BTreeSet<String>>,
    /// Advertise calls per URL.
    pub advertised: Mutex<BTreeMap<String, u64>>,
    /// Refs requested by fetches, per URL.
    pub fetched: Mutex<BTreeMap<String, Vec<String>>>,
    /// Mirror contents, keyed by mirror path.
    mirrors: Mutex<BTreeMap<PathBuf, BTreeMap<String, Oid>>>,
}

impl FakeRemotes {
    pub fn set(&self, url: &str, name: &str, o: Oid) {
        self.refs
            .lock()
            .unwrap()
            .entry(url.into())
            .or_default()
            .insert(name.into(), o);
    }
    pub fn get(&self, url: &str) -> BTreeMap<String, Oid> {
        self.refs
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .unwrap_or_default()
    }
}

/// The advertiser half of [`FakeRemotes`].
#[derive(Debug)]
pub struct FakeAdvertiser<'a>(pub &'a FakeRemotes);

impl Advertiser for FakeAdvertiser<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        _cred: &GitCred,
        _known: &std::sync::Arc<std::collections::BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        *self
            .0
            .advertised
            .lock()
            .unwrap()
            .entry(remote.url.clone())
            .or_default() += 1;
        let refs = self.0.get(&remote.url);
        Ok(Advertisement {
            head: refs
                .contains_key("refs/heads/main")
                .then(|| "refs/heads/main".to_string()),
            tips: refs
                .into_iter()
                .map(|(name, oid)| RefTip {
                    name,
                    oid,
                    peeled: None,
                })
                .collect(),
            ..Default::default()
        })
    }
}

/// The fetcher half of [`FakeRemotes`]: mirrors are maps, a fetch copies
/// the remote's **current** tip for each requested ref.
#[derive(Debug)]
pub struct FakeFetcher<'a> {
    pub remotes: &'a FakeRemotes,
    pub root: PathBuf,
}

impl RefFetcher for FakeFetcher<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        let dir = crate::fetch::mirror_dir(&self.root, key);
        self.remotes
            .mirrors
            .lock()
            .unwrap()
            .entry(dir.clone())
            .or_default();
        Ok(MirrorHandle { dir })
    }
    fn lock(&self, _m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        Ok(MirrorLock::unleased())
    }
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        Ok(self.remotes.mirrors.lock().unwrap()[&m.dir]
            .iter()
            .map(|(n, o)| {
                (
                    n.clone(),
                    LocalTip {
                        tip: RefTip {
                            name: n.clone(),
                            oid: o.clone(),
                            peeled: None,
                        },
                        is_commit: true,
                    },
                )
            })
            .collect())
    }
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        _cred: &GitCred,
        _max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.remotes
            .fetched
            .lock()
            .unwrap()
            .entry(url.into())
            .or_default()
            .extend(refs.iter().cloned());
        if self.remotes.over_cap.lock().unwrap().contains(url) {
            return Ok(FetchOutcome::OverCap("fake cap".into()));
        }
        let remote = self.remotes.get(url);
        let mut mirrors = self.remotes.mirrors.lock().unwrap();
        let local = mirrors.get_mut(&m.dir).unwrap();
        for r in refs {
            let Some(o) = remote.get(r) else {
                // git fails the whole fetch when a requested ref is gone.
                return Err(HostError::Transient {
                    detail: format!("couldn't find remote ref {r}"),
                });
            };
            local.insert(r.clone(), o.clone());
        }
        Ok(FetchOutcome::Done)
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        let mut mirrors = self.remotes.mirrors.lock().unwrap();
        let local = mirrors.get_mut(&m.dir).unwrap();
        for r in refs {
            local.remove(r);
        }
        Ok(())
    }
    fn ensure_lossless_refs(&self, _m: &MirrorHandle) -> Result<bool, HostError> {
        Ok(true)
    }
}
