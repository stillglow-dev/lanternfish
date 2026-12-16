//! Declaration-vs-lockfile agreement (design build-facts §9a).
//!
//! Wherever a lockfile and a declaration both cover a fact key, the
//! declared value must contain the locked one, or the fact's `check` must
//! say why not. This module buckets every direct fact of the lockfile
//! ecosystems and gives each disagreement a category decided by code (an
//! override, a patch, an optional dependency that is not installed, ...).
//! Whatever no rule explains is `unexplained`: the gate is zero of those.

use std::collections::BTreeMap;

use serde::Serialize;

use super::eco::{self, EcoInput};
use super::{CheckKind, Fact, ModuleFacts, Role, Slot, ValueKind};
use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::parser::ParseOutput;

/// One fact outside the `agree` bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    /// `repo@ref:path#Lline` of the declaration (or the lock entry).
    pub cite: String,
    /// Ecosystem.
    pub ecosystem: String,
    /// Coordinate.
    pub name: String,
    /// Scope.
    pub scope: String,
    /// `check`.
    pub check: String,
    /// Declared value (or reason).
    pub declared: String,
    /// Build value.
    pub build: String,
    /// Bucket.
    pub bucket: String,
    /// Category decided by code; `unexplained` when no rule applies.
    pub category: String,
}

/// The report: counts per `ecosystem → bucket → category`, and the rows of
/// every bucket but `agree` and `no_lock`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    /// Counts.
    pub counts: BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>,
    /// Rows.
    pub rows: Vec<Row>,
}

impl Report {
    /// Rows whose category is `unexplained`.
    pub fn unexplained(&self) -> Vec<&Row> {
        self.rows
            .iter()
            .filter(|r| r.category == "unexplained")
            .collect()
    }

    fn add(&mut self, eco: Ecosystem, bucket: &str, category: &str) {
        *self
            .counts
            .entry(eco.as_str().to_string())
            .or_default()
            .entry(bucket.to_string())
            .or_default()
            .entry(category.to_string())
            .or_default() += 1;
    }

    /// A plain-text rendering: counts, then up to `per_category` rows of
    /// each non-agree category.
    pub fn render(&self, per_category: usize) -> String {
        let mut s = String::new();
        for (eco, buckets) in &self.counts {
            let total: u64 = buckets.values().flat_map(|c| c.values()).sum();
            s.push_str(&format!("{eco}: {total} facts\n"));
            for (b, cats) in buckets {
                let n: u64 = cats.values().sum();
                s.push_str(&format!("  {b}: {n}\n"));
                for (c, k) in cats {
                    s.push_str(&format!("    {c}: {k}\n"));
                }
            }
        }
        let mut seen: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        for r in &self.rows {
            let k = (r.ecosystem.clone(), r.bucket.clone(), r.category.clone());
            let n = seen.entry(k).or_default();
            *n += 1;
            if *n <= per_category {
                s.push_str(&format!(
                    "{} {} {} [{}] declared={} build={} check={} at {}\n",
                    r.ecosystem, r.bucket, r.category, r.name, r.declared, r.build, r.check, r.cite
                ));
            }
        }
        s
    }
}

fn slot_value(f: &Fact, slot: Slot) -> String {
    // Local facts only: the first candidate of the slot in rank order is
    // what the §5.3 walk selects.
    let mut c: Vec<_> = f.candidates.iter().filter(|c| c.slot == slot).collect();
    c.sort_by_key(|c| c.rank);
    c.first()
        .map(|c| match (&c.value, &c.reason) {
            (Some(v), _) => format!("{v} ({})", c.kind.as_str()),
            (None, Some(r)) => format!("unresolved({r})"),
            (None, None) => "unresolved".into(),
        })
        .unwrap_or_default()
}

fn declared_kind(f: &Fact) -> Option<(ValueKind, Option<String>)> {
    f.candidates
        .iter()
        .find(|c| c.slot == Slot::Declared)
        .map(|c| (c.kind, c.reason.clone()))
}

fn has_note(f: &Fact, prefix: &str) -> bool {
    f.notes.iter().any(|n| n.starts_with(prefix))
}

/// The category of a fact outside `agree`, decided by code.
fn categorize(f: &Fact) -> (&'static str, String) {
    let dk = declared_kind(f);
    let dreason = dk.as_ref().and_then(|(_, r)| r.clone()).unwrap_or_default();
    match f.check {
        CheckKind::Agree | CheckKind::LockWithinRange => ("agree", f.check.as_str().into()),
        CheckKind::NoLock => ("no_lock", "no_lock".into()),
        CheckKind::LockUnparsed => ("lock_unparsed", "lock_unparsed".into()),
        CheckKind::LockOnly => ("lock_only", "lock_only".into()),
        CheckKind::LockOutsideDeclared => {
            let c = if has_note(f, "override ") {
                "override"
            } else if has_note(f, "patched ") {
                "patch"
            } else if has_note(f, "lock_spec_differs") || has_note(f, "lock_importer_absent") {
                // The lockfile recorded another specifier, or no entry for
                // this workspace member: it was written for an older
                // declaration.
                "stale_lock"
            } else if has_note(f, "lock_spec_same") && has_note(f, "lock_self_resolves_to_entry") {
                // The lock records the manifest's own specifier and resolves
                // it, by its own importer record / nearest node_modules entry
                // / descriptor, to the version used here, which does not
                // satisfy that specifier: the lockfile contradicts itself
                // (hand edit, bad merge); the join is not in question.
                "lock_inconsistent"
            } else if has_note(f, "lock_self_resolves_to_entry")
                && !has_note(f, "lock_spec_same")
                && matches!(f.ecosystem, Ecosystem::Npm)
            {
                // A lock format that records no specifier (package-lock v1),
                // resolving the name to the entry used here: npm rewrites a
                // lock whose entry does not satisfy package.json (and `npm
                // ci` refuses it), so this one predates the declaration.
                "stale_lock"
            } else if has_note(f, "lock_from_compiled_requirements") {
                // pip-compile honours the specifier it compiles: a pin
                // outside it was compiled from an older one.
                "stale_lock"
            } else if f.ecosystem == Ecosystem::Cargo {
                // Cargo re-resolves any entry that no longer matches its
                // requirement: one outside it is a lockfile from before the
                // requirement changed.
                "stale_lock"
            } else if has_note(f, "module_role fixture") {
                "fixture"
            } else if has_note(f, "multiple_lockfiles") {
                "multiple_lockfiles"
            } else if has_note(f, "lock_multi_version") {
                "multi_version"
            } else {
                "unexplained"
            };
            ("lock_outside_declared", c.into())
        }
        CheckKind::LockMissing => {
            let c = if matches!(f.scope, Scope::Optional | Scope::Peer) {
                "optional_or_peer"
            } else if dreason.starts_with("non_registry_spec") {
                "non_registry"
            } else if dreason.starts_with("workspace_link") || has_note(f, "workspace_member") {
                "workspace_link"
            } else if dreason.starts_with("catalog_unresolved") {
                // `catalog:` without a parsed catalog (yarn `.yarnrc.yml`
                // catalogs; parser gap), so the lock join cannot run.
                "catalog_unresolved"
            } else if has_note(f, "override ") {
                "override"
            } else if has_note(f, "lock_local_source") {
                // The lock resolves the name to a local editable / directory
                // package: no version pins it.
                "local_source"
            } else if has_note(f, "marker") {
                "marker_excluded"
            } else if has_note(f, "dev_deps_not_locked") {
                "non_member_dev_deps"
            } else if has_note(f, "lock_entry_lacks_dependency") {
                // The importer's own lock record (Cargo package entry,
                // package-lock v1 top level) does not list the dependency:
                // added after the lock, or linked outside it (lerna).
                "absent_from_lock"
            } else if has_note(f, "stale_lock_member_missing") || has_note(f, "lock_absent ") {
                // The lockfile has no entry for the name at all: it predates
                // the declaration.
                "absent_from_lock"
            } else if has_note(f, "lock_spec_differs") || has_note(f, "lock_importer_absent") {
                "stale_lock"
            } else if has_note(f, "module_role fixture") {
                "fixture"
            } else if has_note(f, "multiple_lockfiles") {
                "multiple_lockfiles"
            } else {
                "unexplained"
            };
            ("lock_missing", c.into())
        }
        CheckKind::LockUnchecked => {
            let dval = f
                .candidates
                .iter()
                .find(|c| c.slot == Slot::Declared)
                .and_then(|c| c.value.clone())
                .unwrap_or_default();
            let c = match dreason.split_whitespace().next() {
                Some(r) => r.to_string(),
                // `latest`, `next`, `rc-v8`: an npm dist-tag names no range.
                None if f.ecosystem == Ecosystem::Npm
                    && !dval.is_empty()
                    && dval.starts_with(|c: char| c.is_ascii_alphabetic())
                    && dval
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') =>
                {
                    "dist_tag".to_string()
                }
                None => "range_not_modelled".to_string(),
            };
            ("lock_unchecked", c)
        }
    }
}

/// Bucket every fact of the lockfile ecosystems of one snapshot.
pub fn add_snapshot(
    report: &mut Report,
    snapshot: &SnapshotId,
    facts: &[(usize, ModuleFacts)],
    _output: &ParseOutput,
) {
    let _ = snapshot;
    for (_, mf) in facts {
        for f in &mf.facts {
            if f.role == Role::LockOnly && f.ecosystem != Ecosystem::Go {
                report.add(f.ecosystem, "lock_only", "lock_only");
                continue;
            }
            if f.ecosystem == Ecosystem::Go {
                // Go has no lockfile: go.sum corroborates only (§2.4).
                let c = if has_note(f, "sum_present") {
                    "sum_present"
                } else if has_note(f, "sum_missing") {
                    "sum_missing"
                } else {
                    "no_go_sum"
                };
                let b = if f.role == Role::LockOnly {
                    "go_indirect"
                } else {
                    "go_require"
                };
                report.add(f.ecosystem, b, c);
                continue;
            }
            let (bucket, cat) = categorize(f);
            report.add(f.ecosystem, bucket, &cat);
            if bucket == "agree" || bucket == "no_lock" {
                continue;
            }
            report.rows.push(Row {
                cite: f
                    .declared_at
                    .as_ref()
                    .map(|c| c.render())
                    .or_else(|| {
                        f.candidates
                            .first()
                            .and_then(|c| c.hops.last())
                            .map(|h| h.at.render())
                    })
                    .unwrap_or_default(),
                ecosystem: f.ecosystem.as_str().into(),
                name: f.name.clone(),
                scope: crate::store::kebab(&f.scope),
                check: f.check.as_str().into(),
                declared: slot_value(f, Slot::Declared),
                build: slot_value(f, Slot::Build),
                bucket: bucket.into(),
                category: cat,
            });
        }
    }
}

/// The report over a whole corpus.
pub fn corpus_report(corpus: &crate::Corpus) -> Report {
    let mut r = Report::default();
    for s in &corpus.snapshots {
        let facts = eco::resolve_snapshot(&s.facts.eco, &s.output, &s.snapshot);
        add_snapshot(&mut r, &s.snapshot, &facts, &s.output);
    }
    r
}

/// The report of one snapshot's parser output and eco input (tests).
pub fn snapshot_report(eco_in: &EcoInput, output: &ParseOutput, snapshot: &SnapshotId) -> Report {
    let mut r = Report::default();
    let facts = eco::resolve_snapshot(eco_in, output, snapshot);
    add_snapshot(&mut r, snapshot, &facts, output);
    r
}
