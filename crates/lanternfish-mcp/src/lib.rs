//! # lanternfish-mcp
//!
//! A throwaway agent slice (strategy P5/P5b, ahead of the real server): a
//! single-user stdio MCP server with no authentication, over a spike T0
//! index and the depgraph spike's `T0.db`. It exists to measure, with Claude
//! Code as the agent, whether the dependency tools change multi-repo task
//! outcomes (`docs/status/agent-slice.md`).
//!
//! - [`server`]: JSON-RPC over stdio and the tool handlers.
//! - [`search`]: scoped search (`repo:`, `file:`, `branch:` applied before
//!   k counts) on the index's own planner and verifier.
//! - [`scope`]: scope parsing and ref/path canonicalization.
//! - [`files`]: `read_file` at pinned manifest commits via hardened git.
//!
//! Not here: ACLs, snapshots, admission control, ranking. Do not build the
//! P5 server on this code.

pub mod files;
pub mod scope;
pub mod search;
pub mod server;

pub use server::Server;
