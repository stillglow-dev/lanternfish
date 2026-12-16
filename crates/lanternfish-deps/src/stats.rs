//! The build report (`stats.md`), computed from a graph database.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::Connection;

fn pct(n: i64, d: i64) -> String {
    if d == 0 {
        "-".into()
    } else {
        format!("{:.1}%", 100.0 * n as f64 / d as f64)
    }
}

fn rows<T, F>(conn: &Connection, sql: &str, f: F) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut st = conn.prepare(sql)?;
    let out = st.query_map([], f)?.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(out)
}

fn one(conn: &Connection, sql: &str) -> Result<i64> {
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

const KINDS: [&str; 5] = [
    "internal-resolved",
    "cross-repo",
    "external",
    "ambiguous",
    "unresolved",
];

/// Render the report.
pub fn markdown(conn: &Connection) -> Result<String> {
    let mut md = String::new();
    let meta: BTreeMap<String, String> = rows(conn, "SELECT key, value FROM meta", |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .into_iter()
    .collect();
    let repos = one(conn, "SELECT COUNT(*) FROM repo")?;
    let snaps = one(conn, "SELECT COUNT(*) FROM snapshot")?;
    writeln!(md, "# Dependency graph stats\n")?;
    for k in ["manifest", "tier", "built_at", "scope"] {
        if let Some(v) = meta.get(k) {
            writeln!(md, "- {k}: `{v}`")?;
        }
    }
    writeln!(
        md,
        "- repos: {repos}; snapshots (default branch): {snaps}; schema {}",
        meta.get("schema_version").map_or("?", String::as_str)
    )?;
    if let Some(f) = meta.get("files_read") {
        writeln!(md, "- files read per parser group: `{f}`")?;
    }
    writeln!(
        md,
        "- static only: no build tool, package manager or script was run; every fact cites `repo@ref:path#Lline`.\n"
    )?;

    // Per ecosystem.
    writeln!(
        md,
        "## Modules, publications and dependencies per ecosystem\n"
    )?;
    writeln!(
        md,
        "Edges = distinct (module, coordinate) pairs, excluding transitive pins. Rows = raw facts (a declared and a locked fact of one edge are two rows). Transitive pins = lock-only rows: lockfile entries, Go `// indirect` requirements and the transitive pins of compiled requirements files with no direct row for the same (module, coordinate).\n"
    )?;
    writeln!(
        md,
        "| ecosystem | repos | modules (primary / other) | publications (indexed / suppressed) | dependency rows | edges | transitive pins (lock-only rows) |"
    )?;
    writeln!(md, "|---|---:|---:|---:|---:|---:|---:|")?;
    let eco_rows = rows(
        conn,
        "SELECT e.ecosystem,
          (SELECT COUNT(DISTINCT s.repo_id) FROM module m JOIN snapshot s ON s.id = m.snapshot_id WHERE m.ecosystem = e.ecosystem),
          (SELECT COUNT(*) FROM module m WHERE m.ecosystem = e.ecosystem AND m.role = 'primary'),
          (SELECT COUNT(*) FROM module m WHERE m.ecosystem = e.ecosystem AND m.role <> 'primary'),
          (SELECT COUNT(*) FROM publication p WHERE p.ecosystem = e.ecosystem AND p.indexed = 1),
          (SELECT COUNT(*) FROM publication p WHERE p.ecosystem = e.ecosystem AND p.indexed = 0),
          (SELECT COUNT(*) FROM dependency d WHERE d.ecosystem = e.ecosystem),
          (SELECT COUNT(*) FROM (SELECT DISTINCT d.module_id, d.name FROM dependency d WHERE d.ecosystem = e.ecosystem AND d.lock_only = 0)),
          (SELECT COUNT(*) FROM dependency d WHERE d.ecosystem = e.ecosystem AND d.lock_only = 1)
         FROM (SELECT ecosystem FROM module UNION SELECT ecosystem FROM dependency) e ORDER BY 1",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                [
                    r.get::<_, i64>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ],
            ))
        },
    )?;
    let mut tot = [0i64; 8];
    for (e, v) in &eco_rows {
        for (t, x) in tot.iter_mut().zip(v) {
            *t += x;
        }
        writeln!(
            md,
            "| {e} | {} | {} ({} / {}) | {} ({} / {}) | {} | {} | {} |",
            v[0],
            v[1] + v[2],
            v[1],
            v[2],
            v[3] + v[4],
            v[3],
            v[4],
            v[5],
            v[6],
            v[7]
        )?;
    }
    writeln!(
        md,
        "| **total** | | {} ({} / {}) | {} ({} / {}) | {} | {} | {} |\n",
        tot[1] + tot[2],
        tot[1],
        tot[2],
        tot[3] + tot[4],
        tot[3],
        tot[4],
        tot[5],
        tot[6],
        tot[7]
    )?;

    // Roles.
    let roles = rows(
        conn,
        "SELECT role, COUNT(*), (SELECT COUNT(*) FROM publication p JOIN module m2 ON m2.id = p.module_id WHERE m2.role = m.role)
           FROM module m GROUP BY role ORDER BY 2 DESC",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    )?;
    writeln!(
        md,
        "Module roles (only `primary` publications enter the resolution index; the others are kept, queryable, and never a source):\n"
    )?;
    for (role, n, p) in roles {
        writeln!(md, "- {role}: {n} modules, {p} publications emitted")?;
    }
    writeln!(md)?;

    // Resolution rates.
    writeln!(md, "## Resolution\n")?;
    let mut by: BTreeMap<String, BTreeMap<String, (i64, i64)>> = BTreeMap::new();
    for (eco, kind, rows_n, edges_n) in rows(
        conn,
        "SELECT ecosystem, res_kind, COUNT(*),
                COUNT(DISTINCT CASE WHEN lock_only = 0 THEN module_id || ' ' || name END)
           FROM dependency GROUP BY ecosystem, res_kind",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        },
    )? {
        by.entry(eco).or_default().insert(kind, (rows_n, edges_n));
    }
    writeln!(
        md,
        "`internal-resolved` = the source is another module of the **same repo** (path / workspace / reactor / same-snapshot publication); `cross-repo` = the source is **another T0 repo**. Their sum, `in-corpus`, is the task's \"internal\" rate: some T0 repo/module publishes the coordinate. `external` = nothing in T0 publishes it; `unresolved` = the coordinate itself could not be determined.\n"
    )?;
    let mut header = "| ecosystem | basis | in-corpus |".to_string();
    for k in KINDS {
        write!(header, " {k} |")?;
    }
    writeln!(md, "{header}")?;
    writeln!(md, "|---|---|---:|{}", "---:|".repeat(KINDS.len()))?;
    let mut all: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for (eco, m) in &by {
        let rt: i64 = m.values().map(|x| x.0).sum();
        let et: i64 = m.values().map(|x| x.1).sum();
        let inc = |k: usize| {
            ["internal-resolved", "cross-repo"]
                .iter()
                .map(|x| m.get(*x).map_or(0, |v| if k == 0 { v.0 } else { v.1 }))
                .sum::<i64>()
        };
        let mut line_r = format!("| {eco} | rows ({rt}) | {} ({}) |", inc(0), pct(inc(0), rt));
        let mut line_e = format!(
            "| {eco} | edges ({et}) | {} ({}) |",
            inc(1),
            pct(inc(1), et)
        );
        for k in KINDS {
            let (r, e) = m.get(k).copied().unwrap_or((0, 0));
            let a = all.entry(k).or_default();
            a.0 += r;
            a.1 += e;
            write!(line_r, " {r} ({}) |", pct(r, rt))?;
            write!(line_e, " {e} ({}) |", pct(e, et))?;
        }
        writeln!(md, "{line_e}\n{line_r}")?;
    }
    let rt: i64 = all.values().map(|x| x.0).sum();
    let et: i64 = all.values().map(|x| x.1).sum();
    let inc = |k: usize| {
        ["internal-resolved", "cross-repo"]
            .iter()
            .map(|x| all.get(*x).map_or(0, |v| if k == 0 { v.0 } else { v.1 }))
            .sum::<i64>()
    };
    let mut line_r = format!(
        "| **all** | rows ({rt}) | **{} ({})** |",
        inc(0),
        pct(inc(0), rt)
    );
    let mut line_e = format!(
        "| **all** | edges ({et}) | **{} ({})** |",
        inc(1),
        pct(inc(1), et)
    );
    for k in KINDS {
        let (r, e) = all.get(k).copied().unwrap_or((0, 0));
        write!(line_r, " **{r} ({})** |", pct(r, rt))?;
        write!(line_e, " **{e} ({})** |", pct(e, et))?;
    }
    writeln!(md, "{line_e}\n{line_r}\n")?;
    let pending = one(
        conn,
        "SELECT COUNT(*) FROM dependency WHERE res_kind = 'pending'",
    )?;
    writeln!(md, "- rows still pending after phase 2: {pending}")?;
    for (via, n) in rows(
        conn,
        "SELECT res_via || ' -> ' || res_kind, COUNT(*) FROM dependency GROUP BY 1 ORDER BY 2 DESC",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )? {
        writeln!(md, "- decided by {via}: {n} rows")?;
    }
    let xr = one(
        conn,
        "SELECT COUNT(DISTINCT s.repo_id || ' ' || d.res_repo_id) FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
          JOIN module m ON m.id = d.module_id WHERE d.res_kind = 'cross-repo' AND d.lock_only = 0 AND m.role = 'primary'",
    )?;
    writeln!(
        md,
        "- distinct repo -> repo cross-repo pairs (primary modules, non-transitive, any scope): {xr}\n"
    )?;

    // Compat.
    writeln!(
        md,
        "Version compatibility of cross-repo rows (declared constraint or lock vs the publisher's version at its branch HEAD):\n"
    )?;
    for (c, n) in rows(
        conn,
        "SELECT compat, COUNT(*) FROM dependency WHERE res_kind = 'cross-repo' GROUP BY compat ORDER BY 2 DESC",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )? {
        writeln!(md, "- {c}: {n}")?;
    }
    writeln!(
        md,
        "\n`outside` is normal for a HEAD snapshot (the publisher is already on the next -SNAPSHOT or major); it is a planning note, not an error. Go publications carry no version, so Go is always `unknown`.\n"
    )?;

    // Scopes.
    writeln!(md, "## Scopes\n")?;
    writeln!(
        md,
        "`impact` follows {} by default; the other scopes are opt-in (`--include-test` adds test, dev and import; `--include-build-plugin`, `--include-other`, or `--scopes`). `other` = a Gradle configuration defined in build code, never assumed to be compile; `build-plugin` = Maven plugins and their dependencies, Gradle code-quality tool configurations.\n",
        crate::query::IMPACT_DEFAULT_SCOPES
            .iter()
            .map(|s| format!("`{}`", crate::store::kebab(s)))
            .collect::<Vec<_>>()
            .join(", ")
    )?;
    writeln!(
        md,
        "| scope | rows | cross-repo rows | followed by default |"
    )?;
    writeln!(md, "|---|---:|---:|---|")?;
    let defaults: Vec<String> = crate::query::IMPACT_DEFAULT_SCOPES
        .iter()
        .map(crate::store::kebab)
        .collect();
    let mut by_scope = rows(
        conn,
        "SELECT scope, COUNT(*), SUM(res_kind = 'cross-repo') FROM dependency GROUP BY scope",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )?;
    by_scope.sort_by_key(|(s, _, _)| crate::query::scope_rank(s));
    for (sc, n, x) in by_scope {
        let follow = if defaults.contains(&sc) { "yes" } else { "no" };
        writeln!(md, "| {sc} | {n} | {x} | {follow} |")?;
    }
    writeln!(md)?;

    // Unresolved reasons.
    writeln!(md, "## Top unresolved reasons\n")?;
    let unresolved = one(
        conn,
        "SELECT COUNT(*) FROM dependency WHERE res_kind = 'unresolved'",
    )?;
    writeln!(
        md,
        "{unresolved} unresolved rows (the coordinate itself could not be determined statically). Grouped by reason class:\n"
    )?;
    let mut classes: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for (reason, n, repo) in rows(
        conn,
        "SELECT d.res_reason, COUNT(*), MIN(s.repo_id) FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
          WHERE d.res_kind = 'unresolved' GROUP BY d.res_reason",
        |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
    )? {
        let class = reason
            .replace('`', "")
            .split(": ").next().unwrap_or_default().split('(')
            .next()
            .unwrap_or(&reason)
            .trim()
            .to_string();
        let e = classes.entry(class).or_insert((0, String::new()));
        e.0 += n;
        if e.1.is_empty() {
            e.1 = format!("{reason} ({repo})");
        }
    }
    let mut classes: Vec<_> = classes.into_iter().collect();
    classes.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    writeln!(md, "| class | rows | example |\n|---|---:|---|")?;
    for (c, (n, ex)) in classes.iter().take(15) {
        writeln!(md, "| {c} | {n} | {} |", ex.replace('|', "\\|"))?;
    }
    writeln!(md, "\nMost frequent exact reasons:\n")?;
    for (reason, n) in rows(
        conn,
        "SELECT res_reason, COUNT(*) FROM dependency WHERE res_kind = 'unresolved'
          GROUP BY res_reason ORDER BY 2 DESC, 1 LIMIT 10",
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, i64>(1)?,
            ))
        },
    )? {
        writeln!(md, "- {n} x `{reason}`")?;
    }
    let unparsed = one(
        conn,
        "SELECT COUNT(*) FROM dependency WHERE constraint_parsed = 0 AND res_kind <> 'unresolved'",
    )?;
    writeln!(
        md,
        "\nSeparately, {unparsed} resolved rows keep a version constraint that did not parse (computed `${{...}}` / dist-tags / `workspace:` / `catalog:` / git refs): the edge is known, the version is not.\n"
    )?;

    // Most depended-on.
    writeln!(md, "## 10 most-depended-on in-corpus packages\n")?;
    writeln!(
        md,
        "Counted over primary modules, non-transitive facts, any scope; `repos` = distinct other repos, `modules` = distinct depending modules.\n"
    )?;
    writeln!(
        md,
        "| # | coordinate | source repo | dependent repos | dependent modules | runtime-scope repos |\n|---:|---|---|---:|---:|---:|"
    )?;
    for (i, (coord, src, nr, nm, rr)) in rows(
        conn,
        "SELECT d.ecosystem || ':' || d.name, d.res_repo_id, COUNT(DISTINCT s.repo_id), COUNT(DISTINCT d.module_id),
                COUNT(DISTINCT CASE WHEN d.scope IN ('compile','runtime','provided','peer') THEN s.repo_id END)
           FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id JOIN module m ON m.id = d.module_id
          WHERE d.res_kind = 'cross-repo' AND d.lock_only = 0 AND m.role = 'primary'
          GROUP BY 1, 2 ORDER BY 3 DESC, 4 DESC, 1 LIMIT 10",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
    )?
    .into_iter()
    .enumerate()
    {
        writeln!(md, "| {} | `{coord}` | {src} | {nr} | {nm} | {rr} |", i + 1)?;
    }
    writeln!(
        md,
        "\nMost-depended-on source repos (distinct dependent repos over all their coordinates):\n"
    )?;
    for (src, n) in rows(
        conn,
        "SELECT d.res_repo_id, COUNT(DISTINCT s.repo_id) FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
           JOIN module m ON m.id = d.module_id
          WHERE d.res_kind = 'cross-repo' AND d.lock_only = 0 AND m.role = 'primary'
          GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 10",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )? {
        writeln!(md, "- {src}: {n}")?;
    }
    writeln!(md)?;

    // Forks.
    writeln!(md, "## Fork clusters and ambiguity\n")?;
    let clusters = rows(
        conn,
        "SELECT cluster, group_concat(repo_id, ' > ') FROM (SELECT * FROM fork_cluster ORDER BY cluster, rank) GROUP BY cluster",
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?;
    writeln!(
        md,
        "Clusters are repos that share history (forks, mirrors, subtrees): they pin a common commit in the manifest, or their default branches share a first-parent root commit (read from the bare mirrors). The presumed upstream is listed first, by the fork-rank rule: (1) the oldest tag in the mirror, (2) the newest release tag among the pinned refs, (3) the most tags in the mirror, (4) the smallest repo id. Found {}:\n",
        clusters.len()
    )?;
    for (_, members) in &clusters {
        writeln!(md, "- {members} (upstream first)")?;
    }
    let multi = rows(
        conn,
        "SELECT p.ecosystem || ':' || p.name, group_concat(DISTINCT s.repo_id) FROM publication p
           JOIN snapshot s ON s.id = p.snapshot_id WHERE p.indexed = 1
          GROUP BY p.ecosystem, p.name HAVING COUNT(DISTINCT s.repo_id) > 1 ORDER BY 1",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )?;
    let amb_rows = one(
        conn,
        "SELECT COUNT(*) FROM dependency WHERE res_kind = 'ambiguous'",
    )?;
    writeln!(
        md,
        "\n- coordinates published by more than one repo: {}{}",
        multi.len(),
        if multi.is_empty() { "" } else { ":" }
    )?;
    for (c, r) in multi.iter().take(20) {
        writeln!(md, "  - `{c}`: {r}")?;
    }
    writeln!(md, "- ambiguous dependency rows: {amb_rows}")?;
    writeln!(
        md,
        "- rule: an ambiguous row keeps every candidate in `dep_candidate`, ranked non-fork upstream first, then exact before inferred publication, then repo id. `impact` follows every candidate and marks the path `via_ambiguous`; `resolve` lists the candidates and the fork cluster."
    )?;
    let vendored_pubs = one(conn, "SELECT COUNT(*) FROM publication WHERE indexed = 0")?;
    writeln!(
        md,
        "- publications suppressed because their module is not primary (vendored / fixture / example / build-logic copies): {vendored_pubs}\n"
    )?;

    // Diagnostics.
    writeln!(md, "## Diagnostics\n")?;
    for (sev, code, n) in rows(
        conn,
        "SELECT severity, code, COUNT(*) FROM diagnostic GROUP BY 1, 2 ORDER BY 3 DESC",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )? {
        writeln!(md, "- {sev} {code}: {n}")?;
    }
    Ok(md)
}
