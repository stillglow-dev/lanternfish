//! Lane **server**: the P5 query server foundation (design
//! `docs/design/p5-server.md`).
//!
//! One request core answers the default toolset for an authenticated
//! [`principal::Principal`]. The core enforces the two overriding rules on
//! every path: **zero false negatives** (never less than the engine found
//! without saying so) and **zero leaks** (nothing in a response derives from
//! content the principal cannot see).
//!
//! Modules:
//! - [`principal`]: principals, the [`principal::Authenticator`] seam and
//!   dev-mode [`principal::StaticTokens`] (§3.1, §3.2);
//! - [`canon`]: canonicalization of every repo, ref, commit, path and glob
//!   argument (§4);
//! - [`error`]: the stable error shape and the uniform-error rule (§4.5);
//! - [`clock`]: the injected time source;
//! - [`visibility`]: [`visibility::Visibility`], [`visibility::VisibleView`],
//!   [`visibility::RefHandle`], `AllVisible`, `RefSetVisibility` (§3.3);
//! - [`snapshot`]: the index seam, [`snapshot::IndexSnapshot`] and
//!   [`snapshot::SnapshotSource`], over today's spike index (§5);
//! - [`generation`]: the exposed view generation (§7.2);
//! - [`lease`]: snapshot tokens and leases (§7.3);
//! - [`core`]: the request core and the ACL-before-k search pipeline (§5.2);
//! - [`admission`]: classes, byte budgets, cancellation, regex limits (§8);
//! - [`meta`]: the response envelope and `skipped[]` (§7.1);
//! - [`program`]: content formula plus occurrence filters, what the core runs;
//! - [`qs`]: the D8 Zoekt-compatible query-string subset;
//! - [`lang`]: the `lang:` table;
//! - [`release_refs`]: which branches count as release branches;
//! - [`rank`]: ranked order (docs/design/ranking.md): the weight table,
//!   the R1 scoring terms and the `[serve.rank]` settings;
//! - [`search_code`]: the `search_code` tool (matches, files, repo_counts);
//! - [`file_tools`]: `read_file`, `list_tree`, `glob`, `list_refs`;
//! - [`explain`]: `explain_query` (post-ACL numbers only);
//! - [`where_else`]: `where_else` (exact by tree scan, snippet, near);
//! - [`compare`]: `compare_revisions` (mirror tree diff, lease-bound
//!   cursor pages, optional in-process patches);
//! - [`diff`]: the [`diff::RevisionDiff`] seam and hardened `diff-tree`;
//! - [`patch`]: the in-process line diff and unified patches;
//! - [`trees`]: trees, blobs and ancestry from the mirrors (§5.4);
//! - [`http`]: the HTTP/JSON and MCP Streamable HTTP transports (§9);
//! - [`resource_meta`]: RFC 9728 protected resource metadata and the
//!   bearer challenge that names it (OIDC deployments, §9.1);
//! - [`zoekt_api`]: the Zoekt-shaped `/api/search` harness endpoint (§21);
//! - [`openapi`]: the OpenAPI 3.1 description of the HTTP API, generated
//!   from a [`toolset::Toolset`] (backlog R14);
//! - [`identity`]: `GET /v1/identity`, the corpus and engine identity the
//!   eval harness checks (design thesis-test §7.1);
//! - [`query_log`]: the opt-in, principal-hashed query log (§21);
//! - [`tools`]: the frozen toolset, the dispatcher both transports call,
//!   and the text rendering;
//! - [`toolset`]: which tools a server serves (`--arm`);
//! - [`tool_metrics`]: per-tool call counters and durations for the
//!   operator `/metrics`;
//! - [`deps`]: the opt-in `lf_deps_*` toolset over a dependency graph (D18);
//! - [`claims`]: `verify_claims`, the deps arms' claim checker (design
//!   agent-tools §2);
//! - [`sets`]: `search_sets`, the deps arms' set queries (design
//!   agent-tools §3);
//! - [`web`]: the opt-in browser UI (design web-ui), server-rendered
//!   pages over the same tool calls.

/// The variants of the enum `$of`, all of them, as an array in the order
/// given. One that is left out does not compile: the `match` has no arm for
/// it. (Nor does one that is given twice pass clippy: its arm is unreachable.)
macro_rules! every_variant {
    ($of:ty: $($variant:ident),+ $(,)?) => {{
        const _: fn($of) = |v| match v {
            $(<$of>::$variant => (),)+
        };
        [$(<$of>::$variant),+]
    }};
}

pub mod admission;
pub mod alt;
pub mod canon;
pub mod claims;
pub mod clock;
pub mod compare;
pub mod core;
pub mod deps;
pub mod deps_followup;
pub mod deps_text;
pub mod deps_union;
pub mod diff;
pub mod error;
pub mod explain;
pub mod file_tools;
pub mod generation;
pub mod history;
pub mod http;
pub mod identity;
pub mod lang;
mod lean_text;
pub mod lease;
pub mod list_repos;
pub mod meta;
pub mod nav;
pub mod nav_text;
pub mod on_incomplete;
pub mod openapi;
pub mod oplog;
pub mod page;
/// The in-process unified diff, moved to `lanternfish_core::patch` so the
/// history oracle renders with the same code (design/history.md §3.1, I-M3).
pub use lanternfish_core::patch;
pub mod principal;
pub mod program;
pub mod qs;
pub mod query_log;
pub mod rank;
pub mod release_refs;
pub mod resource_meta;
pub mod search_code;
pub mod sets;
pub mod snapshot;
pub mod tool_metrics;
pub mod tools;
pub mod toolset;
pub mod trees;
pub mod visibility;
pub mod web;
pub mod where_else;
pub mod zoekt_api;
