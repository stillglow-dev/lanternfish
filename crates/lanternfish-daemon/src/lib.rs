//! The lanternfish daemon (design `docs/design/e2e.md`).
//!
//! One binary wires the sync layer (`lanternfish-scm`) and the query server
//! (`lanternfish-server`) into a deployable product. The server never
//! depends on scm: the synced [`visibility::SyncedVisibility`] lives here
//! and implements the server's `Visibility` trait.
//!
//! Modules:
//! - [`config`]: the TOML config and `check-config` (§6.1);
//! - [`identity`]: principal → stable host accounts, operator links and
//!   config grants reconciled into the store (§5.2);
//! - [`perms`]: the read seam of the permission store, over SQLite and an
//!   in-memory test double (§4.1);
//! - [`visibility`]: `SyncedVisibility` with D4 freshness, fail closed
//!   (§4.2–§4.4);
//! - [`oidc`]: OIDC bearer authentication and IdP link claims
//!   (`deploy.md` §2);
//! - [`ops`]: the operator listener (§6.3);
//! - [`log`]: structured JSON logs (§6.3);
//! - [`indexer`]: the index role: desired manifest, update/compact,
//!   wake-ups (§3);
//! - [`deps_build`]: the background build of the dependency graph and its
//!   files;
//! - [`sync`]: the sync role: one loop per host (§3.1, §4.6);
//! - [`engine`]: inventory and the permission engine of API hosts
//!   (Gitea/Forgejo, Gerrit) (§4.6);
//! - [`ado`], [`github`], [`gitlab`]: Azure DevOps, GitHub and GitLab
//!   hosts (config, build, permission round);
//! - [`listen`]: the accept loop of every listener: connection cap,
//!   header-read, request and idle timeouts, body limit (`deploy.md` §3.2);
//! - [`tls`]: in-process TLS on rustls/ring (`deploy.md` §3.1);
//! - [`preflight`]: `data_dir` and git checks at startup and in
//!   `check-config` (TM-G7, TM-G9);
//! - [`quickstart`]: the one-command quick start's scan, config and token
//!   generator (`install.md` §3.6);
//! - [`run`]: the roles of one process (§2.2);
//! - [`sbimport`]: the importer of a Sourcebot configuration file (design
//!   `sb-import.md`): `lanternfish-daemon import-sourcebot`;
//! - [`scip`]: the passes over an index store of `[scip]` and how the index role
//!   publishes them;
//! - [`unquarantine`]: `lanternfish-daemon unquarantine`, the operator
//!   recovery of a quarantined repository (R50).
//!
//! The overriding rules (zero false negatives, zero leaks) appear as the
//! invariants E1–E8 of the design; tests name the ones they cover.

pub mod ado;
pub mod bbc;
pub mod bbc_pass;
pub mod config;
pub mod confirm;
pub mod deps_build;
pub mod engine;
pub mod enroll;
pub mod enroll_cli;
pub mod estimate;
pub mod gate;
pub mod github;
pub mod gitlab;
pub mod host_check;
pub mod identity;
pub mod indexer;
pub mod listen;
pub mod log;
pub mod oidc;
pub mod ops;
pub mod perms;
pub mod preflight;
pub mod quickstart;
pub mod restore;
pub mod run;
pub mod sbimport;
pub mod scip;
pub mod selfcert;
pub mod sync;
pub mod tls;
pub mod unquarantine;
mod unsent;
pub mod visibility;
