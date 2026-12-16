//! Lane **harness**: drives any [`lanternfish_core::Engine`] over a manifest and
//! a query set, diffs results against oracle truth (zero false negatives),
//! and writes reports to `<data>/reports/`. Latency is printed but labelled
//! "non-gating (macOS dev box)" in this phase.
//!
//! Engines the harness can construct ([`make_engine`]):
//!
//! | name | what |
//! |---|---|
//! | `null` | [`lanternfish_core::NullEngine`]: finds nothing |
//! | `stub` | [`stub::StubEngine`]: replays `fixtures/golden.json` |
//! | `rg` | the oracle crate's primary oracle |
//! | `grep` | the oracle crate's independent oracle |
//! | `rg-direct` | [`rg_direct::RgDirectEngine`]: harness-local ripgrep adapter |
//! | `zoekt` | [`zoekt::ZoektEngine`]: pinned Zoekt via its JSON API |
//! | `lanternfish` | the engine crate's spike |

pub mod agreement;
pub mod http;
pub mod judge;
pub mod report;
pub mod rg_direct;
pub mod runner;
pub mod sample;
pub mod stub;
pub mod topk;
pub mod zoekt;

/// Label every latency number carries in the dev-machine phase (defined in core).
pub use lanternfish_core::NON_GATING_LABEL;

/// The skip rules of every evaluation run: the frozen D2 rules (1 MiB) the
/// T1 truth caches, the Zoekt baseline and the frozen query sets' answers
/// were produced under (`docs/design/content-rules.md` §10). Every engine
/// and oracle the harness compares runs under these; the product default
/// (D42, 2 MiB) is not an evaluation setting until the settings are re-frozen.
pub const EVAL_RULES: lanternfish_core::SkipRules = lanternfish_core::SkipRules::LEGACY_D2;

/// All engines the harness knows how to construct, by name.
pub fn engine_names() -> &'static [&'static str] {
    &[
        "null",
        "stub",
        "rg",
        "grep",
        "rg-direct",
        "zoekt",
        "lanternfish",
    ]
}

/// Construct an engine by name, under [`EVAL_RULES`] given explicitly
/// (never a constructor's default; review M4), and checked with
/// [`check_eval_rules`].
pub fn make_engine(name: &str) -> anyhow::Result<Box<dyn lanternfish_core::Engine>> {
    let e: Box<dyn lanternfish_core::Engine> = match name {
        "null" => Box::new(lanternfish_core::NullEngine),
        "stub" => Box::new(stub::StubEngine::golden()?),
        "rg" => Box::new(lanternfish_oracle::RgOracle::legacy_d2().with_rules(EVAL_RULES)),
        "grep" => Box::new(lanternfish_oracle::GrepOracle::legacy_d2().with_rules(EVAL_RULES)),
        "rg-direct" => Box::new(rg_direct::RgDirectEngine::new()),
        "zoekt" => Box::new(zoekt::ZoektEngine::new()),
        "lanternfish" => {
            Box::new(lanternfish_index::SpikeEngine::legacy_d2().with_rules(EVAL_RULES))
        }
        other => anyhow::bail!(
            "unknown engine {other:?}; known engines: {}",
            engine_names().join(", ")
        ),
    };
    check_eval_rules(e.as_ref())?;
    Ok(e)
}

/// Refuse an engine whose content rules are not [`EVAL_RULES`]: every
/// report and truth cache is stamped with `EVAL_RULES`, so an engine under
/// other rules would be compared, and recorded, under the wrong ones.
pub fn check_eval_rules(e: &dyn lanternfish_core::Engine) -> anyhow::Result<()> {
    if let Some(r) = e.content_rules() {
        anyhow::ensure!(
            *r == EVAL_RULES,
            "engine {} runs under content rules {} but evaluation is stamped with {} \
             (EVAL_RULES)",
            e.name(),
            r.fingerprint(),
            EVAL_RULES.fingerprint()
        );
    }
    Ok(())
}
