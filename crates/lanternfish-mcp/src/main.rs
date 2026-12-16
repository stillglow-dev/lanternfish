//! `lanternfish-mcp`: serve a T0 index (and optionally its dependency
//! graph) to one MCP client over stdio.
//!
//! ```text
//! lanternfish-mcp --manifest M [--index-dir D] [--deps-db T0.db] [--no-deps]
//! ```
//!
//! The index directory defaults to `$LANTERNFISH_DATA/indexes/lanternfish/<tier>/`.
//! `--no-deps` hides the `deps_*` tools (the search-only arm). Logs go to
//! stderr; stdout carries only protocol messages.

use std::io::{BufReader, stdin, stdout};
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;
use lanternfish_core::{DataLayout, Manifest};
use lanternfish_mcp::Server;

/// Single-user stdio MCP server over a lanternfish index.
#[derive(Debug, Parser)]
#[command(name = "lanternfish-mcp", version, about)]
struct Cli {
    /// Corpus manifest the index was built from.
    #[arg(long)]
    manifest: PathBuf,
    /// Index directory [default: $LANTERNFISH_DATA/indexes/lanternfish/<tier>].
    #[arg(long)]
    index_dir: Option<PathBuf>,
    /// Dependency graph database (lanternfish-deps build output).
    #[arg(long)]
    deps_db: Option<PathBuf>,
    /// Hide the deps_* tools even if --deps-db is given.
    #[arg(long)]
    no_deps: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let index_dir = match cli.index_dir {
        Some(d) => d,
        None => {
            let tier = Manifest::load(&cli.manifest)?.tier;
            DataLayout::from_env().index_dir("lanternfish", &tier)
        }
    };
    let deps = if cli.no_deps {
        None
    } else {
        cli.deps_db.as_deref()
    };
    if !cli.no_deps && deps.is_none() {
        bail!("pass --deps-db, or --no-deps for the search-only toolset");
    }
    let server = Server::open(&cli.manifest, &index_dir, deps)?;
    eprintln!(
        "lanternfish-mcp: serving {} with deps tools {}",
        index_dir.display(),
        if server.has_deps() { "on" } else { "off" }
    );
    server.serve(BufReader::new(stdin().lock()), stdout().lock())
}
