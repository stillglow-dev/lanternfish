//! Report files.
//!
//! Each run writes `<data>/reports/<YYYYMMDD-HHMMSS>-bench-<tier>/` (the
//! contract §6 layout) holding `bench-<tier>-<engine>.{json,md}` per engine,
//! and refreshes the flat `<data>/reports/bench-<tier>-<engine>.{json,md}`
//! "latest" copies. Every latency shown carries [`crate::NON_GATING_LABEL`].

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use lanternfish_core::DataLayout;

use crate::runner::{EngineReport, ModeOutcome, ModeSummary, Status};

/// `YYYYMMDD-HHMMSS` in UTC.
pub fn utc_stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Write the oracle agreement report to `<data>/reports/<stamp>-agreement-<tier>/`
/// and the flat `<data>/reports/agreement-<tier>.{json,md}` latest copy.
pub fn write_agreement(
    data: &DataLayout,
    tier: &str,
    a: &crate::agreement::AgreementReport,
) -> anyhow::Result<Vec<PathBuf>> {
    let stamp = utc_stamp(SystemTime::now());
    let root = data.reports();
    let run_dir = root.join(format!("{stamp}-agreement-{tier}"));
    fs::create_dir_all(&run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let json = serde_json::to_string_pretty(a)? + "\n";
    let md = crate::agreement::markdown(a);
    let mut written = Vec::new();
    for dir in [&run_dir, &root] {
        let base = format!("agreement-{tier}");
        let jp = dir.join(format!("{base}.json"));
        let mp = dir.join(format!("{base}.md"));
        fs::write(&jp, &json).with_context(|| format!("writing {}", jp.display()))?;
        fs::write(&mp, &md).with_context(|| format!("writing {}", mp.display()))?;
        written.push(jp);
        written.push(mp);
    }
    Ok(written)
}

/// Write every report as JSON and Markdown. Returns the paths written.
pub fn write_reports(
    data: &DataLayout,
    tier: &str,
    reports: &[EngineReport],
) -> anyhow::Result<Vec<PathBuf>> {
    let stamp = utc_stamp(SystemTime::now());
    let root = data.reports();
    let run_dir = root.join(format!("{stamp}-bench-{tier}"));
    fs::create_dir_all(&run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let mut written = Vec::new();
    for r in reports {
        let base = format!("bench-{tier}-{}", r.engine);
        let json = serde_json::to_string_pretty(r)? + "\n";
        let md = markdown(r);
        for dir in [&run_dir, &root] {
            let jp = dir.join(format!("{base}.json"));
            let mp = dir.join(format!("{base}.md"));
            fs::write(&jp, &json).with_context(|| format!("writing {}", jp.display()))?;
            fs::write(&mp, &md).with_context(|| format!("writing {}", mp.display()))?;
            written.push(jp);
            written.push(mp);
        }
    }
    Ok(written)
}

fn ms(us: u64) -> String {
    format!("{:.2}", us as f64 / 1000.0)
}

fn mode_cells(m: &ModeSummary) -> String {
    if m.queries == 0 {
        return "– | – | – | – | –".into();
    }
    format!(
        "{}/{} | {} | {} | {} | {}",
        m.pass,
        m.queries,
        m.error,
        m.false_negatives,
        ms(m.latency.p50_us),
        ms(m.latency.p99_us)
    )
}

/// Render one engine report as Markdown.
pub fn markdown(r: &EngineReport) -> String {
    let mut s = String::new();
    let verdict = if r.pass { "PASS" } else { "FAIL" };
    let _ = writeln!(s, "# bench {} / {}: {verdict}\n", r.tier, r.engine);
    let _ = writeln!(
        s,
        "> All latencies are **{}**. Correctness is the only gate in this phase.\n",
        crate::NON_GATING_LABEL
    );
    let _ = writeln!(
        s,
        "- Generated (UTC): {}\n- Query set: `{}`\n- Truth: `{}`\n- Repetitions: {}; default k: {}",
        r.generated_at, r.query_set, r.truth_source, r.reps, r.k
    );
    for n in &r.truth_notes {
        let _ = writeln!(s, "- Truth note: {n}");
    }
    let _ = writeln!(
        s,
        "- False negatives: **{}**\n- Errors: **{}** (adapter/engine errors; their truth is not \
         counted as false negatives)\n",
        r.false_negatives(),
        r.errors()
    );
    if let Some(e) = &r.index_error {
        let _ = writeln!(s, "## Index error\n\n```text\n{e}\n```\n");
    }
    if let Some(ix) = &r.index {
        let _ = writeln!(
            s,
            "## Index\n\n| elapsed s ({}) | repos | refs | occurrences | indexed | unique blobs | content bytes | index bytes |\n|---|---|---|---|---|---|---|---|\n| {:.3} | {} | {} | {} | {} | {} | {} | {} |\n",
            crate::NON_GATING_LABEL,
            ix.elapsed.as_secs_f64(),
            ix.repos,
            ix.refs,
            ix.occurrences,
            ix.indexed_occurrences,
            ix.unique_blobs,
            ix.content_bytes,
            ix.index_bytes
        );
    }
    if !r.classes.is_empty() {
        let _ = writeln!(
            s,
            "## Per class\n\nLatency columns are milliseconds, {}.\n\n\
             | class | exh pass | exh err | exh FN | exh p50 | exh p99 | top-k pass | top-k err | top-k FN | top-k p50 | top-k p99 |\n\
             |---|---|---|---|---|---|---|---|---|---|---|",
            crate::NON_GATING_LABEL
        );
        for (c, cs) in &r.classes {
            let _ = writeln!(
                s,
                "| {} | {} | {} |",
                c.as_str(),
                mode_cells(&cs.exhaustive),
                mode_cells(&cs.topk)
            );
        }
        let _ = writeln!(
            s,
            "| **all** | {} | {} |",
            mode_cells(&r.totals.exhaustive),
            mode_cells(&r.totals.topk)
        );
        let _ = writeln!(
            s,
            "| **oversized** (> {} truth hits; count + digest only) | {} | {} |\n",
            r.max_truth_hits,
            mode_cells(&r.oversized.exhaustive),
            mode_cells(&r.oversized.topk)
        );
    }
    let failures: Vec<(&str, &str, &ModeOutcome)> = r
        .queries
        .iter()
        .flat_map(|q| {
            [("exhaustive", &q.exhaustive), ("top-k", &q.topk)]
                .into_iter()
                .filter_map(move |(m, o)| o.as_ref().map(|o| (q.id.as_str(), m, o)))
        })
        .filter(|(_, _, o)| o.status != Status::Pass)
        .collect();
    if !failures.is_empty() {
        let _ = writeln!(
            s,
            "## Failures ({})\n\n| query | mode | status | FN | extra | detail |\n|---|---|---|---|---|---|",
            failures.len()
        );
        for (id, mode, o) in failures.iter().take(200) {
            let status = match o.status {
                Status::Pass => "pass",
                Status::Fail => "fail",
                Status::Error => "error",
            };
            let detail = o
                .detail
                .as_deref()
                .unwrap_or_default()
                .replace('|', "\\|")
                .replace('\n', " ");
            let _ = writeln!(
                s,
                "| {id} | {mode} | {status} | {} | {} | {detail} |",
                o.false_negatives, o.extra
            );
        }
        let _ = writeln!(s);
        let samples: Vec<_> = failures
            .iter()
            .filter(|(_, _, o)| !o.sample_missing.is_empty())
            .take(20)
            .collect();
        if !samples.is_empty() {
            let _ = writeln!(s, "### Sample false negatives\n");
            for (id, mode, o) in samples {
                for k in &o.sample_missing {
                    let _ = writeln!(
                        s,
                        "- {id} ({mode}): `{}` `{}` `{}`:{}",
                        k.repo, k.ref_name, k.path, k.line_number
                    );
                }
            }
            let _ = writeln!(s);
        }
        let groups: Vec<_> = failures
            .iter()
            .filter(|(_, _, o)| !o.sample_groups_differ.is_empty())
            .take(20)
            .collect();
        if !groups.is_empty() {
            let _ = writeln!(
                s,
                "### Groups differing from oversized truth (counts are lower bounds)\n"
            );
            for (id, mode, o) in groups {
                for g in &o.sample_groups_differ {
                    let _ = writeln!(
                        s,
                        "- {id} ({mode}): `{}` `{}` `{}`",
                        g.repo, g.ref_name, g.path
                    );
                }
            }
            let _ = writeln!(s);
        }
    }
    if !r.known_deviations.is_empty() {
        let _ = writeln!(s, "## Known deviations of `{}`\n", r.engine);
        for d in &r.known_deviations {
            let _ = writeln!(s, "- {d}");
        }
        let _ = writeln!(s);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stamps_utc() {
        assert_eq!(utc_stamp(UNIX_EPOCH), "19700101-000000");
        // 2026-11-27T23:42:54Z
        let t = UNIX_EPOCH + Duration::from_secs(1_795_822_974);
        assert_eq!(utc_stamp(t), "20261127-234254");
        // Leap day 2024-02-29T12:00:00Z
        let t = UNIX_EPOCH + Duration::from_secs(1_709_208_000);
        assert_eq!(utc_stamp(t), "20240229-120000");
    }
}
