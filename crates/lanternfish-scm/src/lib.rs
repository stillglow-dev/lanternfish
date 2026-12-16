//! P7 sync layer for lanternfish (design: `docs/design/p7-scm.md`).
//!
//! This crate keeps the index in step with code hosts and records who may
//! read what. It never calls the index directly: ref movements, repo
//! lifecycle and permission state leave through the traits in [`sink`], so
//! the catalog/incremental lane plugs in later.
//!
//! Module map (slices in design §17):
//! - [`model`]: identifiers, tips, ref changes, permission snapshots.
//! - [`caps`]: per-host capability flags and their research defaults.
//! - [`error`]: the host error taxonomy and per-host classification.
//! - [`guard`]: the fleet-correlation guard (pure logic).
//! - [`cost`]: per-(host, identity) buckets, cost vectors, tier reservation.
//! - [`cred`]: secret handles (never secrets) and credential records.
//! - [`secfile`]: checked reads of secret files and trust anchors (TM-G6).
//! - [`host`]: the [`host::CodeHost`] trait every adapter implements.
//! - [`sink`]: outbound seams to the indexer and the query path.
//! - [`policy`]: the branch-policy DSL (parse, validate, evaluate).
//! - [`store`]: the SQLite state store.
//! - [`http`]: the REST transport seam (blocking ureq, strict replay).
//! - [`lookup`]: account lookups for enrollment (untrusted answers).
//! - [`receiver`]: webhook authentication and bounding (design §8).
//! - [`readers`]: snapshot reader sets for stand contract tests.
//!
//! The overriding rules (zero false negatives, zero leaks) appear here as
//! the invariants S1–S8 of design §0; tests name the ones they cover.

pub mod advertise;
pub mod caps;
pub mod cost;
pub mod cred;
pub mod driver;
pub mod error;
pub mod fetch;
pub mod fsck;
pub mod gitx;
pub mod guard;
pub mod host;
pub mod hosts;
pub mod http;
pub mod lookup;
pub mod model;
pub mod policy;
pub mod readers;
pub mod receiver;
pub mod reconcile;
pub mod schedule;
pub mod secfile;
pub mod sink;
pub mod store;
#[cfg(test)]
mod testgit;
#[cfg(test)]
mod testkit;
