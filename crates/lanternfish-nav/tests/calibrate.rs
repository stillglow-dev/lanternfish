//! Budget calibration (not a gate; `--ignored`). Walks the directories in
//! `LANTERNFISH_NAV_CALIBRATE_DIRS` (colon-separated), parses up to
//! `LANTERNFISH_NAV_CALIBRATE_MAX` files per grammar (default 3000, in path
//! order) with no budgets, and prints per grammar the distribution of
//! parse callbacks, nodes and query callbacks per KiB, plus the worst-case
//! ratio to the default budgets. The figures in the design's "As built"
//! notes come from this test (dev-machine numbers, non-gating).

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Instant;

use lanternfish_nav::queries::{def_query, language};
use lanternfish_nav::{Grammar, NavLimits, grammar_of};
use tree_sitter::{ParseOptions, Parser, QueryCursor, QueryCursorOptions, StreamingIterator};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&e.path(), out);
        } else if ft.is_file() {
            out.push(e.path());
        }
    }
}

#[derive(Default)]
struct Acc {
    files: u64,
    bytes: u64,
    secs: f64,
    // (ratio to the default budget, path) worst cases
    worst_parse: (f64, String),
    worst_nodes: (f64, String),
    worst_query: (f64, String),
    worst_scan: (f64, String),
    cb_per_kib: Vec<f64>,
    nodes_per_kib: Vec<f64>,
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p) as usize]
}

#[test]
#[ignore = "calibration tool, run by hand"]
fn calibrate_budgets() {
    let dirs = std::env::var("LANTERNFISH_NAV_CALIBRATE_DIRS").unwrap_or_default();
    let max: u64 = std::env::var("LANTERNFISH_NAV_CALIBRATE_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let limits = NavLimits::default();
    let mut files = Vec::new();
    for d in dirs.split(':').filter(|d| !d.is_empty()) {
        walk(Path::new(d), &mut files);
    }
    let mut acc: BTreeMap<Grammar, Acc> = BTreeMap::new();
    let mut parser = Parser::new();
    for f in files {
        let Some(g) = grammar_of(&f.to_string_lossy()) else {
            continue;
        };
        let a = acc.entry(g).or_default();
        if a.files >= max {
            continue;
        }
        let Ok(content) = std::fs::read(&f) else {
            continue;
        };
        if content.is_empty() || lanternfish_nav::limits::prescan(g, &content, &limits).is_some() {
            continue;
        }
        let t = Instant::now();
        parser.set_language(&language(g)).unwrap();
        let mut cbs = 0u64;
        let mut cb = |_: &tree_sitter::ParseState| {
            cbs += 1;
            ControlFlow::<()>::Continue(())
        };
        let len = content.len();
        let Some(tree) = parser.parse_with_options(
            &mut |i, _| if i < len { &content[i..] } else { &[][..] },
            None,
            Some(ParseOptions::new().progress_callback(&mut cb)),
        ) else {
            continue;
        };
        let nodes = tree.root_node().descendant_count() as u64;
        let scan = lanternfish_nav::extract::sibling_scan_cost(tree.root_node(), u64::MAX);
        let dq = def_query(g).unwrap();
        let mut qcbs = 0u64;
        let mut qcb = |_: &tree_sitter::QueryCursorState| {
            qcbs += 1;
            ControlFlow::<()>::Continue(())
        };
        let mut cursor = QueryCursor::new();
        let mut m = cursor.matches_with_options(
            &dq.query,
            tree.root_node(),
            &content[..],
            QueryCursorOptions::new().progress_callback(&mut qcb),
        );
        while m.next().is_some() {}
        drop(m);
        a.secs += t.elapsed().as_secs_f64();
        a.files += 1;
        a.bytes += len as u64;
        let kib = len as f64 / 1024.0;
        a.cb_per_kib.push(cbs as f64 / kib);
        a.nodes_per_kib.push(nodes as f64 / kib);
        let name = f.to_string_lossy().to_string();
        for (ratio, worst) in [
            (
                cbs as f64 / limits.parse_budget(len) as f64,
                &mut a.worst_parse,
            ),
            (
                nodes as f64 / limits.node_budget(len) as f64,
                &mut a.worst_nodes,
            ),
            (
                qcbs as f64 / limits.query_budget(len) as f64,
                &mut a.worst_query,
            ),
            (
                scan as f64 / limits.scan_budget(len) as f64,
                &mut a.worst_scan,
            ),
        ] {
            if ratio > worst.0 {
                *worst = (ratio, name.clone());
            }
        }
    }
    println!("{}", lanternfish_core_label());
    for (g, a) in &mut acc {
        println!(
            "{g:10} files {:5} MiB {:7.2} MB/s(debug) {:6.2} | cb/KiB p50 {:6.1} p99 {:6.1} | nodes/KiB p50 {:6.1} p99 {:6.1} | worst/budget parse {:.3} nodes {:.3} query {:.3} scan {:.3}",
            a.files,
            a.bytes as f64 / (1 << 20) as f64,
            a.bytes as f64 / 1e6 / a.secs.max(1e-9),
            pct(&mut a.cb_per_kib, 0.5),
            pct(&mut a.cb_per_kib, 0.99),
            pct(&mut a.nodes_per_kib, 0.5),
            pct(&mut a.nodes_per_kib, 0.99),
            a.worst_parse.0,
            a.worst_nodes.0,
            a.worst_query.0,
            a.worst_scan.0,
        );
        println!("    worst parse {}", a.worst_parse.1);
        println!("    worst nodes {}", a.worst_nodes.1);
        println!("    worst query {}", a.worst_query.1);
        println!("    worst scan  {}", a.worst_scan.1);
    }
}

fn lanternfish_core_label() -> &'static str {
    "timings: non-gating (macOS dev box)"
}
