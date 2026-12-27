use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use lanternfish_core::Manifest;
use lanternfish_deps::query::{self, Filters, IMPACT_DEFAULT_SCOPES, Visible, parse_coordinate};
use lanternfish_deps::{
    EcosystemParser, Limits, ParserGroup, Resolution, Scope, resolve, stats, store,
};
use serde::Serialize;

/// Static cross-repo dependency graph: build it from a manifest, then query it.
#[derive(Debug, Parser)]
#[command(name = "lanternfish-deps", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Extract every repo's default branch, resolve, and write the graph database.
    Build {
        /// Corpus manifest, e.g. <data-dir>/manifests/T0.json.
        #[arg(long)]
        manifest: PathBuf,
        /// Output database, e.g. <data-dir>/depgraph/T0.db.
        #[arg(long)]
        out: PathBuf,
        /// Only these repo ids.
        #[arg(long)]
        only: Vec<String>,
        /// Also write the stats report here (Markdown).
        #[arg(long)]
        stats: Option<PathBuf>,
        /// One snapshot per pinned ref of each repo (default branch first),
        /// instead of the default branch only. Parser-group outputs are
        /// cached per repo and input, so a ref that changes no manifest is
        /// neither read nor parsed again.
        #[arg(long)]
        all_refs: bool,
        /// With --all-refs: also extract every n-th snapshot from scratch
        /// and fail unless it equals the cached result (0 = never).
        #[arg(long, default_value_t = 0)]
        verify_cache_every: u64,
    },
    /// Hand-check sheets for build facts (design build-facts §9b): a
    /// seeded, stratified precision sample per ecosystem with every cited
    /// line, and a recall sample of modules with their manifests.
    FactsSample {
        /// Graph database (with build facts).
        #[arg(long)]
        db: PathBuf,
        /// The manifest the graph was built from (for the mirrors).
        #[arg(long)]
        manifest: PathBuf,
        /// Facts per ecosystem label.
        #[arg(long, default_value_t = 30)]
        per_label: usize,
        /// Modules per ecosystem label for the recall sheet.
        #[arg(long, default_value_t = 10)]
        modules: usize,
        /// Sampler seed.
        #[arg(long, default_value_t = 20261201)]
        seed: u64,
        /// Output directory (precision.md, recall.md).
        #[arg(long)]
        out: PathBuf,
    },
    /// Declaration-vs-lockfile agreement of the lockfile ecosystems
    /// (design build-facts §9a): counts per ecosystem, bucket and category,
    /// then sample rows of every non-agree category.
    Agreement {
        /// Corpus manifest.
        #[arg(long)]
        manifest: PathBuf,
        /// Only these repo ids.
        #[arg(long)]
        only: Vec<String>,
        /// Every pinned ref, not only the default branch.
        #[arg(long)]
        all_refs: bool,
        /// Rows printed per category.
        #[arg(long, default_value_t = 20)]
        rows: usize,
        /// Also write the full report as JSON here.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Write the stats report of a built graph.
    Stats {
        /// Graph database.
        #[arg(long)]
        db: PathBuf,
        /// Output Markdown file (stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Query a built graph. Output is bounded, ranked JSON.
    Query {
        /// Graph database.
        #[arg(long)]
        db: PathBuf,
        #[command(flatten)]
        common: Common,
        #[command(subcommand)]
        q: Query,
    },
    /// Check that every publication, dependency and module row cites a line
    /// that names it (reads the cited blobs from the manifest's mirrors).
    AuditCites {
        /// Graph database.
        #[arg(long)]
        db: PathBuf,
        /// The manifest the graph was built from.
        #[arg(long)]
        manifest: PathBuf,
        /// Also write every failing row here (JSON).
        #[arg(long)]
        json: Option<PathBuf>,
        /// Failing rows to print per bucket and kind.
        #[arg(long, default_value_t = 3)]
        show: usize,
    },
}

#[derive(Debug, Args)]
struct Common {
    /// Most entries per list.
    #[arg(long, default_value_t = 50, global = true)]
    limit: usize,
    /// Restrict to these repos, or to `repo@refs/...` pairs (the caller's
    /// grants; D18). Default: all repos.
    #[arg(long = "visible", global = true)]
    visible: Vec<String>,
    /// Include fixture / vendored / example / build-logic modules.
    #[arg(long, global = true)]
    include_nonprimary: bool,
    /// Include lockfile-only transitive pins.
    #[arg(long, global = true)]
    include_transitive: bool,
    /// Keep only these scopes (comma-separated; for impact, the scopes to follow).
    #[arg(long, value_delimiter = ',', global = true)]
    scopes: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Query {
    /// Repos and modules that depend on a coordinate (`<ecosystem>:<name>`).
    Dependents {
        /// e.g. `maven:com.squareup.okhttp3:okhttp`, `go:golang.org/x/sync`.
        coordinate: String,
        /// Keep only dependents whose locked or declared version meets this range.
        #[arg(long)]
        version_range: Option<String>,
    },
    /// Everything a repo's modules depend on.
    Dependencies {
        /// Manifest repo id.
        repo: String,
        /// Also list same-repo (internal) edges.
        #[arg(long)]
        include_internal: bool,
    },
    /// Coordinates a repo produces.
    Publishes {
        /// Manifest repo id.
        repo: String,
    },
    /// The source repo of a coordinate.
    Resolve {
        /// `<ecosystem>:<name>`.
        coordinate: String,
    },
    /// Transitive dependents of a repo.
    Impact {
        /// Manifest repo id.
        repo: String,
        /// Traversal depth cap.
        #[arg(long, default_value_t = 8)]
        max_depth: usize,
        /// Also follow test, dev and import (BOM) edges.
        #[arg(long)]
        include_test: bool,
        /// Also follow `build-plugin` edges (Maven plugins and their
        /// dependencies, Gradle code-quality tool configurations).
        #[arg(long)]
        include_build_plugin: bool,
        /// Also follow `other` edges (Gradle configurations defined in build
        /// code, which static parsing cannot classify).
        #[arg(long)]
        include_other: bool,
    },
    /// The build facts of one repo@ref (design build-facts §6.1).
    BuildFacts {
        /// Manifest repo id.
        repo: String,
        /// Full ref name (default: the repo's only visible snapshot, else
        /// `refs/heads/main` / `master`).
        #[arg(long = "ref")]
        ref_name: Option<String>,
        /// A module's manifest path or directory.
        #[arg(long)]
        module: Option<String>,
        /// Only this coordinate.
        #[arg(long)]
        coordinate: Option<String>,
        /// Include transitive lockfile entries.
        #[arg(long)]
        include_lock_only: bool,
    },
    /// Which repos build a coordinate at which version (design build-facts
    /// §6.2), split by a range into inside / outside / maybe.
    ResolvedVersions {
        /// `<ecosystem>:<name>`.
        coordinate: String,
        /// The range R, in the ecosystem's grammar.
        #[arg(long)]
        range: Option<String>,
        /// With a range, list the inside (and maybe) rows instead.
        #[arg(long)]
        inside: bool,
        /// Leave out transitive lockfile entries.
        #[arg(long)]
        no_lock_only: bool,
        /// Order rows by repo.
        #[arg(long)]
        by_repo: bool,
    },
}

/// The ref of a repo's only snapshot, else its `main` / `master` branch. Only
/// the snapshots that `vis` sees count and are named.
fn default_snapshot_ref(conn: &rusqlite::Connection, repo: &str, vis: &Visible) -> Result<String> {
    let mut refs: Vec<String> = conn
        .prepare("SELECT ref_name FROM snapshot WHERE repo_id = ?1 ORDER BY ref_name")?
        .query_map([repo], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    refs.retain(|r| vis.sees_ref(repo, r));
    if refs.is_empty() {
        bail!("unknown repo {repo:?}");
    }
    if let [one] = refs.as_slice() {
        return Ok(one.clone());
    }
    for want in ["refs/heads/main", "refs/heads/master"] {
        if refs.iter().any(|r| r == want) {
            return Ok(want.to_string());
        }
    }
    anyhow::bail!("{repo}: pass --ref (snapshots: {})", refs.join(", "))
}

fn parse_scope(s: &str) -> Result<Scope> {
    serde_json::from_value(serde_json::Value::String(s.trim().to_string()))
        .with_context(|| format!("unknown scope {s:?}"))
}

#[derive(Debug, Default, Serialize)]
struct BuildSummary {
    repos: usize,
    snapshots: usize,
    repos_without_default_ref: Vec<String>,
    /// Repos whose mirror history (fork signals) could not be read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    history_unavailable: Vec<(String, String)>,
    files_read: BTreeMap<ParserGroup, usize>,
    /// Largest per-snapshot total read (the budget is `Limits::max_snapshot_bytes`).
    max_snapshot_bytes_read: u64,
    modules: usize,
    publications: usize,
    dependencies: usize,
    diagnostics: usize,
    resolution: BTreeMap<String, usize>,
    suppressed_publications: BTreeMap<String, usize>,
    fork_clusters: Vec<Vec<String>>,
}

fn build(
    manifest_path: PathBuf,
    out: PathBuf,
    only: Vec<String>,
    stats_out: Option<PathBuf>,
    all_refs: Option<u64>,
) -> Result<()> {
    if out.extension().and_then(|e| e.to_str()) != Some("db") {
        bail!("--out must be a .db file, got {}", out.display());
    }
    let manifest = Manifest::load(&manifest_path)
        .with_context(|| format!("load manifest {}", manifest_path.display()))?;
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let limits = Limits::DEFAULT;
    let mut cache = all_refs.map(|every| {
        let mut c = lanternfish_deps::ExtractCache::default();
        c.verify_every = every;
        c
    });
    let mut corpus = lanternfish_deps::extract_corpus_with(
        &manifest,
        &only,
        &parsers,
        &limits,
        cache.as_mut(),
        |r| eprintln!("extract {r}"),
    )?;
    summary_extract(cache.as_ref());
    let resolved = resolve::resolve(&mut corpus);

    let mut summary = BuildSummary {
        repos: corpus.repos.len(),
        snapshots: corpus.snapshots.len(),
        repos_without_default_ref: corpus.repos_without_default_ref.clone(),
        history_unavailable: corpus.history_unavailable.clone(),
        suppressed_publications: resolved.suppressed_by_role.clone(),
        fork_clusters: resolved.forks.clusters.clone(),
        ..BuildSummary::default()
    };
    for s in &corpus.snapshots {
        for (g, n) in &s.files_read {
            *summary.files_read.entry(*g).or_default() += n;
        }
        summary.max_snapshot_bytes_read = summary.max_snapshot_bytes_read.max(s.bytes_read);
        summary.modules += s.output.modules.len();
        summary.publications += s.output.publications.len();
        summary.dependencies += s.output.dependencies.len();
        summary.diagnostics += s.output.diagnostics.len();
        for d in &s.output.dependencies {
            *summary
                .resolution
                .entry(store::res_kind_name(&d.target).to_string())
                .or_default() += 1;
        }
    }
    let pending = corpus
        .snapshots
        .iter()
        .flat_map(|s| &s.output.dependencies)
        .filter(|d| d.target == Resolution::Pending)
        .count();
    anyhow::ensure!(
        pending == 0,
        "{pending} dependency rows still pending after resolution"
    );

    let tier = manifest_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let meta = [
        ("manifest", manifest_path.display().to_string()),
        ("tier", tier),
        ("built_at", built_at()),
        (
            "scope",
            if cache.is_some() {
                "every pinned ref of each repo".to_string()
            } else {
                "default branch of each repo".to_string()
            },
        ),
        (
            "extract",
            serde_json::to_string(&cache.as_ref().map(|c| &c.stats))?,
        ),
        ("files_read", serde_json::to_string(&summary.files_read)?),
    ];
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let by_url = lanternfish_deps::resolve::repos_by_url(&corpus.repos);
    let most = by_url.values().map(Vec::len).max().unwrap_or(0);
    eprintln!(
        "clone URLs: {}, at most {most} repos with one",
        by_url.len()
    );
    let pins = store::write_with(&out, &corpus, &resolved, &meta, Some(&manifest))?;
    eprintln!("pins: {pins} (target, commit) pairs");
    println!("{}", serde_json::to_string_pretty(&summary)?);
    eprintln!("wrote {}", out.display());
    if let Some(p) = stats_out {
        write_stats(&out, Some(p))?;
    }
    Ok(())
}

fn summary_extract(cache: Option<&lanternfish_deps::ExtractCache>) {
    if let Some(c) = cache {
        eprintln!(
            "extract: {}",
            serde_json::to_string(&c.stats).unwrap_or_default()
        );
    }
}

fn built_at() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("unix:{secs}")
}

/// Open a graph. One that was built with other rules is read all the same, with
/// a warning.
fn open_graph(db: &std::path::Path) -> Result<rusqlite::Connection> {
    let conn = store::open_read_only(db)?;
    if let Some(why) = store::other_rules(&conn)? {
        eprintln!("warning: {}: {why}", db.display());
    }
    Ok(conn)
}

fn write_stats(db: &std::path::Path, out: Option<PathBuf>) -> Result<()> {
    let conn = open_graph(db)?;
    let md = stats::markdown(&conn)?;
    match out {
        Some(p) => {
            std::fs::write(&p, md).with_context(|| format!("write {}", p.display()))?;
            eprintln!("wrote {}", p.display());
        }
        None => print!("{md}"),
    }
    Ok(())
}

fn audit_cites(
    db: &std::path::Path,
    manifest: &std::path::Path,
    json: Option<PathBuf>,
    show: usize,
) -> Result<()> {
    let conn = open_graph(db)?;
    let m = Manifest::load(manifest)
        .with_context(|| format!("load manifest {}", manifest.display()))?;
    let a = lanternfish_deps::audit::audit(&conn, &m)?;
    print!("{}", a.markdown());
    let mut shown: BTreeMap<(String, String, String, &str), usize> = BTreeMap::new();
    for f in &a.failures {
        let k = (
            f.table.clone(),
            f.ecosystem.clone(),
            f.build_system.clone(),
            f.kind.as_str(),
        );
        let n = shown.entry(k).or_default();
        *n += 1;
        if *n <= show {
            println!(
                "{} {}/{}/{} {} [{}] {}",
                f.kind.as_str(),
                f.table,
                f.ecosystem,
                f.build_system,
                f.cite,
                f.name,
                f.text.as_deref().unwrap_or("")
            );
        }
    }
    if let Some(p) = json {
        std::fs::write(&p, serde_json::to_string_pretty(&a)?)
            .with_context(|| format!("write {}", p.display()))?;
        eprintln!("wrote {}", p.display());
    }
    Ok(())
}

fn run_query(db: PathBuf, common: Common, q: Query) -> Result<()> {
    let conn = open_graph(&db)?;
    let vis = parse_visible(&common.visible)?;
    let scopes = common
        .scopes
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| parse_scope(s))
        .collect::<Result<Vec<_>>>()?;
    let mut f = Filters {
        limit: common.limit,
        include_nonprimary: common.include_nonprimary,
        include_transitive: common.include_transitive,
        include_internal: false,
        scopes: scopes.clone(),
    };
    let json = match q {
        Query::Dependents {
            coordinate,
            version_range,
        } => {
            let c = parse_coordinate(&coordinate)?;
            serde_json::to_string_pretty(&query::dependents(
                &conn,
                &c,
                version_range.as_deref(),
                &f,
                &vis,
            )?)?
        }
        Query::Dependencies {
            repo,
            include_internal,
        } => {
            f.include_internal = include_internal;
            serde_json::to_string_pretty(&query::dependencies(&conn, &repo, &f, &vis)?)?
        }
        Query::Publishes { repo } => {
            serde_json::to_string_pretty(&query::publishes(&conn, &repo, &f, &vis)?)?
        }
        Query::Resolve { coordinate } => {
            let c = parse_coordinate(&coordinate)?;
            serde_json::to_string_pretty(&query::resolve(&conn, &c, &vis)?)?
        }
        Query::Impact {
            repo,
            max_depth,
            include_test,
            include_build_plugin,
            include_other,
        } => {
            let mut follow = if scopes.is_empty() {
                IMPACT_DEFAULT_SCOPES.to_vec()
            } else {
                scopes
            };
            if include_test {
                follow.extend([Scope::Test, Scope::Dev, Scope::Import]);
            }
            if include_build_plugin {
                follow.push(Scope::BuildPlugin);
            }
            if include_other {
                follow.push(Scope::Other);
            }
            follow.sort();
            follow.dedup();
            serde_json::to_string_pretty(&query::impact(
                &conn, &repo, &follow, max_depth, &f, &vis,
            )?)?
        }
        Query::BuildFacts {
            repo,
            ref_name,
            module,
            coordinate,
            include_lock_only,
        } => {
            let ref_name = match ref_name {
                Some(r) => r,
                None => default_snapshot_ref(&conn, &repo, &vis)?,
            };
            let ff = lanternfish_deps::facts::serve::FactFilters {
                module,
                coordinate: coordinate.as_deref().map(parse_coordinate).transpose()?,
                scopes: f.scopes.clone(),
                include_lock_only,
                include_nonprimary: f.include_nonprimary,
                limit: f.limit,
            };
            serde_json::to_string_pretty(&lanternfish_deps::facts::serve::build_facts(
                &conn, &repo, &ref_name, &ff, &vis,
            )?)?
        }
        Query::ResolvedVersions {
            coordinate,
            range,
            inside,
            no_lock_only,
            by_repo,
        } => {
            let c = parse_coordinate(&coordinate)?;
            let rf = lanternfish_deps::facts::serve::RvFilters {
                range,
                outside: !inside,
                refs: None,
                scopes: f.scopes.clone(),
                include_lock_only: !no_lock_only,
                include_nonprimary: f.include_nonprimary,
                by_repo,
                limit: f.limit,
            };
            let out = lanternfish_deps::facts::serve::resolved_versions(&conn, &c, &rf, &vis)?;
            let cut = |(repo, r, why): &(String, String, String)| serde_json::json!({"repo": repo, "ref": r, "reason": why});
            let cut_short: Vec<_> = out.capped_at.iter().map(cut).collect();
            let complete = (!cut_short.is_empty()).then_some(false);
            serde_json::to_string_pretty(&Versions {
                out,
                complete,
                cut_short,
            })?
        }
    };
    println!("{json}");
    Ok(())
}

/// The answer of `resolved-versions`. Without `cut_short` a caller could take
/// it for complete.
#[derive(Serialize)]
struct Versions {
    #[serde(flatten)]
    out: lanternfish_deps::facts::serve::RvOut,
    /// `false` where a cap cut something short.
    #[serde(skip_serializing_if = "Option::is_none")]
    complete: Option<bool>,
    /// Modules whose facts a cap cut short: the coordinate may be there too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cut_short: Vec<serde_json::Value>,
}

/// `--visible` entries: repo ids (every ref) or `repo@refs/...` pairs (D18);
/// one kind per call.
fn parse_visible(v: &[String]) -> Result<Visible> {
    if v.is_empty() {
        return Ok(Visible::All);
    }
    let pairs: Vec<Option<(String, String)>> = v
        .iter()
        .map(|e| {
            e.split_once("@refs/")
                .map(|(r, rf)| (r.to_string(), format!("refs/{rf}")))
        })
        .collect();
    if pairs.iter().all(Option::is_some) {
        Ok(Visible::Refs(pairs.into_iter().flatten().collect()))
    } else if pairs.iter().all(Option::is_none) {
        Ok(Visible::Only(v.iter().cloned().collect::<HashSet<_>>()))
    } else {
        bail!("--visible takes either repo ids or repo@refs/... pairs, not both")
    }
}

fn agreement(
    manifest_path: PathBuf,
    only: Vec<String>,
    all_refs: bool,
    rows: usize,
    json: Option<PathBuf>,
) -> Result<()> {
    let manifest = Manifest::load(&manifest_path)
        .with_context(|| format!("load manifest {}", manifest_path.display()))?;
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = all_refs.then(lanternfish_deps::ExtractCache::default);
    let corpus = lanternfish_deps::extract_corpus_with(
        &manifest,
        &only,
        &parsers,
        &Limits::DEFAULT,
        cache.as_mut(),
        |r| eprintln!("extract {r}"),
    )?;
    let report = lanternfish_deps::facts::agreement::corpus_report(&corpus);
    print!("{}", report.render(rows));
    println!("unexplained: {}", report.unexplained().len());
    if let Some(p) = json {
        std::fs::write(&p, serde_json::to_vec_pretty(&report)?)
            .with_context(|| format!("write {}", p.display()))?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Build {
            manifest,
            out,
            only,
            stats,
            all_refs,
            verify_cache_every,
        } => build(
            manifest,
            out,
            only,
            stats,
            all_refs.then_some(verify_cache_every),
        ),
        Cmd::Agreement {
            manifest,
            only,
            all_refs,
            rows,
            json,
        } => agreement(manifest, only, all_refs, rows, json),
        Cmd::Stats { db, out } => write_stats(&db, out),
        Cmd::FactsSample {
            db,
            manifest,
            per_label,
            modules,
            seed,
            out,
        } => {
            let conn = open_graph(&db)?;
            let m = Manifest::load(&manifest)
                .with_context(|| format!("load {}", manifest.display()))?;
            std::fs::create_dir_all(&out)?;
            let p = lanternfish_deps::facts::sample::precision_sheet(&conn, &m, per_label, seed)?;
            std::fs::write(out.join("precision.md"), p)?;
            let r = lanternfish_deps::facts::sample::recall_sheet(&conn, &m, modules, seed, 400)?;
            std::fs::write(out.join("recall.md"), r)?;
            Ok(())
        }
        Cmd::Query { db, common, q } => run_query(db, common, q),
        Cmd::AuditCites {
            db,
            manifest,
            json,
            show,
        } => audit_cites(&db, &manifest, json, show),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scopes() {
        assert_eq!(parse_scope("compile").unwrap(), Scope::Compile);
        assert_eq!(parse_scope(" import ").unwrap(), Scope::Import);
        assert_eq!(parse_scope("other").unwrap(), Scope::Other);
        assert_eq!(parse_scope("build-plugin").unwrap(), Scope::BuildPlugin);
        assert!(parse_scope("bogus").is_err());
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from([
            "lanternfish-deps",
            "query",
            "--db",
            "x.db",
            "impact",
            "github.com/a/b",
            "--max-depth",
            "3",
            "--limit",
            "5",
            "--visible",
            "github.com/a/b",
        ])
        .unwrap();
        assert!(
            Cli::try_parse_from(["lanternfish-deps", "query", "--db", "x.db", "nope"]).is_err()
        );
    }
}
