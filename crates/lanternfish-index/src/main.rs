//! `lanternfish`: build and query a P1 spike index.
//!
//! ```text
//! lanternfish index  --manifest M [--index-dir D] [--gram-scheme trigram|sparse] [--max-ngram-len N] [--weights W] [--memory-budget-mb MB] [CONTENT RULES]
//! lanternfish search --manifest M [--index-dir D] --pattern P [--regex] [--ignore-case] [--repo R]... [-k K]
//! lanternfish search --manifest M [--index-dir D] --queries Q.jsonl [--out-dir DIR] [-k K | --exhaustive]
//! lanternfish update --manifest M [--index-dir D] [--check]
//! lanternfish compact --manifest M [--index-dir D] [CONTENT RULES]
//! lanternfish nav strip --index-dir D
//! lanternfish nav info --manifest M [--index-dir D]
//! lanternfish verify --manifest M [--index-dir D]
//! lanternfish check  --manifest M [--index-dir D] --queries Q.jsonl
//! lanternfish grams train --manifest M [--exclude-manifest E]... [--out W] [--max-ngram-len N]
//! lanternfish grams info  [--weights W] [--max-ngram-len N]
//! lanternfish bigrams --manifest M [--index-dir D] [--queries Q.jsonl]... --out OUT.json
//! ```
//!
//! The index directory defaults to `$LANTERNFISH_DATA/indexes/lanternfish/<tier>/`
//! for trigrams and `$LANTERNFISH_DATA/indexes/lanternfish-sparse-m<N>/<tier>/` for
//! sparse grams. `search`, `verify` and `check` take the scheme from the
//! index header; `--gram-scheme` / `--max-ngram-len` there only pick the
//! default directory and are checked against the header.
//! Hits go to stdout as canonical JSONL; summaries go to stderr. Every
//! latency printed carries the non-gating label: this is a dev box.
//!
//! Content rules (D42; docs/design/content-rules.md): every command that
//! opens or writes over an existing index uses the rules recorded in it.
//! `index` builds under `--max-content-bytes` (default 2 MiB, as the
//! daemon), `--always-index-content` and `--never-index-content`;
//! `compact` keeps the index's recorded rules except where those flags (or
//! `--no-content-globs`) say otherwise; `update` never changes them.
//!
//! `index`, `update` and `compact` take `--nav` to build nav sidecars
//! (docs/design/nav.md §6). The parse workers are this binary re-executed
//! as the hidden `lanternfish __nav-worker` (§5); it is dispatched before
//! the argument parser, which never sees it.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use lanternfish_core::{
    DataLayout, Engine, Filters, HitSet, Manifest, Query, QueryClass, SearchOpts, SearchResult,
    SkipRules,
};
use lanternfish_index::scheme::{AnyScheme, GramScheme};
use lanternfish_index::search::fmt_ms;
use lanternfish_index::sparse::{DEFAULT_MAX_NGRAM_LEN, SparseScheme, encode_table};
use lanternfish_index::{NON_GATING_LABEL, SpikeEngine, train};

/// The lanternfish spike engine CLI.
#[derive(Debug, Parser)]
#[command(name = "lanternfish", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Build an index from a manifest.
    Index(IndexArgs),
    /// Run one query or a JSONL query file.
    Search(SearchArgs),
    /// Update an index incrementally to a new manifest (contracts
    /// section 13): one overlay of tree-diff tombstones, adds and new
    /// blobs, published atomically.
    Update(UpdateArgs),
    /// Compact an updated index: a full rebuild of its manifest into a new
    /// base segment, published atomically.
    Compact(CompactArgs),
    /// Nav sidecars: strip unpublished ones, or report a generation's.
    #[command(subcommand)]
    Nav(NavCmd),
    /// Open an index and check every section CRC, content included (base
    /// and overlay).
    Verify(Target),
    /// Sparse-gram weight tables.
    #[command(subcommand)]
    Grams(GramsCmd),
    /// Diff exhaustive index results against a brute-force scan of the
    /// manifest (plumbing self-check; exits non-zero on any difference).
    Check(CheckArgs),
    /// Bigram document frequencies over the index's unique blobs, raw and
    /// ASCII-folded, plus the df of every 2-byte literal query (research).
    Bigrams(BigramArgs),
    /// The tree catalog: check its expansion against the manifest walk, or
    /// report its size and per-ref costs.
    #[command(subcommand)]
    Catalog(CatalogCmd),
}

#[derive(Debug, Subcommand)]
enum NavCmd {
    /// Delete the sidecars of segments the current generation does not name:
    /// `nav.lfnav`, the SCIP table `scip.lfscip` and prepared SCIP files
    /// (`<64 hex digits>.lfprep`). Never from a live segment, and never a
    /// prepared file that a live segment's table names. Also deletes
    /// temporary files that a killed writer left, in every segment:
    /// `nav.lfnav.tmp` and `.lanternfish-tmp-*`; and in `scip-staging`
    /// those and the staged files that a live segment's table names.
    Strip(StripArgs),
    /// Whether the current generation is nav-available under the default
    /// limits, and its nav files' sizes and stats (JSON on stdout).
    Info(Target),
}

#[derive(Debug, Args)]
struct StripArgs {
    /// The index directory.
    #[arg(long)]
    index_dir: PathBuf,
}

/// Nav sidecar flags of `index`, `update` and `compact`.
#[derive(Debug, Args)]
struct NavArgs {
    /// Build nav sidecars (`nav.lfnav`, docs/design/nav.md §6) with the
    /// default limits. `update` builds overlay nav only when the current
    /// generation already has it; turning nav on takes `index` or
    /// `compact`.
    #[arg(long)]
    nav: bool,
    /// Parse in this process instead of worker processes (tests and
    /// measurement only: no crash containment and no wall-clock backstop).
    #[arg(long, requires = "nav")]
    nav_in_process: bool,
    /// Worker processes [default: min(4, cores / 2)].
    #[arg(long, requires = "nav")]
    nav_workers: Option<usize>,
    /// Wall-clock backstop per blob, in milliseconds [default: 10000].
    #[arg(long, requires = "nav")]
    nav_timeout_ms: Option<u64>,
}

impl NavArgs {
    fn build(&self) -> Result<Option<lanternfish_index::nav::NavBuild>> {
        use lanternfish_index::nav::NavBuild;
        use lanternfish_nav::{ParseBackend, WorkerCommand, WorkerConfig};
        if !self.nav {
            return Ok(None);
        }
        if self.nav_in_process {
            if self.nav_workers.is_some() || self.nav_timeout_ms.is_some() {
                bail!("--nav-workers and --nav-timeout-ms need worker processes");
            }
            return Ok(Some(NavBuild::in_process()));
        }
        let exe = std::env::current_exe().context("locating this binary for the nav workers")?;
        let mut cfg = WorkerConfig::new(WorkerCommand {
            program: exe,
            args: vec!["__nav-worker".into()],
        });
        if let Some(n) = self.nav_workers {
            cfg.workers = n.max(1);
        }
        if let Some(ms) = self.nav_timeout_ms {
            cfg.backstop = Duration::from_millis(ms.max(1));
            cfg.cpu_secs =
                lanternfish_nav::supervisor::cpu_ceiling(cfg.backstop, cfg.recycle_after);
        }
        Ok(Some(NavBuild::new(ParseBackend::Worker(cfg))))
    }
}

#[derive(Debug, Args)]
struct CompactArgs {
    #[command(flatten)]
    target: Target,
    #[command(flatten)]
    nav: NavArgs,
    #[command(flatten)]
    rules: RulesArgs,
}

/// Content-rule flags of `index` and `compact` (D42). `index` starts from
/// the daemon's default (2 MiB, no globs); `compact` from the rules
/// recorded in the index. A flag replaces its part only.
#[derive(Debug, Args, Default)]
struct RulesArgs {
    /// Files larger than this many bytes are path-only (1 to 16777216, the
    /// content ceiling)
    /// [index default: 2097152, the daemon's; compact default: the
    /// index's recorded cap].
    #[arg(long)]
    max_content_bytes: Option<u64>,
    /// Content-index paths matching this glob up to the always ceiling
    /// (repeatable; replaces the recorded list).
    #[arg(long = "always-index-content", value_name = "GLOB")]
    always_index_content: Vec<String>,
    /// Never content-index paths matching this glob: path-only,
    /// `excluded_by_config` (repeatable; replaces the recorded list).
    #[arg(long = "never-index-content", value_name = "GLOB")]
    never_index_content: Vec<String>,
    /// Drop both recorded glob lists.
    #[arg(long, conflicts_with_all = ["always_index_content", "never_index_content"])]
    no_content_globs: bool,
}

impl RulesArgs {
    /// `base` with the flags' parts replaced (validated as the daemon's
    /// configuration is).
    fn resolve(&self, base: &SkipRules) -> Result<SkipRules> {
        let mut spec = base.spec();
        if let Some(m) = self.max_content_bytes {
            spec.max_content_bytes = m;
        }
        if self.no_content_globs {
            spec.always_index_content.clear();
            spec.never_index_content.clear();
        }
        if !self.always_index_content.is_empty() {
            spec.always_index_content = self.always_index_content.clone();
        }
        if !self.never_index_content.is_empty() {
            spec.never_index_content = self.never_index_content.clone();
        }
        Ok(SkipRules::with_max_content_bytes(spec.max_content_bytes)?
            .with_globs(spec.always_index_content, spec.never_index_content)?)
    }
}

/// One stderr line naming the content rules a command uses.
fn describe_rules(r: &SkipRules) -> String {
    let spec = r.spec();
    format!(
        "content rules: max_content_bytes={} always_index_content={:?} never_index_content={:?} \
         (fingerprint {})",
        spec.max_content_bytes,
        spec.always_index_content,
        spec.never_index_content,
        r.fingerprint()
    )
}

#[derive(Debug, Subcommand)]
enum CatalogCmd {
    /// Expand every doc and compare with the indexed occurrences of the
    /// manifest walk, exactly (exits non-zero on any difference).
    Check(CatalogOut),
    /// Catalog sections, sizes and the marginal cost of every ref.
    Stats(CatalogOut),
}

#[derive(Debug, Args)]
struct CatalogOut {
    #[command(flatten)]
    target: Target,
    /// Also write the result as JSON here.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct BigramArgs {
    #[command(flatten)]
    target: Target,
    /// Query files whose 2-byte literal queries get their df reported.
    #[arg(long)]
    queries: Vec<PathBuf>,
    /// Output JSON.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SchemeName {
    /// Case-folded trigrams (format v1).
    Trigram,
    /// Sparse n-grams (format v2).
    Sparse,
}

#[derive(Debug, Args)]
struct IndexArgs {
    #[command(flatten)]
    target: Target,
    /// Weight table for `--gram-scheme sparse` [default: the built-in
    /// trained table].
    #[arg(long)]
    weights: Option<PathBuf>,
    /// Postings memory budget in MiB; postings beyond it are spilled to
    /// sorted runs on disk and merged (the index is the same) [default:
    /// $LANTERNFISH_INDEX_MEMORY_MB, else 4096].
    #[arg(long)]
    memory_budget_mb: Option<usize>,
    #[command(flatten)]
    nav: NavArgs,
    #[command(flatten)]
    rules: RulesArgs,
}

#[derive(Debug, Subcommand)]
enum GramsCmd {
    /// Train a pair-weight table on a manifest (deterministic).
    Train(TrainArgs),
    /// Describe a weight table (hash, provenance).
    Info(InfoArgs),
}

#[derive(Debug, Args)]
struct TrainArgs {
    /// Training manifest (e.g. `$LANTERNFISH_DATA/manifests/train.json`).
    #[arg(long)]
    manifest: PathBuf,
    /// Evaluation manifests whose blobs are excluded (repeatable).
    #[arg(long)]
    exclude_manifest: Vec<PathBuf>,
    /// Output table [default:
    /// `$LANTERNFISH_DATA/experiments/sparse/weights/<tier>-m<N>.tgw`].
    #[arg(long)]
    out: Option<PathBuf>,
    /// `max_ngram_len` recorded in the table (overridable at index time).
    #[arg(long, default_value_t = DEFAULT_MAX_NGRAM_LEN)]
    max_ngram_len: usize,
    /// Largest share of the raw pair total one repo may contribute.
    #[arg(long, default_value_t = 0.10)]
    repo_cap: f64,
}

#[derive(Debug, Args)]
struct InfoArgs {
    /// Table file [default: the built-in trained table].
    #[arg(long)]
    weights: Option<PathBuf>,
    /// Override `max_ngram_len` (changes the hash).
    #[arg(long)]
    max_ngram_len: Option<usize>,
}

#[derive(Debug, Args)]
struct UpdateArgs {
    #[command(flatten)]
    target: Target,
    /// Afterwards, compare every occurrence of the updated index with the
    /// manifest walk, exactly (exits non-zero on any difference).
    #[arg(long)]
    check: bool,
    #[command(flatten)]
    nav: NavArgs,
}

#[derive(Debug, Args)]
struct CheckArgs {
    #[command(flatten)]
    target: Target,
    /// A JSONL query file.
    #[arg(long)]
    queries: PathBuf,
}

#[derive(Debug, Args)]
struct Target {
    /// Manifest JSON (e.g. `$LANTERNFISH_DATA/manifests/T0.json`).
    #[arg(long)]
    manifest: PathBuf,
    /// Index directory [default: `$LANTERNFISH_DATA/indexes/lanternfish/<tier>`,
    /// or `lanternfish-sparse-m<N>/<tier>` for sparse].
    #[arg(long)]
    index_dir: Option<PathBuf>,
    /// Gram scheme (index: the one to build [default: trigram]; otherwise
    /// checked against the index header). Sparse is opt-in only (K3).
    #[arg(long, value_enum)]
    gram_scheme: Option<SchemeName>,
    /// `max_ngram_len` for sparse grams [default: 16]. Needs
    /// `--gram-scheme sparse`; it never selects sparse on its own.
    #[arg(long, requires = "gram_scheme")]
    max_ngram_len: Option<usize>,
}

impl Target {
    /// Trigram unless `--gram-scheme` names another scheme.
    fn scheme_name(&self) -> SchemeName {
        self.gram_scheme.unwrap_or(SchemeName::Trigram)
    }

    /// `--max-ngram-len` only means something for sparse grams.
    fn validate(&self) -> Result<()> {
        if self.max_ngram_len.is_some() && self.scheme_name() != SchemeName::Sparse {
            bail!("--max-ngram-len needs --gram-scheme sparse");
        }
        Ok(())
    }

    fn max_len(&self) -> usize {
        self.max_ngram_len.unwrap_or(DEFAULT_MAX_NGRAM_LEN)
    }

    /// Engine directory name under `indexes/`.
    fn engine_dir(&self) -> String {
        match self.scheme_name() {
            SchemeName::Trigram => "lanternfish".into(),
            SchemeName::Sparse => format!("lanternfish-sparse-m{}", self.max_len()),
        }
    }

    /// Fail if the flags name a scheme other than the index's.
    fn check_against(&self, got: &AnyScheme) -> Result<()> {
        if self.gram_scheme.is_none() && self.max_ngram_len.is_none() {
            return Ok(());
        }
        let ok = match (self.scheme_name(), got) {
            (SchemeName::Trigram, AnyScheme::Trigram) => true,
            (SchemeName::Sparse, AnyScheme::Sparse(s)) => {
                self.max_ngram_len.is_none_or(|n| n == s.max_gram_len())
            }
            _ => false,
        };
        if !ok {
            bail!(
                "index is {}, but the flags ask for {:?}{}",
                got.describe(),
                self.scheme_name(),
                self.max_ngram_len
                    .map(|n| format!(" with max_ngram_len {n}"))
                    .unwrap_or_default()
            );
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
struct SearchArgs {
    #[command(flatten)]
    target: Target,
    /// A single pattern (literal unless `--regex`).
    #[arg(long, conflicts_with = "queries", required_unless_present = "queries")]
    pattern: Option<String>,
    /// Treat `--pattern` as a regex.
    #[arg(long, requires = "pattern")]
    regex: bool,
    /// ASCII-only case-insensitive (D3).
    #[arg(short = 'i', long, requires = "pattern")]
    ignore_case: bool,
    /// Restrict to these repo ids (repeatable).
    #[arg(long, requires = "pattern")]
    repo: Vec<String>,
    /// A JSONL query file (requires `--out-dir`, since hit JSONL carries no query id).
    #[arg(long, requires = "out_dir")]
    queries: Option<PathBuf>,
    /// Write one `<id>.jsonl` hit file per query here (with `--queries`).
    #[arg(long, requires = "queries")]
    out_dir: Option<PathBuf>,
    /// Top-k in (repo, ref, path) groups.
    #[arg(short = 'k', long, conflicts_with = "exhaustive")]
    k: Option<usize>,
    /// Force exhaustive search (ignores any per-query k).
    #[arg(long)]
    exhaustive: bool,
    /// Omit line text from hits.
    #[arg(long)]
    no_line_text: bool,
    /// Per-query wall-clock budget in milliseconds.
    #[arg(long)]
    budget_ms: Option<u64>,
}

fn load(target: &Target) -> Result<(Manifest, PathBuf)> {
    target.validate()?;
    load_in(target, &target.engine_dir())
}

/// Load the manifest; the index directory defaults to `indexes/<engine_dir>/<tier>`.
fn load_in(target: &Target, engine_dir: &str) -> Result<(Manifest, PathBuf)> {
    let manifest = Manifest::load(&target.manifest)
        .with_context(|| format!("loading {}", target.manifest.display()))?;
    let dir = target
        .index_dir
        .clone()
        .unwrap_or_else(|| DataLayout::from_env().index_dir(engine_dir, &manifest.tier));
    Ok((manifest, dir))
}

fn open(target: &Target) -> Result<SpikeEngine> {
    let (manifest, dir) = load(target)?;
    // The index's own rules (review M3): `check` and `catalog check`
    // compare against a walk under them.
    let rules = lanternfish_index::recorded_rules(&dir)
        .with_context(|| format!("opening index {}", dir.display()))?;
    let mut e = SpikeEngine::legacy_d2().with_rules(rules);
    e.open(&manifest, &dir)
        .with_context(|| format!("opening index {}", dir.display()))?;
    let idx = e.index_handle().context("index not open")?;
    target.check_against(idx.scheme())?;
    Ok(e)
}

fn summary(q: &Query, r: &SearchResult) -> String {
    let s = &r.stats;
    let opt = |v: Option<u64>| v.map_or_else(|| "-".to_owned(), |v| v.to_string());
    format!(
        "{id}\thits={hits}\tcomplete={complete}{reason}\tcandidates={c}\tmatched_docs={m}\tbytes_scanned={b}\telapsed={e} [{NON_GATING_LABEL}]",
        id = q.id,
        hits = r.hits.len(),
        complete = r.complete,
        reason = r
            .truncation_reason
            .as_ref()
            .map(|t| format!(" ({t:?})"))
            .unwrap_or_default(),
        c = opt(s.candidates),
        m = opt(s.matched_docs),
        b = opt(s.bytes_scanned),
        e = fmt_ms(s.elapsed),
    )
}

fn run_search(a: &SearchArgs) -> Result<()> {
    let engine = open(&a.target)?;
    let opts = SearchOpts {
        k: a.k,
        exhaustive: a.exhaustive,
        budget: a.budget_ms.map(Duration::from_millis),
        include_line_text: !a.no_line_text,
        ..Default::default()
    };
    let queries = match (&a.pattern, &a.queries) {
        (Some(p), None) => vec![Query {
            id: "cli".into(),
            class: QueryClass::C1,
            pattern: p.clone(),
            is_regex: a.regex,
            case_sensitive: !a.ignore_case,
            filters: Filters {
                repo: (!a.repo.is_empty()).then(|| a.repo.clone()),
            },
            k: None,
        }],
        (None, Some(path)) => lanternfish_core::query::read_queries_jsonl(path)?,
        _ => bail!("give exactly one of --pattern or --queries"),
    };
    if let Some(dir) = &a.out_dir {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut total = Duration::ZERO;
    for q in &queries {
        let r = engine.search(q, &opts)?;
        total += r.stats.elapsed;
        eprintln!("{}", summary(q, &r));
        let set: HitSet = r.hits.into_iter().collect();
        match &a.out_dir {
            Some(dir) => set.write_jsonl(dir.join(format!("{}.jsonl", q.id)))?,
            None => set.write_jsonl_to(&mut out)?,
        }
    }
    out.flush()?;
    if queries.len() > 1 {
        eprintln!(
            "{} queries, total search time {} [{NON_GATING_LABEL}]",
            queries.len(),
            fmt_ms(total)
        );
    }
    Ok(())
}

fn build_scheme(a: &IndexArgs) -> Result<AnyScheme> {
    let t = &a.target;
    t.validate()?;
    Ok(match t.scheme_name() {
        SchemeName::Trigram => {
            if a.weights.is_some() {
                bail!("--weights needs --gram-scheme sparse");
            }
            AnyScheme::Trigram
        }
        SchemeName::Sparse => AnyScheme::Sparse(match &a.weights {
            None => SparseScheme::default_trained(t.max_len())?,
            Some(p) => {
                let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
                // Without --max-ngram-len, the length recorded in the file.
                SparseScheme::from_table_file(&bytes, t.max_ngram_len)
                    .with_context(|| format!("loading weight table {}", p.display()))?
            }
        }),
    })
}

fn run_index(a: &IndexArgs) -> Result<()> {
    let t = &a.target;
    let scheme = build_scheme(a)?;
    // The default directory follows the resolved length (it may come from
    // the --weights file).
    let engine_dir = match &scheme {
        AnyScheme::Trigram => "lanternfish".to_owned(),
        AnyScheme::Sparse(s) => format!("lanternfish-sparse-m{}", s.max_gram_len()),
    };
    let (manifest, dir) = load_in(t, &engine_dir)?;
    // A build (fresh or over an existing generation) takes its rules from
    // the flags over the daemon's default, never from the old index.
    let rules = a.rules.resolve(&SkipRules::with_max_content_bytes(
        lanternfish_core::DEFAULT_MAX_CONTENT_BYTES,
    )?)?;
    eprintln!("{}", describe_rules(&rules));
    let mut engine = SpikeEngine::with_scheme(scheme.clone(), rules);
    if let Some(mb) = a.memory_budget_mb {
        engine = engine.with_memory_budget(mb.saturating_mul(1 << 20));
    }
    if let Some(nb) = a.nav.build()? {
        engine = engine.with_nav(nb);
    }
    // A directory with a published generation (perhaps one a daemon
    // serves): build a new base segment and publish it atomically, taking
    // the publish lock only around the publish, so readers keep serving
    // the old generation throughout and CURRENT is never absent (design
    // serving-incremental.md §2.3). An unreadable CURRENT is an error.
    let stats = if lanternfish_index::read_current_strict(&dir)?.is_some() {
        eprintln!(
            "rebuilding {} into a new base segment of {} (published atomically)",
            scheme.describe(),
            dir.display()
        );
        engine.rebuild(&manifest, &dir)?
    } else {
        // A fresh (or pre-snapshot) directory: an in-place build under the
        // exclusive data-root lease, so no other build or bench uses it.
        let lease = lanternfish_core::Lease::exclusive(&dir, "lanternfish index: building")?;
        if let Some(prev) = lease.replaced_stale() {
            eprintln!("note: took over a stale lease (previous holder exited: {prev})");
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        eprintln!("building {} into {}", scheme.describe(), dir.display());
        engine.index(&manifest, &dir)?
    };
    println!("{}", serde_json::to_string_pretty(&stats)?);
    eprintln!(
        "indexed {} unique blobs ({} bytes) from {} refs into {} in {} [{NON_GATING_LABEL}]",
        stats.unique_blobs,
        stats.content_bytes,
        stats.refs,
        dir.display(),
        fmt_ms(stats.elapsed)
    );
    Ok(())
}

fn run_update(a: &UpdateArgs) -> Result<()> {
    let (manifest, dir) = load(&a.target)?;
    // No whole-run lease: `update` takes the writer lock, and the publish
    // lock only around publish and GC, so pinned readers keep serving.
    if lanternfish_index::snapshot::read_record(&dir)?.is_none() {
        bail!(
            "{} has no snapshot (CURRENT); build it with `lanternfish index` first",
            dir.display()
        );
    }
    // The base's recorded rules: an update never changes them (review M3;
    // other rules take `compact` with flags).
    let rules = lanternfish_index::recorded_rules(&dir)?;
    eprintln!("{}", describe_rules(&rules));
    let mut engine = SpikeEngine::legacy_d2().with_rules(rules);
    if let Some(nb) = a.nav.build()? {
        engine = engine.with_nav(nb);
    }
    let stats = engine.update(&manifest, &dir)?;
    println!("{}", serde_json::to_string_pretty(&stats)?);
    eprintln!(
        "updated {} to generation {}: {} new docs, {} bytes written in {} [{NON_GATING_LABEL}]",
        dir.display(),
        engine.snapshot().map_or(0, |s| s.generation()),
        stats.unique_blobs,
        stats.index_bytes,
        fmt_ms(stats.elapsed)
    );
    if a.check {
        let snap = engine.snapshot().context("index not open")?;
        let got = snap.occurrences()?;
        let mut want = Vec::new();
        lanternfish_core::walk_manifest(&manifest, engine.rules(), |it| {
            if it.verdict.is_indexed() {
                want.push((
                    it.occ.repo_id.clone(),
                    it.occ.ref_name.clone(),
                    it.occ.path.clone(),
                    it.occ.blob.to_string(),
                ));
            }
            Ok(())
        })?;
        want.sort();
        if got != want {
            bail!(
                "update check: {} occurrences, the walk has {} (they differ)",
                got.len(),
                want.len()
            );
        }
        eprintln!("update check: {} occurrences equal the walk's", got.len());
    }
    Ok(())
}

fn run_compact(a: &CompactArgs) -> Result<()> {
    let (manifest, dir) = load(&a.target)?;
    // As `run_update`: the writer lock and a short publish window only.
    // The recorded rules, except where a flag says otherwise (review M3).
    let rules = a.rules.resolve(&lanternfish_index::recorded_rules(&dir)?)?;
    eprintln!("{}", describe_rules(&rules));
    let mut engine = SpikeEngine::legacy_d2().with_rules(rules);
    if let Some(nb) = a.nav.build()? {
        engine = engine.with_nav(nb);
    }
    let stats = engine.compact(&manifest, &dir)?;
    println!("{}", serde_json::to_string_pretty(&stats)?);
    eprintln!(
        "compacted {} in {} [{NON_GATING_LABEL}]",
        dir.display(),
        fmt_ms(stats.elapsed)
    );
    Ok(())
}

fn run_verify(t: &Target) -> Result<()> {
    let e = open(t)?;
    let snap = e.snapshot().context("index not open")?;
    snap.verify_content()?;
    let idx = snap.base();
    if let Some(ov) = snap.overlay_data() {
        eprintln!(
            "generation {}: overlay of {} live refs, {} overlay docs",
            snap.generation(),
            ov.refs.len(),
            snap.overlay_index().map_or(0, |i| i.n_docs())
        );
    }
    eprintln!(
        "ok: format v{}, {}, {} docs, {} grams, {} gram table bytes, {} postings bytes",
        idx.format_version(),
        idx.scheme().describe(),
        idx.n_docs(),
        idx.n_grams(),
        idx.gram_table_bytes(),
        idx.postings_bytes()
    );
    Ok(())
}

fn run_train(a: &TrainArgs) -> Result<()> {
    let manifest =
        Manifest::load(&a.manifest).with_context(|| format!("loading {}", a.manifest.display()))?;
    let mut opts = train::TrainOpts {
        repo_cap: a.repo_cap,
        ..Default::default()
    };
    for p in &a.exclude_manifest {
        let m = Manifest::load(p).with_context(|| format!("loading {}", p.display()))?;
        let blobs = train::eval_blobs(&m)?;
        eprintln!(
            "excluding {} blobs of {} ({})",
            blobs.len(),
            m.tier,
            p.display()
        );
        opts.exclude.extend(blobs);
        opts.excluded_manifests.push(format!(
            "{}:{}",
            m.tier,
            lanternfish_index::manifest_fingerprint(&m)
        ));
    }
    let (table, report) = train::train(&manifest, &opts)?;
    // Validate the length bound before writing anything.
    let scheme = SparseScheme::new(table.clone(), a.max_ngram_len)?;
    let out = a.out.clone().unwrap_or_else(|| {
        DataLayout::from_env()
            .root()
            .join("experiments/sparse/weights")
            .join(format!("{}-m{}.tgw", manifest.tier, a.max_ngram_len))
    });
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let bytes = encode_table(&table, a.max_ngram_len, scheme.key_fn());
    let tmp = out.with_extension("tgw.tmp");
    std::fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &out).with_context(|| format!("publishing {}", out.display()))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    eprintln!(
        "wrote {} ({} bytes): weight_table_hash={:016x} max_ngram_len={} blobs={} bytes={} \
         pairs={} distinct_pairs={} excluded_blobs={}",
        out.display(),
        bytes.len(),
        scheme.table_hash(),
        a.max_ngram_len,
        report.blobs,
        report.bytes,
        report.pairs,
        report.distinct_pairs,
        report.excluded_blobs
    );
    Ok(())
}

fn run_info(a: &InfoArgs) -> Result<()> {
    let (scheme, src) = match &a.weights {
        None => (
            SparseScheme::default_trained(a.max_ngram_len.unwrap_or(DEFAULT_MAX_NGRAM_LEN))?,
            "built-in".to_owned(),
        ),
        Some(p) => {
            let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
            (
                SparseScheme::from_table_file(&bytes, a.max_ngram_len)?,
                p.display().to_string(),
            )
        }
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "source": src,
            "weight_table_hash": format!("{:016x}", scheme.table_hash()),
            "max_ngram_len": scheme.max_gram_len(),
            "permutation": scheme.table().is_permutation(),
            "provenance": serde_json::from_str::<serde_json::Value>(scheme.table().provenance())
                .unwrap_or_else(|_| serde_json::json!(scheme.table().provenance())),
        }))?
    );
    Ok(())
}

fn run_check(a: &CheckArgs) -> Result<()> {
    let (manifest, _) = load(&a.target)?;
    let engine = open(&a.target)?;
    let queries = lanternfish_core::query::read_queries_jsonl(&a.queries)?;
    let truth = lanternfish_index::check::brute_force(&manifest, engine.rules(), &queries)?;
    let mut failures = 0usize;
    let mut total_hits = 0usize;
    for (q, t) in queries.iter().zip(&truth) {
        let r = engine.search(q, &SearchOpts::exhaustive())?;
        let got: HitSet = r.hits.iter().cloned().collect();
        let d = HitSet::diff(t, &got);
        total_hits += t.len();
        let ok = d.is_exact() && r.complete;
        if !ok {
            failures += 1;
        }
        eprintln!(
            "{}\t{}\ttruth={}\tmissing={}\textra={}\tcandidates={}\telapsed={} [{NON_GATING_LABEL}]",
            if ok { "ok" } else { "FAIL" },
            q.id,
            t.len(),
            d.missing.len(),
            d.extra.len(),
            r.stats.candidates.unwrap_or(0),
            fmt_ms(r.stats.elapsed)
        );
    }
    eprintln!(
        "{} queries, {total_hits} truth hits, {failures} failing",
        queries.len()
    );
    if failures > 0 {
        bail!("{failures} queries disagree with the brute-force scan");
    }
    Ok(())
}

fn run_nav_strip(a: &StripArgs) -> Result<()> {
    let r = lanternfish_index::nav::strip(&a.index_dir)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "removed": r.removed,
            "pinned": r.pinned,
        }))?
    );
    Ok(())
}

fn run_nav_info(t: &Target) -> Result<()> {
    use lanternfish_index::nav::{NavBuild, NavView};
    let e = open(t)?;
    let snap = e.snapshot().context("index not open")?;
    let g = snap.as_generation();
    let view = NavView::open(g, NavBuild::in_process().scheme())?;
    let mut files = serde_json::Map::new();
    let mut segs = vec![g.record().map_or(".".to_owned(), |r| r.base.dir.clone())];
    if let Some(o) = g.record().and_then(|r| r.overlay.as_ref()) {
        segs.push(o.dir.clone());
    }
    for rel in segs {
        let seg = g.dir().join(&rel);
        let size = |f: &str| std::fs::metadata(seg.join(f)).map(|m| m.len()).ok();
        files.insert(
            rel,
            serde_json::json!({
                "nav_bytes": size(lanternfish_index::nav::NAV_FILE),
                "index_bytes": size(lanternfish_index::format::INDEX_FILE),
                "content_bytes": size(lanternfish_index::format::CONTENT_FILE),
            }),
        );
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "generation": g.number(),
            "nav_available_default_limits": view.available(),
            "nav_file_bytes": view.file_bytes(),
            "segments": files,
        }))?
    );
    Ok(())
}

fn main() -> Result<()> {
    // The nav parse worker (docs/design/nav.md §5): before clap, which
    // would refuse its arguments. Never returns.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "__nav-worker")
    {
        lanternfish_nav::worker::main();
    }
    lanternfish_index::update::warn_if_test_seams("lanternfish");
    let cli = Cli::parse();
    match &cli.cmd {
        Cmd::Index(a) => run_index(a),
        Cmd::Search(a) => run_search(a),
        Cmd::Update(a) => run_update(a),
        Cmd::Compact(a) => run_compact(a),
        Cmd::Nav(NavCmd::Strip(a)) => run_nav_strip(a),
        Cmd::Nav(NavCmd::Info(t)) => run_nav_info(t),
        Cmd::Verify(t) => run_verify(t),
        Cmd::Check(a) => run_check(a),
        Cmd::Grams(GramsCmd::Train(a)) => run_train(a),
        Cmd::Grams(GramsCmd::Info(a)) => run_info(a),
        Cmd::Bigrams(a) => run_bigrams(a),
        Cmd::Catalog(CatalogCmd::Check(a)) => run_catalog_check(a),
        Cmd::Catalog(CatalogCmd::Stats(a)) => run_catalog_stats(a),
    }
}

fn write_json(out: Option<&PathBuf>, v: &serde_json::Value) -> Result<()> {
    let text = serde_json::to_string_pretty(v)?;
    println!("{text}");
    if let Some(p) = out {
        std::fs::write(p, text).with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(())
}

/// The catalog commands describe one segment: refuse an updated index.
fn base_only(e: &SpikeEngine) -> Result<()> {
    if e.snapshot().and_then(|s| s.overlay_data()).is_some() {
        bail!(
            "the index has an overlay; `catalog` covers the base segment only              (use `lanternfish update --check`, or `lanternfish compact` first)"
        );
    }
    Ok(())
}

fn run_catalog_check(a: &CatalogOut) -> Result<()> {
    let (manifest, _) = load(&a.target)?;
    let e = open(&a.target)?;
    base_only(&e)?;
    let idx = e.index_handle().context("index not open")?;
    let c = lanternfish_index::check::catalog(&manifest, e.rules(), idx)?;
    eprintln!(
        "catalog check: walk {} occurrences, expanded {}, missing {}, extra {}, \
         repo bitmap mismatches {}; expand {:.2} s, walk {:.2} s [{NON_GATING_LABEL}]",
        c.walk_occurrences,
        c.expanded_occurrences,
        c.missing,
        c.extra,
        c.repo_bitmap_mismatches,
        c.expand_secs,
        c.walk_secs
    );
    write_json(a.out.as_ref(), &serde_json::to_value(&c)?)?;
    if !c.is_exact() {
        bail!("catalog expansion differs from the manifest walk");
    }
    Ok(())
}

fn run_catalog_stats(a: &CatalogOut) -> Result<()> {
    let e = open(&a.target)?;
    base_only(&e)?;
    let idx = e.index_handle().context("index not open")?;
    let s = lanternfish_index::catalog_stats(idx)?;
    write_json(a.out.as_ref(), &s)
}

fn run_bigrams(a: &BigramArgs) -> Result<()> {
    let e = open(&a.target)?;
    base_only(&e)?;
    let idx = e.index_handle().context("index not open")?;
    let started = std::time::Instant::now();
    let df = lanternfish_index::bigram::bigram_df(idx)?;
    let mut queries = Vec::new();
    for p in &a.queries {
        for q in lanternfish_core::query::read_queries_jsonl(p)? {
            let b = q.pattern.as_bytes();
            if q.is_regex || b.len() != 2 {
                continue;
            }
            let fold = lanternfish_index::fold::fold_byte;
            let (kr, kf) = (
                lanternfish_index::bigram::key(b[0], b[1]),
                lanternfish_index::bigram::key(fold(b[0]), fold(b[1])),
            );
            let (raw, folded) = (df.raw[kr], df.folded[kf]);
            let (raw_b, folded_b) = (df.raw_bytes[kr], df.folded_bytes[kf]);
            queries.push(serde_json::json!({
                "id": q.id,
                "class": q.class,
                "pattern": q.pattern,
                "case_sensitive": q.case_sensitive,
                "df": if q.case_sensitive { raw } else { folded },
                "df_raw": raw,
                "df_folded": folded,
                "bytes": if q.case_sensitive { raw_b } else { folded_b },
            }));
        }
    }
    let out = serde_json::json!({
        "tier": idx.meta().tier,
        "docs": df.docs,
        "bytes": df.bytes,
        "raw": df.raw,
        "folded": df.folded,
        "raw_bytes": df.raw_bytes,
        "folded_bytes": df.folded_bytes,
        "two_byte_literal_queries": queries,
    });
    std::fs::write(&a.out, serde_json::to_vec(&out)?)
        .with_context(|| format!("writing {}", a.out.display()))?;
    eprintln!(
        "bigram df over {} docs ({} bytes) in {} [{NON_GATING_LABEL}]; wrote {}",
        df.docs,
        df.bytes,
        fmt_ms(started.elapsed()),
        a.out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    fn index_target(args: &[&str]) -> Result<Target, clap::Error> {
        let mut argv = vec!["lanternfish", "index", "--manifest", "m.json"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv)?.cmd {
            Cmd::Index(a) => Ok(a.target),
            _ => unreachable!(),
        }
    }

    /// Trigram is the default; sparse needs an explicit `--gram-scheme`.
    #[test]
    fn trigram_is_the_default_scheme() {
        let t = index_target(&[]).unwrap();
        assert_eq!(t.scheme_name(), SchemeName::Trigram);
        assert_eq!(t.engine_dir(), "lanternfish");
        t.validate().unwrap();

        // --max-ngram-len alone does not opt in to sparse.
        assert!(index_target(&["--max-ngram-len", "8"]).is_err());
        let t = index_target(&["--gram-scheme", "trigram", "--max-ngram-len", "8"]).unwrap();
        assert!(t.validate().is_err());

        let t = index_target(&["--gram-scheme", "sparse", "--max-ngram-len", "8"]).unwrap();
        assert_eq!(t.scheme_name(), SchemeName::Sparse);
        assert_eq!(t.engine_dir(), "lanternfish-sparse-m8");
        t.validate().unwrap();
    }

    #[test]
    fn default_index_dir_follows_layout() {
        use std::path::Path;
        let l = DataLayout::new("/d");
        assert_eq!(
            l.index_dir("lanternfish", "T0"),
            Path::new("/d/indexes/lanternfish/T0")
        );
    }
}
