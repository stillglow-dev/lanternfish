//! `lanternfish-daemon unquarantine` (R50): take a quarantined repository
//! back to `active` so the next sync round fetches it again.
//!
//! A fetch that takes a mirror over its size cap quarantines the repository
//! (`lanternfish-scm` `reconcile.rs`, `quarantine`), and nothing else ever
//! ends that: the reconcile skips every state but `active`, the schedule
//! parks it at the ceiling, and nothing prunes a mirror, so its objects
//! never shrink. This command, with every daemon process stopped:
//!
//! 1. refuses, changing nothing, when a daemon holds the `data_dir` lock,
//!    the store cannot be opened, the repository is unknown or not
//!    quarantined, its mirror path is not the one the store and config
//!    derive (a symlink included), or its mirror is still over the cap
//!    (measured as the post-fetch check measures it,
//!    [`lanternfish_scm::fetch::mirror_object_bytes`], less the temporary
//!    files of killed fetches the next fetch removes first,
//!    [`lanternfish_scm::fetch::mirror_temp_bytes`]) and `--delete-mirror`
//!    was not given: the first fetch would quarantine it again;
//! 2. backs the store up ([`lanternfish_scm::store::backup`]) to a
//!    timestamped sibling of the store file ([`backup_path`]);
//! 3. with `--delete-mirror`, removes the mirror copies an interrupted
//!    earlier run moved aside (after the same confinement checks; without
//!    the flag they are only reported, `stale_asides`), and, when it is
//!    over the cap, that one repository's mirror (renamed aside first, so a
//!    failed removal never leaves a half-deleted mirror at its path), so
//!    the next sync re-clones it in full;
//! 4. in one store transaction ([`Store::unquarantine`]): `active` through
//!    the same state change as every other (epoch bump included), due at
//!    once, overdue deadline reset, the quarantine's `repo_cap` drops
//!    deleted when the repository stores no ref. No outbox event (see
//!    [`Store::unquarantine`]): the trace is the JSON summary, the
//!    `repo_unquarantined` log event and the backup.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use lanternfish_scm::fetch::{
    DEFAULT_MAX_MIRROR_BYTES, MARKER, marker_repo_key, mirror_cap, mirror_dir, mirror_object_bytes,
    mirror_temp_bytes,
};
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::reconcile::meta_of;
use lanternfish_scm::store::{self, RepoRecord, RepoState, Store};
use serde_json::{Value, json};

use crate::config::{Config, HostConfig, LogLevel};
use crate::log;
use crate::restore::{LockMode, lock_data_dir};

/// What to recover.
#[derive(Debug, Clone)]
pub struct Request {
    /// The repository id as searchers and the logs name it
    /// (`<host display>/<path>`, the `repo` of `startup_unserved`).
    pub repo: String,
    /// Remove the repository's mirror when it is over the cap.
    pub delete_mirror: bool,
}

/// The backup the command writes before changing anything:
/// `<data_dir>/scm/state.sqlite.unquarantine-<unix ms>`.
pub fn backup_path(cfg: &Config, now: UnixMillis) -> PathBuf {
    let mut s = cfg.store_path().into_os_string();
    s.push(format!(".unquarantine-{}", now.0));
    PathBuf::from(s)
}

/// Run the command at `now` (module docs). Returns the summary printed as
/// JSON.
pub fn unquarantine(cfg: &Config, req: &Request, now: UnixMillis) -> Result<Value> {
    let ids = lanternfish_scm::secfile::Ids::current();
    // Creates nothing (unlike `run`'s and `restore`'s `prepare`): a missing
    // data_dir has no store to recover, and git is not run here.
    if crate::preflight::check_data_dir(&cfg.data_dir, false, ids)?
        == crate::preflight::DataDir::WillCreate
    {
        bail!(
            "data_dir {} does not exist: nothing to recover",
            cfg.data_dir.display()
        );
    }
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Exclusive)?;
    let path = cfg.store_path();
    ensure!(path.is_file(), "no store at {}", path.display());
    let mut st = Store::open(&path).with_context(|| format!("opening {}", path.display()))?;

    let (host, rec) = find(cfg, &st, &req.repo)?;
    if rec.state != RepoState::Quarantined {
        bail!(
            "repository {} is {}, not quarantined: nothing to do",
            req.repo,
            rec.state.as_str()
        );
    }
    let mirrors_root = cfg.mirrors_root();
    let mirror = mirror_dir(&mirrors_root, &rec.key);
    if let Some(p) = &rec.mirror_path {
        ensure!(
            p == &mirror,
            "repository {}: the store names its mirror {}, not {}; refusing",
            req.repo,
            p.display(),
            mirror.display()
        );
    }
    let present = check_mirror_path(&mirrors_root, &mirror, &rec)
        .with_context(|| format!("repository {}", req.repo))?;
    // Mirrors an interrupted earlier run moved aside (renamed, then killed
    // before its removal or its store change). Checked now so that, with
    // the flag, they are removed only after the same confinement checks.
    let asides = stale_asides(&mirror).with_context(|| format!("repository {}", req.repo))?;
    if req.delete_mirror {
        for a in &asides {
            check_aside(&mirrors_root, a, &rec)
                .with_context(|| format!("repository {}", req.repo))?;
        }
    }
    let policy = host.policy()?;
    let cap = mirror_cap(
        policy.select(&meta_of(&rec)).max_mirror_bytes,
        DEFAULT_MAX_MIRROR_BYTES,
    );
    // Temporary files of killed fetches are not objects, and the next fetch
    // removes them before it counts (R75). One an orphaned git of a crashed
    // daemon still writes holds that fetch back (a retry) until it is stale,
    // never counted. Only measured here: a refusal changes nothing.
    let bytes = if present {
        mirror_object_bytes(&mirror).saturating_sub(mirror_temp_bytes(&mirror))
    } else {
        0
    };
    let over = bytes > cap;
    if over && !req.delete_mirror {
        bail!(
            "repository {}: its mirror is {bytes} bytes against a cap of {cap} bytes and would \
             be quarantined again at its next fetch; the content on the code host must first \
             fit under the cap, with room for at least what later fetches add, then run again \
             with --delete-mirror to remove the mirror and re-clone it in full (nothing was \
             changed)",
            req.repo
        );
    }

    let backup = backup_path(cfg, now);
    store::backup(&path, &backup, now).with_context(|| {
        format!(
            "backing up {} to {} (nothing was changed)",
            path.display(),
            backup.display()
        )
    })?;

    if req.delete_mirror {
        for a in &asides {
            std::fs::remove_dir_all(a).with_context(|| {
                format!(
                    "repository {}: removing {} (left by an earlier run); the store was not \
                     changed; run the command again",
                    req.repo,
                    a.display()
                )
            })?;
        }
    }
    let deleted = over && present;
    if deleted {
        remove_mirror(&mirror, now).with_context(|| {
            format!(
                "repository {}: the store was not changed; run the command again",
                req.repo
            )
        })?;
    }
    // The clone is gone when this run removed it, or when an interrupted
    // earlier run moved it aside: either way the next sync re-clones.
    let mirror_gone = deleted || (!present && !asides.is_empty());
    let done = st.unquarantine(&rec.key, now).map_err(|e| {
        let changed = if deleted {
            "its mirror was removed but the store was not changed; run the command again"
        } else {
            "nothing was changed"
        };
        // Both store refusals name the store key, which for a plain-git
        // host is the clone URL: fixed texts instead.
        let why = match e {
            store::StoreError::UnknownRepo(_) => "it is no longer in the store".to_string(),
            store::StoreError::InvalidUpdate(_) => "it is no longer quarantined".to_string(),
            other => other.to_string(),
        };
        anyhow!("repository {}: {why} ({changed})", req.repo)
    })?;

    let mut next = if present && !deleted {
        "the next sync round fetches the repository (it is due at once); until that succeeds it \
         is disclosed as possibly behind its code host"
            .to_string()
    } else {
        "the next sync round re-clones the repository in full (every desired ref, up to the cap); \
         its content is not served until that sync recreates the mirror, then served as possibly \
         behind its code host until the fetch and the next index run complete"
            .to_string()
    };
    if !asides.is_empty() && !req.delete_mirror {
        next.push_str(&format!(
            "; {} mirror copies an interrupted earlier run moved aside are left in place \
             (stale_asides): nothing reads them, delete them by hand",
            asides.len()
        ));
    }
    let asides: Vec<String> = asides.iter().map(|a| a.display().to_string()).collect();
    log::event(
        LogLevel::Warn,
        "sync",
        "repo_unquarantined",
        &[
            ("host", Value::from(host.id.as_str())),
            ("repo", Value::from(req.repo.as_str())),
            ("mirror_bytes", Value::from(bytes)),
            ("cap_bytes", Value::from(cap)),
            ("mirror_deleted", Value::from(mirror_gone)),
            ("stale_asides", Value::from(asides.len())),
            ("backup", Value::from(backup.display().to_string())),
        ],
    );
    Ok(json!({
        "repo": req.repo,
        "host": host.id,
        "previous_state": RepoState::Quarantined.as_str(),
        "state": RepoState::Active.as_str(),
        "mirror": mirror.display().to_string(),
        "mirror_bytes": bytes,
        "cap_bytes": cap,
        "mirror_deleted": mirror_gone,
        "stale_asides": asides,
        "stale_asides_removed": req.delete_mirror && !asides.is_empty(),
        "backup": backup.display().to_string(),
        "acl_epoch": done.epoch,
        "next": next,
        "note": "the backup holds source metadata and permission data: protect it like \
                 data_dir; restoring it resets every permission until the next sync",
    }))
}

/// The configured host and store record of the repository `id` (its
/// `repo_id`). Refuses an id no configured host's store records hold, one
/// held only by `gone` records, and an ambiguous one.
fn find<'c>(cfg: &'c Config, st: &Store, id: &str) -> Result<(&'c HostConfig, RepoRecord)> {
    let mut live = Vec::new();
    let mut gone = false;
    for h in &cfg.hosts {
        let Ok(hid) = HostId::new(h.id.clone()) else {
            continue;
        };
        for r in st.repos_for_host(&hid)? {
            if r.repo_id != id {
                continue;
            }
            if r.state == RepoState::Gone {
                gone = true;
            } else {
                live.push((h, r));
            }
        }
    }
    match live.len() {
        1 => Ok(live.remove(0)),
        0 if gone => bail!("repository {id} is gone, not quarantined: nothing to do"),
        0 => bail!(
            "no repository {id} in the store for the configured hosts (name it as search results \
             and the startup_unserved log event do: <host>/<path>)"
        ),
        n => {
            let hosts: Vec<&str> = live.iter().map(|(h, _)| h.id.as_str()).collect();
            bail!(
                "{n} repositories have the id {id} (hosts: {}); refusing to guess",
                hosts.join(", ")
            )
        }
    }
}

/// Check that `mirror` is exactly the repository's own mirror before it is
/// measured or removed: below the (canonical) mirrors root, neither it nor
/// its host directory a symlink, and its marker naming this repository.
/// `Ok(false)` when there is no mirror.
fn check_mirror_path(root: &Path, mirror: &Path, rec: &RepoRecord) -> Result<bool> {
    let md = match std::fs::symlink_metadata(mirror) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", mirror.display())),
    };
    ensure!(
        !md.file_type().is_symlink(),
        "its mirror {} is a symlink; refusing",
        mirror.display()
    );
    ensure!(
        md.is_dir(),
        "its mirror {} is not a directory; refusing",
        mirror.display()
    );
    let host_dir = mirror
        .parent()
        .context("the mirror path has no parent; refusing")?;
    let hmd = std::fs::symlink_metadata(host_dir)
        .with_context(|| format!("reading {}", host_dir.display()))?;
    ensure!(
        hmd.is_dir() && !hmd.file_type().is_symlink(),
        "the mirror directory {} is a symlink or not a directory; refusing",
        host_dir.display()
    );
    let rel = mirror
        .strip_prefix(root)
        .context("the mirror path is not below the mirrors root; refusing")?;
    let croot =
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let cmirror =
        std::fs::canonicalize(mirror).with_context(|| format!("resolving {}", mirror.display()))?;
    ensure!(
        cmirror == croot.join(rel),
        "its mirror {} resolves to {}, outside the mirrors root {}; refusing",
        mirror.display(),
        cmirror.display(),
        croot.display()
    );
    ensure!(
        marker_repo_key(mirror).as_ref() == Some(&rec.key),
        "its mirror {} does not carry this repository's mirror marker; refusing",
        mirror.display()
    );
    Ok(true)
}

/// `<mirror>.unquarantine-*` siblings of `mirror`: what [`remove_mirror`]
/// renamed aside in a run that stopped before its store change.
fn stale_asides(mirror: &Path) -> Result<Vec<PathBuf>> {
    let (Some(dir), Some(name)) = (mirror.parent(), mirror.file_name()) else {
        return Ok(Vec::new());
    };
    let mut prefix = name.to_os_string();
    prefix.push(".unquarantine-");
    let prefix = prefix.as_encoded_bytes().to_vec();
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e.with_context(|| format!("reading {}", dir.display()))?;
        if e.file_name().as_encoded_bytes().starts_with(&prefix) {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The checks of [`check_mirror_path`] for a mirror moved aside: a real
/// directory (no symlink) resolving to itself below the mirrors root, whose
/// marker, if it still has one (a removal may have taken it), names this
/// repository.
fn check_aside(root: &Path, aside: &Path, rec: &RepoRecord) -> Result<()> {
    let md =
        std::fs::symlink_metadata(aside).with_context(|| format!("reading {}", aside.display()))?;
    ensure!(
        md.is_dir() && !md.file_type().is_symlink(),
        "{} is a symlink or not a directory; refusing",
        aside.display()
    );
    let rel = aside
        .strip_prefix(root)
        .context("a moved-aside mirror is not below the mirrors root; refusing")?;
    let croot =
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let caside =
        std::fs::canonicalize(aside).with_context(|| format!("resolving {}", aside.display()))?;
    ensure!(
        caside == croot.join(rel),
        "{} resolves outside the mirrors root; refusing",
        aside.display()
    );
    if aside.join(MARKER).exists() {
        ensure!(
            marker_repo_key(aside).as_ref() == Some(&rec.key),
            "{} carries another repository's mirror marker; refusing",
            aside.display()
        );
    }
    Ok(())
}

/// Remove the mirror checked by [`check_mirror_path`]: renamed aside within
/// its host directory first (atomic; the mirror path is then free for the
/// next sync's `ensure_mirror`), then deleted. The lease lock file next to
/// it is left, as lock files always are. A `.staging` sibling needs nothing:
/// `ensure_mirror` replaces a stale one.
fn remove_mirror(mirror: &Path, now: UnixMillis) -> Result<()> {
    let mut aside = mirror.as_os_str().to_os_string();
    aside.push(format!(".unquarantine-{}", now.0));
    let aside = PathBuf::from(aside);
    ensure!(
        std::fs::symlink_metadata(&aside).is_err(),
        "{} exists; refusing",
        aside.display()
    );
    // Same directory, so the rename never copies and never crosses out of
    // the mirrors root.
    std::fs::rename(mirror, &aside)
        .with_context(|| format!("moving {} aside", mirror.display()))?;
    // `remove_dir_all` removes symlinks inside the tree, never their
    // targets.
    std::fs::remove_dir_all(&aside).with_context(|| {
        format!(
            "removing {} (moved aside from the mirror path; delete it by hand)",
            aside.display()
        )
    })
}
