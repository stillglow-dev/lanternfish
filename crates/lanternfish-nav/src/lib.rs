//! # lanternfish-nav
//!
//! Syntactic code navigation, slices 1 and 2 (docs/design/nav.md §14): tree-sitter
//! extraction under deterministic limits, the nav record and its codec, the
//! nav scheme, and the worker process with its supervisor.
//!
//! - [`lang`]: `Grammar` and `grammar_of(path)` (§3.3).
//! - [`queries`]: per-grammar languages, the stock plus supplement
//!   definition queries, comment and string kinds (§4.2).
//! - [`extract`]: one parse into a [`NavRecord`] (§4.1).
//! - [`imports`]: the import table of a parsed file, the input of
//!   import-aware references; part of the record.
//! - [`limits`]: `NavLimits` and the pre-scans (§4.4).
//! - [`record`]: the record and its encoding (§4.5).
//! - [`scheme`]: the nav scheme id (§6.2).
//! - [`file`]: the `nav.lfnav` segment file and its binding (§6.2).
//! - [`protocol`], [`worker`], [`supervisor`]: the worker process, its
//!   frames, and the pool with retry-alone and recycling (§5).
//!
//! The crate never depends on `lanternfish-index` (§6.3): its inputs are
//! plain grammars and byte slices.

mod crc;
pub mod extract;
pub mod file;
pub mod imports;
pub mod lang;
pub mod limits;
pub mod protocol;
pub mod queries;
pub mod record;
pub mod scheme;
pub mod scip;
pub mod scip_store;
pub mod supervisor;
pub mod worker;

pub use extract::{Extracted, extract};
pub use imports::{Import, ImportStatus, ImportTable, Local};
pub use lang::{Grammar, grammar_of};
pub use limits::NavLimits;
pub use record::{Def, DefKind, ErrorSpan, NavRecord, NonCode, RecordError, SpanClass, Status};
pub use scheme::{PROTOCOL, RECORD_FORMAT, nav_scheme};
pub use supervisor::{
    InfraKind, NavInfraError, ParseBackend, ParseItem, ParseOutput, ParseStats, WorkerCommand,
    WorkerConfig, parse_all, probe,
};
