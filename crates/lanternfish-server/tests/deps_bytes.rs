//! Concise-text bytes of the `lf_deps_*` tools before and after the
//! line-based rendering (build-facts slice 4), on a real graph. Ignored:
//! it needs graph files.
//!
//! `LF_DEPS_DB_OLD` (a graph without build facts, rendered as the old
//! concise text: the compact JSON of `results`) and `LF_DEPS_DB_NEW` (the
//! same corpus with build facts, rendered by [`deps_text::concise`]).
//! The call set is fixed by the graph alone: the most-depended-on
//! coordinates and the repos with the most edges, per ecosystem, plus the
//! default filters every tool uses. Prints one row per tool.

use std::collections::BTreeMap;
use std::path::Path;

use lanternfish_deps::query::{self, Filters, IMPACT_DEFAULT_SCOPES, Visible, parse_coordinate};
use lanternfish_server::deps_text;
use rusqlite::Connection;
use serde_json::Value;

fn calls(conn: &Connection) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    // Top coordinates per ecosystem by depending repos.
    let mut st = conn
        .prepare(
            "SELECT ecosystem, name FROM (
               SELECT d.ecosystem, d.name, COUNT(DISTINCT s.repo_id) n,
                      ROW_NUMBER() OVER (PARTITION BY d.ecosystem
                                         ORDER BY COUNT(DISTINCT s.repo_id) DESC, d.name) k
                 FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
                WHERE d.lock_only = 0 AND d.ecosystem != 'git-submodule'
                GROUP BY d.ecosystem, d.name)
             WHERE k <= 3 ORDER BY ecosystem, k",
        )
        .unwrap();
    for r in st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
    {
        let (e, n) = r.unwrap();
        out.push(("lf_deps_dependents", format!("{e}:{n}")));
        out.push(("lf_deps_resolve", format!("{e}:{n}")));
    }
    // Repos with the most edges, and the median one.
    let repos: Vec<String> = conn
        .prepare(
            "SELECT s.repo_id FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
              GROUP BY s.repo_id ORDER BY COUNT(*) DESC, s.repo_id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut pick: Vec<String> = repos.iter().take(8).cloned().collect();
    for q in [2, 3, 4] {
        if let Some(r) = repos.get(repos.len() * q / 6) {
            pick.push(r.clone());
        }
    }
    for r in pick {
        out.push(("lf_deps_dependencies", r.clone()));
        out.push(("lf_deps_publishes", r.clone()));
        out.push(("lf_deps_impact", r));
    }
    out
}

fn run(conn: &Connection, tool: &str, arg: &str) -> Option<Value> {
    let f = Filters::default();
    let vis = Visible::All;
    let v = match tool {
        "lf_deps_dependents" => {
            let c = parse_coordinate(arg).ok()?;
            serde_json::to_value(query::dependents(conn, &c, None, &f, &vis).ok()?)
        }
        "lf_deps_resolve" => {
            let c = parse_coordinate(arg).ok()?;
            serde_json::to_value(query::resolve(conn, &c, &vis).ok()?)
        }
        "lf_deps_dependencies" => {
            serde_json::to_value(query::dependencies(conn, arg, &f, &vis).ok()?)
        }
        "lf_deps_publishes" => serde_json::to_value(query::publishes(conn, arg, &f, &vis).ok()?),
        "lf_deps_impact" => serde_json::to_value(
            query::impact(conn, arg, &IMPACT_DEFAULT_SCOPES, 8, &f, &vis).ok()?,
        ),
        _ => return None,
    };
    v.ok()
}

#[test]
#[ignore = "needs LF_DEPS_DB_OLD and LF_DEPS_DB_NEW"]
fn concise_bytes_before_and_after() {
    let old = std::env::var("LF_DEPS_DB_OLD").expect("LF_DEPS_DB_OLD");
    let new = std::env::var("LF_DEPS_DB_NEW").expect("LF_DEPS_DB_NEW");
    let o = lanternfish_deps::store::open_read_only(Path::new(&old)).unwrap();
    let n = lanternfish_deps::store::open_read_only(Path::new(&new)).unwrap();
    let set = calls(&o);
    let mut by: BTreeMap<&str, (usize, usize, usize, usize)> = BTreeMap::new();
    let cap = lanternfish_server::deps::MAX_RESULT_BYTES;
    let ccap = lanternfish_server::deps::MAX_CONCISE_BYTES;
    let scap = lanternfish_server::deps::MAX_STRUCTURED_BYTES;
    let (mut capped_old, mut capped_new) = (0, 0);
    for (tool, arg) in &set {
        let (Some(a), Some(b)) = (run(&o, tool, arg), run(&n, tool, arg)) else {
            continue;
        };
        let before = serde_json::to_string(&a).unwrap().len();
        let after_json = serde_json::to_string(&b).unwrap().len();
        let after = deps_text::concise(tool, &b).len();
        capped_old += usize::from(before > cap);
        capped_new += usize::from(after > ccap || after_json > scap);
        let e = by.entry(tool).or_default();
        e.0 += 1;
        e.1 += before;
        e.2 += after_json;
        e.3 += after;
    }
    println!(
        "| tool | calls | old concise (JSON) | new JSON (with resolved) | new concise | new/old |"
    );
    println!("|---|---|---|---|---|---|");
    let mut tot = (0, 0, 0, 0);
    for (t, (c, b, j, a)) in &by {
        println!(
            "| {t} | {c} | {b} | {j} | {a} | {:.0}% |",
            100.0 * *a as f64 / (*b).max(1) as f64
        );
        tot = (tot.0 + c, tot.1 + b, tot.2 + j, tot.3 + a);
    }
    println!(
        "| all | {} | {} | {} | {} | {:.0}% |",
        tot.0,
        tot.1,
        tot.2,
        tot.3,
        100.0 * tot.3 as f64 / tot.1.max(1) as f64
    );
    println!(
        "calls cut by the cap: old {capped_old} (JSON over {cap}), new {capped_new} \
         (concise over {ccap} or JSON over {scap})"
    );
}
