//! Lane **queries**: seeded generators for query classes C1–C10 and the
//! dialect validator (RE2 ∩ Rust regex, on top of
//! `lanternfish_core::Query::validate`).
//!
//! - [`corpus`]: pass-1 sampling and exact df measurement over a manifest.
//! - [`generate`]: the class generators, dev/held-out split and outputs.
//! - [`dialect`]: the RE2 ∩ Rust validator.
//! - [`ident`]: ASCII identifier helpers.
//! - [`stats`]: query-set summaries.
//!
//! Query sets are JSONL files under `<data>/queries/<set>/`: per class
//! `<class>.dev.jsonl` / `<class>.heldout.jsonl`, plus the combined
//! `dev.jsonl` / `heldout.jsonl` that `DataLayout::queries(set, split)`
//! names.

pub mod corpus;
pub mod dialect;
pub mod generate;
pub mod ident;
pub mod stats;
pub mod verify;

pub use generate::{Bands, DfRange, GenConfig, GenReport, Generated, generate, write_outputs};

/// Lane name, used in logs and reports.
pub const LANE: &str = "queries";
