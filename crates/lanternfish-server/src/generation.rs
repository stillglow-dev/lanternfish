//! The exposed **view generation** (design §7.2).
//!
//! The internal generation moves on any publish, including a push to a
//! private repo, so it is never exposed. The response carries a hash of
//! what the principal can see instead. It changes only when something
//! visible changes, and principals with equal views get equal values.
//!
//! Hashed, per visible repo in `repo_id` order (every field length-prefixed):
//!
//! - the repo id and hash algorithm;
//! - a **default marker**: the default branch's name when that ref is
//!   visible, else a fixed "no visible default" constant. Without it two
//!   views with the same refs but a different visible default would share a
//!   generation and yet answer default-scope searches and `list_refs`
//!   `is_default` differently, which would make lease pin-forwarding unsafe;
//! - each visible ref, in name order: name and pinned commit (the commit
//!   determines the root tree).
//!
//! Deliberately **not** hashed: snapshot-internal ids (ref ids, the ACL
//! `class_key`), the internal generation, the manifest fingerprint, and any
//! trained gram-table hash (trained on private content).
//!
//! **Amendment to the design doc** (merge list): §7.2's formula hashes
//! `(repo, ref, commit)` only; the default marker is added here.

use crate::snapshot::IndexSnapshot;
use crate::visibility::VisibleView;

/// Version prefix of the wire form.
pub const VIEW_GENERATION_PREFIX: &str = "v1:";

const NO_VISIBLE_DEFAULT: &[u8] = b"\0lanternfish:no-visible-default";

fn field(h: &mut blake3::Hasher, b: &[u8]) {
    h.update(&(b.len() as u64).to_le_bytes());
    h.update(b);
}

/// `"v1:" + 32 hex` (128 bits of BLAKE3 over the visible state).
pub fn view_generation(snap: &dyn IndexSnapshot, view: &VisibleView) -> String {
    let repos = snap.repos();
    let refs = snap.refs();
    let mut order: Vec<usize> = (0..repos.len())
        .filter(|&i| repos[i].refs.iter().any(|&r| view.contains(r)))
        .collect();
    order.sort_by(|&a, &b| repos[a].id.cmp(&repos[b].id));
    let mut h = blake3::Hasher::new_derive_key("lanternfish-view-v1");
    field(&mut h, &(order.len() as u64).to_le_bytes());
    for i in order {
        let repo = &repos[i];
        field(&mut h, repo.id.as_bytes());
        field(&mut h, repo.algo.as_str().as_bytes());
        match repo.default_ref.filter(|&d| view.contains(d)) {
            Some(d) => field(&mut h, refs[d as usize].name.as_bytes()),
            None => field(&mut h, NO_VISIBLE_DEFAULT),
        }
        let mut visible: Vec<&crate::snapshot::RefInfo> = repo
            .refs
            .iter()
            .filter(|&&r| view.contains(r))
            .map(|&r| &refs[r as usize])
            .collect();
        visible.sort_by(|a, b| a.name.cmp(&b.name));
        field(&mut h, &(visible.len() as u64).to_le_bytes());
        for r in visible {
            field(&mut h, r.name.as_bytes());
            field(&mut h, r.commit.as_bytes());
        }
    }
    let hex = h.finalize().to_hex();
    format!("{VIEW_GENERATION_PREFIX}{}", &hex[..32])
}
