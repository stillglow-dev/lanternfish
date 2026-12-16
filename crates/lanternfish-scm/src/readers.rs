//! Who a repo-scope snapshot lets read (pure; design §4.1).
//!
//! The permission-sync engine (slice 9) will do this inside the store
//! against linked principals. This helper answers the same question over
//! host accounts so adapter contract tests can compare a host's snapshots
//! with the stand's ground truth (`ops/stand/expected.tsv`).

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{PermSnapshot, SnapshotScope, Subject};

/// The pseudo-account used for "no credentials" in ground-truth files.
pub const ANONYMOUS: &str = "anonymous";

/// The accounts a host knows about, for expanding pseudo-subjects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Universe {
    pub accounts: BTreeSet<String>,
    /// Restricted (Gitea) or external (GitLab) accounts.
    pub restricted: BTreeSet<String>,
}

/// The readers of a repo-scope snapshot: accounts, plus [`ANONYMOUS`] when
/// the repo is public. `groups` maps a group subject id to its members; a
/// group missing from it grants nobody (under-grant, never a leak).
pub fn repo_readers(
    snap: &PermSnapshot,
    groups: &BTreeMap<String, BTreeSet<String>>,
    universe: &Universe,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if !matches!(snap.scope, SnapshotScope::Repo { .. }) {
        return out;
    }
    for g in &snap.grants {
        match &g.subject {
            Subject::Account(a) => {
                out.insert(a.clone());
            }
            Subject::Group(id) => {
                if let Some(m) = groups.get(id) {
                    out.extend(m.iter().cloned());
                }
            }
            Subject::AllAuthenticated => out.extend(universe.accounts.iter().cloned()),
            Subject::NonExternalAuthenticated | Subject::NonRestricted => {
                out.extend(universe.accounts.difference(&universe.restricted).cloned())
            }
            Subject::Anonymous => {
                out.extend(universe.accounts.iter().cloned());
                out.insert(ANONYMOUS.to_string());
            }
        }
    }
    out
}

/// One row of the stand's `expected.tsv`: `hosts repo ref readers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedRow {
    pub hosts: Vec<String>,
    pub repo: String,
    /// `*` means the repo itself.
    pub r#ref: String,
    pub readers: BTreeSet<String>,
}

/// Parse `expected.tsv` (comments and blank lines skipped). Malformed rows
/// are errors: a silently skipped row would weaken the contract test.
pub fn parse_expected(tsv: &str) -> Result<Vec<ExpectedRow>, String> {
    let mut rows = Vec::new();
    for (i, line) in tsv.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 4 {
            return Err(format!("line {}: want 4 tab-separated columns", i + 1));
        }
        let readers = if cols[3] == "-" {
            BTreeSet::new()
        } else {
            cols[3].split(',').map(str::to_string).collect()
        };
        rows.push(ExpectedRow {
            hosts: cols[0].split(',').map(str::to_string).collect(),
            repo: cols[1].to_string(),
            r#ref: cols[2].to_string(),
            readers,
        });
    }
    Ok(rows)
}

impl ExpectedRow {
    /// Whether this row applies to a host kind name (`gitea`, `gitlab`, ...).
    pub fn applies_to(&self, kind: &str) -> bool {
        self.hosts.iter().any(|h| h == "all" || h == kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AclUnit, Grant, Granularity, HostId, HostRepoId, IdentityId, RepoKey, UnixMillis,
    };

    fn snap(subjects: Vec<Subject>) -> PermSnapshot {
        let repo = RepoKey::new(HostId::new("h").unwrap(), HostRepoId::new("1").unwrap());
        PermSnapshot {
            scope: SnapshotScope::Repo { repo: repo.clone() },
            as_of: UnixMillis(1),
            granularity: Granularity::Repo,
            grants: subjects
                .into_iter()
                .map(|subject| Grant {
                    subject,
                    unit: AclUnit::Repo { repo: repo.clone() },
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        }
    }

    #[test]
    fn pseudo_subjects_expand_and_unknown_groups_grant_nobody() {
        let u = Universe {
            accounts: ["a", "b", "r"].map(String::from).into(),
            restricted: ["r".to_string()].into(),
        };
        let groups = BTreeMap::from([("g".to_string(), BTreeSet::from(["a".to_string()]))]);
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(
            repo_readers(&snap(vec![Subject::Group("g".into())]), &groups, &u),
            set(&["a"])
        );
        assert!(repo_readers(&snap(vec![Subject::Group("x".into())]), &groups, &u).is_empty());
        assert_eq!(
            repo_readers(&snap(vec![Subject::NonRestricted]), &groups, &u),
            set(&["a", "b"])
        );
        assert_eq!(
            repo_readers(&snap(vec![Subject::Anonymous]), &groups, &u),
            set(&["a", "anonymous", "b", "r"])
        );
    }

    #[test]
    fn expected_tsv_parses_strictly() {
        let rows =
            parse_expected("# c\nall\tr\t*\ta,b\ngitea,gitlab\tm\trefs/heads/x\t-\n").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[1].readers.is_empty() && rows[1].applies_to("gitea"));
        assert!(!rows[1].applies_to("gerrit"));
        assert!(parse_expected("all\tr\t*\n").is_err());
    }
}
