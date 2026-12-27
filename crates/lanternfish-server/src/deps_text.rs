//! Concise text of the `lf_deps_*` tools: one line per result row, the
//! fields an agent acts on, defaults left out.
//!
//! The rows are exactly the structured `results` rows (never fewer, never
//! reordered); only fields are trimmed. What a line leaves out is either
//! implied by what it shows (a `confirmed` edge's `transitive_compile`
//! exposure, a `satisfies` compat) or detail the structured content and
//! `response_format: "detailed"` carry (chains, ambiguous candidates,
//! diagnostic messages beyond the sample). Built from the post-ACL
//! structured results only, so it can say nothing they do not.
//!
//! A row stays one line whatever its values hold: every line goes through
//! [`crate::meta::one_line`].

use serde_json::Value;

use crate::meta::starts::*;
use crate::meta::{join_lines, leading_name};

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

/// A branch without `refs/heads/`, as cites print it.
fn short_ref(r: &str) -> &str {
    r.strip_prefix("refs/heads/").unwrap_or(r)
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn strs(v: &Value) -> Vec<&str> {
    rows(v).iter().filter_map(Value::as_str).collect()
}

/// `a=1 b=2` over the non-zero counts of an object.
fn counts(v: &Value) -> String {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, x)| x.as_u64().filter(|c| *c > 0).map(|c| format!("{k} {c}")))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn hidden(v: &Value) -> String {
    let c = counts(v);
    if c.is_empty() {
        String::new()
    } else {
        format!("; not shown by default: {c}")
    }
}

/// `value kind [source] (reason) @cite` of a resolved / selected value.
fn value(v: &Value) -> String {
    let mut out = match v.get("value").and_then(Value::as_str) {
        Some(x) => x.to_string(),
        None => "?".into(),
    };
    let kind = s(v, "kind");
    if kind != "exact" {
        out.push(' ');
        out.push_str(kind);
    }
    let src = s(v, "source");
    if !src.is_empty() && src != "declared" {
        out.push_str(&format!(" via {src}"));
    }
    if let Some(r) = v.get("reason").and_then(Value::as_str) {
        out.push_str(&format!(" ({r})"));
    }
    let notes = strs(&v["notes"]);
    if !notes.is_empty() {
        out.push_str(&format!(" [{}]", notes.join("; ")));
    }
    out
}

/// Where a dependency is from that no file writes: ` via sdk`.
fn of_sdk(v: &Value) -> String {
    match s(v, "source") {
        src if lanternfish_deps::model::is_of_sdk(src) => format!(" via {src}"),
        _ => String::new(),
    }
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
    v
}

/// The published-form / exposure part of an edge or hop, empty when it says
/// nothing beyond the default (a `confirmed` edge passed on as declared,
/// an unpublished scope, or an unchecked one with unknown exposure).
fn form(v: &Value) -> String {
    let f = s(v, "published_form");
    let e = s(v, "exposure");
    let mut parts = Vec::new();
    match f {
        "" => {}
        "confirmed" => {}
        other => {
            let detail = [s(v, "published_how"), s(v, "published_why")]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            if detail.is_empty() {
                parts.push(format!("published {other}"));
            } else {
                parts.push(format!("published {other} ({detail})"));
            }
        }
    }
    let implied = matches!(
        (f, e),
        ("confirmed", "transitive_compile") | ("", "not_published") | ("unchecked", "unknown")
    ) || e.is_empty();
    if !implied {
        let note = s(v, "exposure_note");
        if note.is_empty() {
            parts.push(format!("exposure {e}"));
        } else {
            parts.push(format!("exposure {e} ({note})"));
        }
    }
    parts.join(" ")
}

fn pin(p: &Value) -> String {
    if p.is_null() {
        return String::new();
    }
    let c = s(p, "commit");
    let mut out = format!("pin {} {}", c.get(..12).unwrap_or(c), s(p, "relation"));
    if let Some(t) = p.get("exact_tag").and_then(Value::as_str) {
        out.push_str(&format!(" {t}"));
    }
    if let Some(t) = p.get("ancestor_tag").and_then(Value::as_str) {
        out.push_str(&format!(" {t}+{}", n(p, "distance")));
    }
    if let Some(t) = p.get("first_containing_tag").and_then(Value::as_str) {
        out.push_str(&format!(" first-containing {t}"));
    }
    let br = strs(&p["containing_branches"]);
    if !br.is_empty() {
        out.push_str(&format!(" on {}", br.join(",")));
        let total = n(p, "containing_branches_total") as usize;
        if total > br.len() {
            out.push_str(&format!(" (+{})", total - br.len()));
        }
    }
    for tp in rows(&p["tag_publications"]) {
        out.push_str(&format!(" = {}", tp.to_string().trim_matches('"')));
    }
    let notes = strs(&p["notes"]);
    if !notes.is_empty() {
        out.push_str(&format!(" [{}]", notes.join("; ")));
    }
    out
}

/// ` (3 use_unknown)`: how many of a count are not certain.
fn open_of(v: &Value, k: &str) -> String {
    match n(v, k) {
        0 => String::new(),
        k => format!(" ({k} use_unknown)"),
    }
}

/// `use_unknown`, or with the scopes when it is not so for each of `all`.
fn use_unknown(v: &Value, all: usize) -> Option<String> {
    let scopes = strs(&v["use_unknown_scopes"]);
    let whole = v["use_unknown"] == Value::Bool(true);
    if whole && (scopes.is_empty() || scopes.len() == all) {
        return Some("use_unknown".into());
    }
    (!scopes.is_empty()).then(|| format!("use_unknown({})", scopes.join(",")))
}

/// One edge (`EdgeOut`). `coord`: print the coordinate (dependencies) or
/// not (dependents, where it is the header).
fn edge(e: &Value, coord: bool) -> String {
    let mut out = Vec::new();
    let cites: Vec<String> = rows(&e["declared"])
        .iter()
        .chain(rows(&e["locked"]))
        .map(|f| s(f, "cite").to_string())
        .collect();
    let cites = dedup(cites);
    match cites.first() {
        Some(c) => out.push(c.clone()),
        None => out.push(format!("{}:{}", s(e, "repo"), s(e, "module"))),
    }
    if cites.len() > 1 {
        out.push(format!("(+{} cites)", cites.len() - 1));
    }
    if coord {
        out.push(s(e, "coordinate").to_string());
    }
    out.push(strs(&e["scopes"]).join(","));
    if s(e, "role") != "primary" {
        out.push(format!("({})", s(e, "role")));
    }
    if e["transitive"] == Value::Bool(true) {
        out.push("transitive".into());
    }
    let decl = dedup(
        rows(&e["declared"])
            .iter()
            .map(|f| format!("{}{}", s(f, "value"), of_sdk(f)))
            .collect(),
    );
    if !decl.is_empty() && s(e, "kind") != "gitlink" {
        out.push(format!("decl {}", decl.join("|")));
    }
    let locked = dedup(
        rows(&e["locked"])
            .iter()
            .map(|f| s(f, "value").to_string())
            .collect(),
    );
    if !locked.is_empty() && s(e, "kind") != "gitlink" {
        out.push(format!("lock {}", locked.join("|")));
    }
    if let Some(r) = e.get("resolved").filter(|r| !r.is_null()) {
        out.push(format!("→ {}", value(r)));
    }
    out.extend(use_unknown(e, strs(&e["scopes"]).len()));
    if e["version_unknown"] == Value::Bool(true) {
        out.push("version_unknown".into());
    }
    let res = &e["resolution"];
    match s(res, "kind") {
        "cross-repo" if !coord => {}
        "internal-resolved" if !coord => {}
        k => {
            let mut r = k.to_string();
            if let Some(repo) = res.get("repo").and_then(Value::as_str) {
                r.push(' ');
                r.push_str(repo);
            }
            let cands: Vec<&str> = rows(&res["candidates"])
                .iter()
                .map(|c| s(c, "repo"))
                .collect();
            if !cands.is_empty() {
                r.push_str(&format!(" [{}]", cands.join(",")));
            }
            if let Some(x) = res.get("reason").and_then(Value::as_str) {
                r.push_str(&format!(" ({x})"));
            }
            out.push(r);
        }
    }
    if s(e, "compat") == "outside" {
        let note = s(e, "compat_note");
        out.push(if note.is_empty() {
            "compat outside".into()
        } else {
            format!("compat outside ({note})")
        });
    }
    let f = form(e);
    if !f.is_empty() {
        out.push(f);
    }
    let p = pin(&e["pin"]);
    if !p.is_empty() {
        out.push(p);
    }
    out.retain(|x| !x.is_empty());
    out.join(" ")
}

fn dependents(r: &Value, out: &mut Vec<String>) {
    let p = &r["publisher"];
    let pubs: Vec<String> = rows(&p["candidates"])
        .iter()
        .map(|c| {
            let v = c
                .get("version")
                .and_then(Value::as_str)
                .map(|v| format!(" {v}"))
                .unwrap_or_default();
            format!("{}{v}", s(c, "repo"))
        })
        .collect();
    let range = r
        .get("version_range")
        .and_then(Value::as_str)
        .map(|x| format!(" range {x}"))
        .unwrap_or_default();
    out.push(format!(
        "{}{range}: publisher {} {}; {} edges{} in {} repos{}{}",
        s(r, "coordinate"),
        s(p, "status"),
        pubs.join(", "),
        n(r, "total"),
        open_of(r, "total_use_unknown"),
        n(r, "total_repos"),
        open_of(r, "total_repos_use_unknown"),
        compared(r, "edges") + &hidden(&r["hidden"])
    ));
    for e in rows(&r["results"]) {
        out.push(edge(e, false));
    }
}

/// How many `what` are only an earlier release that a package is compared with.
fn compared(r: &Value, what: &str) -> String {
    match n(r, "total_baselines") {
        0 => String::new(),
        k => format!("; {k} {what} sdk-baseline, not counted"),
    }
}

fn dependencies(r: &Value, out: &mut Vec<String>) {
    out.push(format!(
        "{}: {} edges{} ({}){}",
        s(r, "repo"),
        n(r, "total"),
        open_of(r, "total_use_unknown"),
        counts(&r["by_kind"]),
        hidden(&r["hidden"])
    ));
    for e in rows(&r["results"]) {
        out.push(edge(e, true));
    }
    let d = &r["diagnostics"];
    let by = counts(&d["by_code"]);
    if !by.is_empty() {
        out.push(format!("{AT_DIAGNOSTICS}{by}"));
        for x in rows(&d["sample"]) {
            out.push(format!(
                "{AT_ROW}{} {} {}: {}",
                s(x, "severity"),
                s(x, "code"),
                s(x, "cite"),
                s(x, "message")
            ));
        }
    }
}

fn publishes(r: &Value, out: &mut Vec<String>) {
    out.push(format!(
        "{}: {} publications, {} non-publishing modules",
        s(r, "repo"),
        n(r, "total"),
        n(r, "non_publishing_total")
    ));
    for p in rows(&r["results"]) {
        let v = p
            .get("version")
            .and_then(Value::as_str)
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        out.push(format!(
            "{}{v} {} ({}){} dependents {}{}",
            s(p, "coordinate"),
            s(p, "cite"),
            s(p, "confidence"),
            match p["publish_unknown"] == Value::Bool(true) {
                true => " publish_unknown",
                false => "",
            },
            n(p, "dependent_repos"),
            open_of(p, "dependent_repos_use_unknown")
        ));
    }
    for m in rows(&r["non_publishing"]) {
        out.push(format!(
            "{AT_NO_PUBLICATION}{} {} ({}) {}",
            s(m, "cite"),
            s(m, "ecosystem"),
            s(m, "role"),
            s(m, "reason")
        ));
    }
}

fn resolve(r: &Value, out: &mut Vec<String>) {
    out.push(format!(
        "{}: {} (match {} {}); dependent repos {}{}",
        s(r, "coordinate"),
        s(r, "status"),
        s(r, "match"),
        s(r, "matched"),
        n(r, "dependent_repos"),
        open_of(r, "dependent_repos_use_unknown")
    ));
    for c in rows(&r["candidates"]) {
        let v = c
            .get("version")
            .and_then(Value::as_str)
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        let fork = if c["is_fork"] == Value::Bool(true) {
            " fork"
        } else {
            ""
        };
        out.push(format!(
            "{}{v} {} ({}{fork})",
            s(c, "repo"),
            c.get("cite")
                .and_then(Value::as_str)
                .unwrap_or(s(c, "manifest_path")),
            s(c, "confidence")
        ));
    }
    for cl in rows(&r["fork_clusters"]) {
        out.push(format!("{AT_FORK_CLUSTER}{}", strs(cl).join(", ")));
    }
    for c in rows(&r["non_source_copies"]) {
        out.push(format!("{AT_COPY}{} ({})", s(c, "cite"), s(c, "role")));
    }
}

fn hop(h: &Value) -> String {
    let mut out = vec![
        format!("{} → {}", s(h, "from"), s(h, "to")),
        s(h, "coordinate").to_string(),
        format!("{}{}", s(h, "scope"), of_sdk(h)),
        s(h, "cite").to_string(),
    ];
    out.extend(use_unknown(h, 1));
    if let Some(r) = h.get("resolved").filter(|r| !r.is_null()) {
        out.push(format!("→ {}", value(r)));
    }
    let f = form(h);
    if !f.is_empty() {
        out.push(f);
    }
    if let Some(l) = h.get("link").and_then(Value::as_str) {
        let mut x = format!("link {l}");
        if let Some(lf) = h.get("link_form").and_then(Value::as_str)
            && lf != "confirmed"
        {
            x.push_str(&format!(" {lf}"));
        }
        if let Some(le) = h.get("link_exposure").and_then(Value::as_str) {
            x.push_str(&format!(" exposure {le}"));
        }
        out.push(x);
    }
    out.join(" ")
}

fn impact(r: &Value, out: &mut Vec<String>) {
    let cyc = strs(&r["cycles_through"]);
    out.push(format!(
        "{}: {} dependents{} (scopes {}; max_depth {}{}){}",
        s(r, "repo"),
        n(r, "total"),
        open_of(r, "total_use_unknown"),
        strs(&r["scopes"]).join(","),
        n(r, "max_depth"),
        if r["depth_capped"] == Value::Bool(true) {
            ", depth capped"
        } else {
            ""
        },
        if cyc.is_empty() {
            String::new()
        } else {
            format!("; cycles through {}", cyc.join(","))
        } + &compared(r, "repos")
    ));
    for x in rows(&r["results"]) {
        let amb = if x["via_ambiguous"] == Value::Bool(true) {
            " via-ambiguous"
        } else {
            ""
        };
        let unknown = if x["use_unknown"] == Value::Bool(true) {
            " use_unknown"
        } else {
            ""
        };
        out.push(format!(
            "{AT_DEPTH}{} {} ({} coordinates{}) path {}{amb}{unknown}",
            n(x, "depth"),
            s(x, "repo"),
            n(x, "edges"),
            match n(x, "edges_use_unknown") {
                0 => String::new(),
                k => format!(", {k} use_unknown"),
            },
            s(x, "path_form")
        ));
        for h in rows(&x["path"]) {
            out.push(format!("{AT_ROW}{}", hop(h)));
        }
    }
    for b in rows(&r["baselines"]) {
        out.push(format!(
            "{AT_ONLY_COMPARED}{} {} via {} {}",
            s(b, "repo"),
            s(b, "coordinate"),
            s(b, "source"),
            s(b, "cite")
        ));
    }
    let ex = rows(&r["excluded_by_scope"]);
    if !ex.is_empty() {
        let list: Vec<String> = ex
            .iter()
            .map(|e| {
                let scopes = strs(&e["scopes"]);
                let open = use_unknown(e, 0).map_or_else(String::new, |u| format!(" {u}"));
                format!("{} ({}{open})", s(e, "repo"), scopes.join(","))
            })
            .collect();
        out.push(format!(
            "{AT_OTHER_SCOPES}({}): {}",
            n(r, "excluded_total"),
            list.join(", ")
        ));
    }
}

/// What a row counts, where one version of a package can have several.
fn per_scope(r: &Value) -> &'static str {
    let python = |v: &Value| s(v, "coordinate").starts_with("pypi:");
    match python(r) || rows(&r["results"]).iter().any(python) {
        true => {
            " (a version in a uv.lock or poetry.lock has one row, and counts once, for each scope)"
        }
        false => "",
    }
}

fn sel(label: &str, v: &Value) -> String {
    format!("{label} {}", value(v))
}

fn build_facts(r: &Value, out: &mut Vec<String>) {
    if r["computed"] == Value::Bool(false) {
        out.push(format!(
            "{}@{}: build facts not_computed ({})",
            s(r, "repo"),
            short_ref(s(r, "ref")),
            s(r, "not_computed")
        ));
    } else {
        out.push(format!(
            "{}@{}: {} facts{}{}",
            s(r, "repo"),
            short_ref(s(r, "ref")),
            n(r, "total"),
            per_scope(r),
            hidden(&r["hidden"])
        ));
    }
    let mut module = "";
    for f in rows(&r["results"]) {
        if s(f, "module") != module {
            module = s(f, "module");
            out.push(format!("{}:", leading_name(module)));
        }
        let mut line = vec![format!(
            "{AT_ROW}{} {} {}",
            s(f, "coordinate"),
            s(f, "scope"),
            s(f, "role")
        )];
        if let Some(c) = f.get("condition").and_then(Value::as_str) {
            line.push(format!("if {c}"));
        }
        line.push(sel("build", &f["build"]));
        let chain = rows(&f["build"]["chain"]);
        if let Some(last) = chain
            .iter()
            .rev()
            .find(|h| s(h, "role") != "declares" && s(h, "role") != "condition")
            .or_else(|| chain.first())
        {
            line.push(format!("@ {}", s(last, "cite")));
        }
        if let Some(d) = f.get("declared").filter(|d| !d.is_null()) {
            line.push(sel("declared", d));
        }
        if let Some(c) = f.get("consumer").filter(|d| !d.is_null()) {
            line.push(sel("consumer", c));
        }
        if !matches!(s(f, "check"), "agree" | "no_lock" | "") {
            line.push(format!("check {}", s(f, "check")));
        }
        let fm = form(f);
        if !fm.is_empty() {
            line.push(fm);
        }
        let notes = strs(&f["notes"]);
        if !notes.is_empty() {
            line.push(format!("[{}]", notes.join("; ")));
        }
        out.push(line.join(" "));
    }
    for m in rows(&r["module_reasons"]) {
        out.push(format!(
            "{AT_MODULE}{}: {}",
            s(m, "module"),
            strs(&m["reasons"]).join(", ")
        ));
    }
    for e in rows(&r["pins"]) {
        out.push(edge(e, true));
    }
}

fn rv_row(x: &Value) -> String {
    let mut line = vec![
        format!(
            "{}@{}:{}",
            s(x, "repo"),
            s(x, "ref")
                .strip_prefix("refs/heads/")
                .unwrap_or(s(x, "ref")),
            s(x, "module")
        ),
        s(x, "scope").to_string(),
    ];
    if let Some(c) = x.get("condition").and_then(Value::as_str) {
        line.push(format!("if {c}"));
    }
    if s(x, "role") != "direct" {
        line.push(s(x, "role").to_string());
    }
    let b = &x["build"];
    line.push(value(b));
    if let Some(c) = b.get("cite").and_then(Value::as_str) {
        line.push(format!("@ {c}"));
    }
    if let Some(k) = x.get("bucket").and_then(Value::as_str)
        && k == "maybe"
    {
        line.push("MAYBE".into());
    }
    line.join(" ")
}

fn resolved_versions(r: &Value, out: &mut Vec<String>) {
    let mut head = s(r, "coordinate").to_string();
    if let Some(range) = r.get("range").and_then(Value::as_str) {
        head.push_str(&format!(" {} {range}", s(r, "side")));
        head.push_str(&format!(
            ": rows {}; repos {}",
            counts(&r["rows"]),
            counts(&r["repos"])
        ));
    } else {
        head.push_str(&format!(": {} repos", n(r, "total_repos")));
    }
    head.push_str(per_scope(r));
    head.push_str(&open_of(r, "total_repos_use_unknown"));
    let open = n(r, "total_use_unknown");
    if open > 0 {
        head.push_str(&format!("; {open} rows use_unknown"));
    }
    head.push_str(&compared(r, "rows"));
    head.push_str(&hidden(&r["hidden"]));
    if r["computed"] == Value::Bool(false) {
        head.push_str(&format!(
            " (build facts not_computed, graph values: {})",
            s(r, "not_computed")
        ));
    }
    out.push(head);
    let vs: Vec<String> = rows(&r["versions"])
        .iter()
        .map(|v| {
            let b = v
                .get("bucket")
                .and_then(Value::as_str)
                .map(|b| format!(" {b}"))
                .unwrap_or_default();
            let k = if s(v, "kind") == "exact" {
                String::new()
            } else {
                format!(" {}", s(v, "kind"))
            };
            format!("{}{k}{b} ×{}", s(v, "value"), n(v, "rows"))
        })
        .collect();
    if !vs.is_empty() {
        let more = n(r, "versions_total") as usize;
        let tail = if more > vs.len() {
            format!(" (+{} more)", more - vs.len())
        } else {
            String::new()
        };
        out.push(format!("{AT_VERSIONS}{}{tail}", vs.join(", ")));
    }
    for x in rows(&r["results"]) {
        out.push(rv_row(x));
    }
    let un = rows(&r["unresolved"]);
    if !un.is_empty() {
        out.push(format!("{AT_UNRESOLVED}({}):", n(r, "unresolved_total")));
        for x in un {
            out.push(format!("{AT_ROW}{}", rv_row(x)));
        }
    }
}

/// The concise text of the union arm's section B (`text_candidates`,
/// design deps-experiment §2.1): a header that always carries the counts
/// and whether the sweep is complete, a `swept:` line naming what was
/// searched, then one line per row (`NEW` for a repo the graph has no row
/// for, `ALSO` for another file of a repo it has).
pub fn union_text(tc: &Value) -> String {
    let mut out = Vec::new();
    out.push(format!(
        "{AT_SECTION}text matches not in the graph (provenance: text; {} files in {} repos, {} new; {}) --",
        n(tc, "total_files"),
        n(tc, "total_repos"),
        n(tc, "new_repos"),
        if tc["complete"] == Value::Bool(true) {
            "sweep complete"
        } else {
            "sweep incomplete: see skipped"
        }
    ));
    let sw = &tc["swept"];
    let aliases: Vec<String> = rows(&sw["aliases"])
        .iter()
        .map(|a| format!("{} ({})", s(a, "alias"), s(a, "kind")))
        .collect();
    let depth = sw
        .get("depth")
        .and_then(Value::as_u64)
        .map(|d| format!("; depth {d} (direct text mentions only)"))
        .unwrap_or_default();
    out.push(format!(
        "{AT_SWEPT}{}; files: {}; refs: {}{depth}; {} patterns (search_code syntax zoekt: \
         structured swept.patterns); {} other matched files are cited by the graph above",
        aliases.join(", "),
        strs(&sw["file_classes"]).join(", "),
        s(sw, "refs"),
        rows(&sw["patterns"]).len(),
        n(tc, "swept_in_graph"),
    ));
    let shown = rows(&tc["rows"]);
    for r in shown {
        out.push(format!(
            "{}{} [{}] {}{}",
            if r["repo_in_graph"] == Value::Bool(true) {
                AT_ALSO
            } else {
                AT_NEW
            },
            s(r, "first_evidence"),
            s(r, "file_class"),
            s(r, "line").trim(),
            if r["text_lossy"] == Value::Bool(true) {
                crate::meta::LOSSY_MARK
            } else {
                ""
            }
        ));
    }
    let total = n(tc, "total_files") as usize;
    if total > shown.len() {
        out.push(format!(
            "{AT_CUT}{} more rows not shown (response cap); the counts above are exact",
            total - shown.len()
        ));
    }
    join_lines(&out)
}

/// The concise text of a deps tool's `results`.
pub fn concise(tool: &str, r: &Value) -> String {
    let mut out = Vec::new();
    match tool {
        "lf_deps_dependents" => dependents(r, &mut out),
        "lf_deps_dependencies" => dependencies(r, &mut out),
        "lf_deps_publishes" => publishes(r, &mut out),
        "lf_deps_resolve" => resolve(r, &mut out),
        "lf_deps_impact" => impact(r, &mut out),
        "lf_deps_build_facts" => build_facts(r, &mut out),
        "lf_deps_resolved_versions" => resolved_versions(r, &mut out),
        _ => out.push(serde_json::to_string(r).unwrap_or_default()),
    }
    // The two blocks below are several lines each, escaped where they are made.
    let mut text = join_lines(&out);
    if let Some(tc) = r.get("text_candidates") {
        text.push('\n');
        text.push_str(&union_text(tc));
    }
    if let Some(fu) = r.get("follow_up") {
        text.push('\n');
        text.push_str(&crate::deps_followup::text(fu));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::line_tests::{assert_one_line_each, assert_one_line_each_led};
    use serde_json::json;

    /// Left as they are: read as fixed words only, or cut or written as
    /// JSON before they are printed (`shortened_values_stay_on_their_line`).
    const SKIP: &[&str] = &["compat", "commit", "tag_publications"];

    fn val(v: &str) -> Value {
        json!({"value": v, "kind": "range", "source": "lockfile", "reason": "why", "notes": ["n1", "n2"]})
    }

    fn a_pin() -> Value {
        json!({"commit": "0123456789abcdef", "relation": "tagged", "exact_tag": "v1",
               "ancestor_tag": "v0", "distance": 2, "first_containing_tag": "v2",
               "containing_branches": ["main", "dev"], "containing_branches_total": 3,
               "tag_publications": ["npm:t@1"], "notes": ["pn"]})
    }

    fn an_edge() -> Value {
        json!({"coordinate": "npm:lib", "scopes": ["compile", "test"], "role": "example",
               "transitive": true,
               "declared": [{"cite": "h/a@main:package.json#L1", "value": "^1"}],
               "locked": [{"value": "1.2.0"}],
               "resolved": val("1.2.0"), "version_unknown": true,
               "resolution": {"kind": "ambiguous", "repo": "h/r", "reason": "two",
                              "candidates": [{"repo": "h/c1"}, {"repo": "h/c2"}]},
               "compat": "outside", "compat_note": "major",
               "published_form": "differs", "published_how": "shaded", "published_why": "jar",
               "exposure": "dropped", "exposure_note": "en", "pin": a_pin()})
    }

    fn bare_edge() -> Value {
        json!({"repo": "h/b", "module": "sub/go.mod", "role": "primary",
               "resolution": {"kind": "external"}})
    }

    /// One answer per tool that prints every field the tool can print.
    fn samples() -> Vec<(&'static str, Value)> {
        // Without the coordinate, which `dependents` prints once, on top.
        let mut dependent = an_edge();
        dependent.as_object_mut().unwrap().remove("coordinate");
        let candidate = json!({"repo": "h/l", "version": "1.0", "cite": "h/l@main:p#L2",
                               "confidence": "high", "is_fork": true});
        let row = json!({"repo": "h/a", "ref": "refs/heads/main", "module": "m", "scope": "compile",
                         "condition": "jdk8", "role": "managed",
                         "build": {"value": "1.0", "kind": "range", "cite": "h/a@main:pom.xml#L4"}});
        let fact = |module: &str| {
            json!({"module": module, "coordinate": "maven:g:a", "scope": "compile", "role": "direct",
                   "condition": "jdk8",
                   "build": {"value": "1", "kind": "range", "chain": [{"cite": "h/a@main:pom.xml#L9"}]},
                   "declared": val("2"), "consumer": val("3"), "check": "conflict",
                   "published_form": "differs", "exposure": "dropped", "notes": ["fn"]})
        };
        vec![
            (
                "lf_deps_dependents",
                json!({"coordinate": "npm:lib", "version_range": ">=1", "total": 2, "total_repos": 2,
                       "publisher": {"status": "resolved",
                                     "candidates": [{"repo": "h/l", "version": "1.0"}]},
                       "hidden": {"transitive": 3}, "results": [dependent, bare_edge()]}),
            ),
            (
                "lf_deps_dependencies",
                json!({"repo": "h/a", "total": 2, "by_kind": {"external": 1}, "hidden": {},
                       "results": [an_edge(), bare_edge()],
                       "diagnostics": {"by_code": {"parse": 1},
                                       "sample": [{"severity": "warn", "code": "parse",
                                                   "cite": "h/a@main:x", "message": "bad"}]}}),
            ),
            (
                "lf_deps_publishes",
                json!({"repo": "h/l", "total": 1, "non_publishing_total": 1,
                       "results": [{"coordinate": "npm:lib", "version": "1.0", "cite": "h/l@main:p#L1",
                                    "confidence": "high", "dependent_repos": 2}],
                       "non_publishing": [{"cite": "h/l@main:q", "ecosystem": "npm",
                                           "role": "example", "reason": "private"}]}),
            ),
            (
                "lf_deps_resolve",
                json!({"coordinate": "npm:lib", "status": "resolved", "match": "exact",
                       "matched": "npm:lib", "dependent_repos": 1,
                       "candidates": [candidate, {"repo": "h/k", "manifest_path": "k/pom.xml",
                                                  "confidence": "low"}],
                       "fork_clusters": [["h/l", "h/f"]],
                       "non_source_copies": [{"cite": "h/v@main:p", "role": "vendored"}]}),
            ),
            (
                "lf_deps_impact",
                json!({"repo": "h/l", "total": 1, "scopes": ["compile"], "max_depth": 3,
                       "depth_capped": true, "cycles_through": ["h/l", "h/y"],
                       "results": [{"depth": 1, "repo": "h/a", "edges": 1, "via_ambiguous": true,
                                    "path_form": "differs",
                                    "path": [{"from": "h/a", "to": "h/l", "coordinate": "npm:lib",
                                              "scope": "compile", "cite": "h/a@main:p#L3",
                                              "resolved": val("1.0"), "published_form": "differs",
                                              "exposure": "dropped", "link": "npm:mid",
                                              "link_form": "differs", "link_exposure": "bundled"}]}],
                       "baselines": [{"repo": "h/w", "coordinate": "nuget:Lib",
                                      "source": "sdk-baseline", "cite": "h/w@main:p#L4"}],
                       "excluded_by_scope": [{"repo": "h/e", "scopes": ["test"]}],
                       "excluded_total": 1}),
            ),
            (
                "lf_deps_build_facts",
                json!({"repo": "h/a", "ref": "refs/heads/main", "total": 2, "hidden": {"managed": 1},
                       "results": [fact("m1"), fact("m2")],
                       "module_reasons": [{"module": "m3", "reasons": ["r1", "r2"]}],
                       "pins": [an_edge()]}),
            ),
            (
                "lf_deps_build_facts",
                json!({"computed": false, "repo": "h/a", "ref": "refs/heads/main",
                       "not_computed": "why"}),
            ),
            (
                "lf_deps_resolved_versions",
                json!({"coordinate": "npm:lib", "range": ">=2", "side": "build",
                       "rows": {"in": 1}, "repos": {"in": 1}, "hidden": {}, "computed": false,
                       "not_computed": "why",
                       "versions": [{"value": "1.0", "kind": "range", "bucket": "in", "rows": 1}],
                       "versions_total": 2, "results": [row], "unresolved": [row],
                       "unresolved_total": 1}),
            ),
        ]
    }

    #[test]
    fn every_value_of_every_tool_stays_on_its_line() {
        for (tool, r) in samples() {
            // A module's name is the line over its facts.
            let modules: &[&str] = match r["results"][0].get("module") {
                Some(_) if tool == "lf_deps_build_facts" => &["m1", "m2"],
                _ => &[],
            };
            assert_one_line_each_led(tool, &r, SKIP, modules, |r| concise(tool, r));
        }
    }

    #[test]
    fn text_matches_stay_on_their_line() {
        let tc = json!({"total_files": 3, "total_repos": 2, "new_repos": 1, "complete": true,
            "swept_in_graph": 0,
            "swept": {"aliases": [{"alias": "lib", "kind": "name"}], "file_classes": ["npm"],
                      "refs": "default branches", "depth": 1, "patterns": [0]},
            "rows": [{"repo_in_graph": false, "first_evidence": "h/n@main:p#L1", "file_class": "npm",
                      "line": "\"lib\": 1", "text_lossy": true}]});
        assert_one_line_each("union_text", &tc, &[], union_text);
        // Within a tool's answer, after its rows.
        let (tool, mut r) = samples().remove(0);
        r["text_candidates"] = tc;
        assert_one_line_each("text_candidates", &r, SKIP, |r| concise(tool, r));
        // A source line's own indent and line end are trimmed, not shown.
        r["text_candidates"]["rows"][0]["line"] = json!("\t\"lib\":\t1\r\n");
        assert!(concise(tool, &r).contains("[npm] \"lib\":\t1 (bytes"));
    }

    /// Values printed in part or as JSON, and the names of counts.
    #[test]
    fn shortened_values_stay_on_their_line() {
        let mut e = an_edge();
        e["pin"]["commit"] = json!("01234\n\u{2028}89abcdef");
        e["pin"]["tag_publications"] = json!(["a\nb\u{2028}c", {"k\u{85}": "d\r"}]);
        let r = json!({"repo": "h/a", "results": [e], "by_kind": {"k\nx": 1},
                       "hidden": {"h\u{202e}": 1}, "diagnostics": {"by_code": {"c\r": 2}}});
        let t = concise("lf_deps_dependencies", &r);
        assert_eq!(t.lines().count(), 3, "{t}");
        for want in [
            "pin 01234U+000AU+202889a tagged",
            r"= a\nbU+2028c",
            r#"= {"kU+0085":"d\r"}"#,
            "(kU+000Ax 1); not shown by default: hU+202E 1",
            "diagnostics: cU+000D 2",
        ] {
            assert!(t.contains(want), "{want}:\n{t}");
        }
    }

    /// A directory's name starts the line over its facts, and reads neither as
    /// a line of ours nor as one more fact.
    #[test]
    fn a_module_does_not_start_a_line_as_the_facts_under_an_answer_do() {
        let r = |module: &str| {
            json!({"repo": "h/a", "ref": "main", "results": [
                {"module": module, "coordinate": "npm:x", "check": "agree",
                 "build": {"value": "1", "kind": "exact"}}]})
        };
        let t = |module: &str| concise("lf_deps_build_facts", &r(module));
        assert!(t("snapshot: lfs1.x").contains("\nU+0073napshot: lfs1.x:\n"));
        assert!(t("  npm:y direct").contains("\nU+0020 npm:y direct:\n"));
        assert!(t("\tnpm:y direct").contains("\nU+0009npm:y direct:\n"));
        assert!(t("h/b@main: 0 facts").contains("\nU+0068/b@main: 0 facts:\n"));
        assert!(t("lib/snapshot: x").contains("\nlib/snapshot: x:\n"));
        assert!(t("snapshot").contains("\nsnapshot:\n"));
        // Nor with characters that are not shown, at its start or inside.
        for c in crate::meta::line_tests::UNSEEN {
            let first = format!("{c}snapshot: lfs1.x");
            let shown = format!("\nU+{:04X}snapshot: lfs1.x:\n", c as u32);
            assert!(t(&first).contains(&shown), "{first:?}");
            let inside = t(&format!("s{c}napshot: lfs1.x"));
            assert!(inside.contains(&format!("\nU+0073{c}napshot: lfs1.x:\n")));
            let other = format!("li{c}b/x: y");
            assert!(t(&other).contains(&format!("\n{other}:\n")));
        }
    }

    /// The searches to run are JSON: they decode to the very arguments.
    #[test]
    fn follow_up_searches_stay_on_their_line_and_decode_to_themselves() {
        let args = json!({"query": "a\nb\r\u{1b}\u{7f}\u{85}\u{2028}\u{202e}\t\"\\é",
                          "repos": ["h/x\u{2029}"]});
        let r = json!({"repo": "h/a", "follow_up":
            {"calls": [{"tool": "search_code", "arguments": args}], "calls_total": 1, "omitted": 0}});
        let t = concise("lf_deps_impact", &r);
        let lines: Vec<&str> = t.split('\n').collect();
        assert_eq!(lines.len(), 3, "{t}");
        let shown = lines[2].strip_prefix("1. search_code ").unwrap();
        assert_eq!(crate::meta::one_line(shown), shown);
        assert_eq!(serde_json::from_str::<Value>(shown).unwrap(), args);
    }

    /// An ordinary answer, byte for byte.
    #[test]
    fn an_ordinary_answer_is_unchanged() {
        let (tool, r) = samples().swap_remove(1);
        assert_eq!(
            concise(tool, &r),
            "h/a: 2 edges (external 1)\n\
             h/a@main:package.json#L1 (+1 cites) npm:lib compile,test (example) transitive decl ^1 \
             lock 1.2.0 → 1.2.0 range via lockfile (why) [n1; n2] version_unknown ambiguous h/r \
             [h/c1,h/c2] (two) compat outside (major) published differs (shaded,jar) exposure \
             dropped (en) pin 0123456789ab tagged v1 v0+2 first-containing v2 on main,dev (+1) = \
             npm:t@1 [pn]\n\
             h/b:sub/go.mod external\n\
             diagnostics: parse 1\n  warn parse h/a@main:x: bad"
        );
    }
}
