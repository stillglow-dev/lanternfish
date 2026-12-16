//! Fetch-time object checks (TM-G8, security-gaps §3).
//!
//! Every fetch runs with `transfer.fsckObjects` and `fetch.fsckObjects`, so
//! git checks the received pack (`index-pack --strict`) **before** any ref
//! moves; a rejected pack leaves the mirror's refs as they were. Strict
//! mode turns git's `WARN` ids into errors, so `hasDotgit`, `hasDotdot` and
//! `fullPathname` refuse a pack, while `INFO` ids pass.
//!
//! A few header-formatting ids (identity and date lines of commits and
//! tags, which the index never parses) are always downgraded to `warn`
//! ([`BUILTIN_WARN`]). A host can downgrade a closed list of further ids
//! for matching repos (`[[host]] fsck_skip`, [`SKIPPABLE`]); ids that
//! protect checkout or path safety can never be downgraded.
//!
//! A failure is classified from git's own stderr ([`classify`]) into
//! [`HostError::ObjectCheck`](crate::error::HostError::ObjectCheck), which
//! the reconciler records and discloses; it is never retried at once.

use crate::policy::Glob;

/// Downgraded to `warn` on every fetch (security-gaps §3.2).
pub const BUILTIN_WARN: &[&str] = &[
    "badTimezone",
    "badEmail",
    "badDate",
    "badDateOverflow",
    "missingSpaceBeforeDate",
    "missingEmail",
    "missingNameBeforeEmail",
    "missingSpaceBeforeEmail",
    "badName",
    "zeroPaddedDate",
    "multipleAuthors",
    // A tree entry mode written `040000` instead of `40000`: git parses it
    // the same way. Real histories carry it (a T0 repo is refused without
    // this downgrade, security-gaps §10 S4).
    "zeroPaddedFilemode",
];

/// Ids `fsck_skip` may downgrade beyond [`BUILTIN_WARN`] (a closed list
/// from git's `fsck-msgids` documentation: tree-format faults that do not
/// affect which paths a checkout or the index would produce).
pub const SKIPPABLE_EXTRA: &[&str] = &["duplicateEntries", "badFilemode", "treeNotSorted"];

/// Every id `fsck_skip` accepts.
pub fn skippable(id: &str) -> bool {
    BUILTIN_WARN.contains(&id) || SKIPPABLE_EXTRA.contains(&id)
}

/// Ids that protect checkout or path safety: never downgraded.
pub fn protected(id: &str) -> bool {
    matches!(
        id,
        "hasDotgit"
            | "hasDotdot"
            | "hasDot"
            | "fullPathname"
            | "nulInHeader"
            | "badTree"
            | "badObjectSha1"
    ) || id.starts_with("gitmodules")
        || id.ends_with("Symlink")
}

/// The msg-id grammar (ids become `-c` arguments).
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Validate one `fsck_skip` id: `Err` names why it is refused.
pub fn check_skip_id(id: &str) -> Result<(), String> {
    if !valid_id(id) {
        return Err(format!("fsck id {id:?} is not a git fsck msg-id"));
    }
    if protected(id) {
        return Err(format!(
            "fsck id {id} protects checkout or path safety and cannot be downgraded"
        ));
    }
    if !skippable(id) {
        return Err(format!(
            "fsck id {id} is not in the downgradable list ({})",
            SKIPPABLE_EXTRA.join(", ")
        ));
    }
    Ok(())
}

/// One `fsck_skip` entry: ids downgraded for repos whose path matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsckSkip {
    /// Matched against the repo path (the display name without its
    /// `<host>/` prefix), as policy repo globs are.
    pub repo: Glob,
    pub ids: Vec<String>,
}

impl FsckSkip {
    /// Parse and validate an entry.
    pub fn new(repo: &str, ids: &[String]) -> Result<Self, String> {
        let repo = Glob::parse(repo).map_err(|e| format!("fsck_skip repo glob: {e}"))?;
        if ids.is_empty() {
            return Err("fsck_skip entry has no ids".into());
        }
        for id in ids {
            check_skip_id(id)?;
        }
        Ok(Self {
            repo,
            ids: ids.to_vec(),
        })
    }
}

/// The fetch-time object-check settings of one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsckPolicy {
    /// `[sync] fsck_objects` (default `true`).
    pub enabled: bool,
    pub skip: Vec<FsckSkip>,
}

impl Default for FsckPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            skip: Vec::new(),
        }
    }
}

impl FsckPolicy {
    /// The `-c key=value` settings for a fetch of the repo at `repo_path`
    /// (`None`: unknown, so no per-repo downgrades).
    pub fn config(&self, repo_path: Option<&str>) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        let mut out = vec![
            "transfer.fsckObjects=true".to_string(),
            "fetch.fsckObjects=true".to_string(),
        ];
        let mut ids: Vec<&str> = BUILTIN_WARN.to_vec();
        if let Some(p) = repo_path {
            for s in self.skip.iter().filter(|s| s.repo.matches(p)) {
                for id in &s.ids {
                    // Validated at construction; re-checked so nothing
                    // else can ever reach argv.
                    if check_skip_id(id).is_ok() && !ids.contains(&id.as_str()) {
                        ids.push(id);
                    }
                }
            }
        }
        out.extend(ids.into_iter().map(|id| format!("fetch.fsck.{id}=warn")));
        out
    }
}

/// An object check failure read from a failed fetch's stderr: the msg-id
/// and the object id of the first object git reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFault {
    pub msg_id: String,
    pub object: String,
}

/// Classify a failed fetch's stderr (captured under `LC_ALL=C`). It is an
/// object check failure only if git itself (never a `remote:` sideband
/// line, which the host writes) printed both an `error: object <oid>:
/// <msgId>: ...` line and the terminal `fatal: fsck error in packed
/// object` (or `unpacked object`) line; the oid must be hex of a SHA-1 or
/// SHA-256 length and the msg-id must match the grammar. Anything else is
/// `None` (the caller keeps it `Transient`).
pub fn classify(log: &str) -> Option<ObjectFault> {
    let mut fault = None;
    let mut terminal = false;
    for (i, raw) in log.lines().enumerate() {
        let mut line = raw.trim_end_matches('\r');
        // The watchdog prefixes the log with `(<exit status>) `.
        if i == 0
            && line.starts_with('(')
            && let Some((_, rest)) = line.split_once(") ")
        {
            line = rest;
        }
        if matches!(
            line,
            "fatal: fsck error in packed object" | "fatal: fsck error in unpacked object"
        ) {
            terminal = true;
            continue;
        }
        if fault.is_some() {
            continue;
        }
        let Some(rest) = line.strip_prefix("error: object ") else {
            continue;
        };
        let mut parts = rest.splitn(3, ": ");
        let (Some(oid), Some(id)) = (parts.next(), parts.next()) else {
            continue;
        };
        let hex = matches!(oid.len(), 40 | 64)
            && oid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if hex && valid_id(id) {
            fault = Some(ObjectFault {
                msg_id: id.to_string(),
                object: oid.to_string(),
            });
        }
    }
    fault.filter(|_| terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "b029c74687eae65c9a7e506c263bb1224758ec32";

    #[test]
    fn classifies_only_local_complete_reports() {
        let ok = format!(
            "(exit status: 128) error: object {OID}: hasDotgit: contains '.git'\n\
             fatal: fsck error in packed object\nfatal: index-pack failed\n"
        );
        assert_eq!(
            classify(&ok),
            Some(ObjectFault {
                msg_id: "hasDotgit".into(),
                object: OID.into()
            })
        );
        // The other terminal shape git prints (`fetch.unpackLimit=1`).
        let alt = format!(
            "error: object {OID}: duplicateEntries: x\nfatal: fsck error in packed object\n\
             fatal: fetch-pack: invalid index-pack output\n"
        );
        assert_eq!(classify(&alt).unwrap().msg_id, "duplicateEntries");
        for bad in [
            // No terminal line.
            format!("error: object {OID}: hasDotgit: x\nfatal: index-pack failed\n"),
            // Sideband lines are the host's words.
            format!(
                "remote: error: object {OID}: hasDotgit: x\nremote: fatal: fsck error in packed object\n"
            ),
            format!(
                "error: object {OID}: hasDotgit: x\nremote: fatal: fsck error in packed object\n"
            ),
            // Bad oid or id.
            "error: object XYZ: hasDotgit: x\nfatal: fsck error in packed object\n".into(),
            format!("error: object {OID}: has-Dotgit: x\nfatal: fsck error in packed object\n"),
            format!(
                "error: object {}: hasDotgit: x\nfatal: fsck error in packed object\n",
                &OID[..39]
            ),
            "fatal: unable to access 'https://h.example.test/': 500\n".into(),
        ] {
            assert_eq!(classify(&bad), None, "{bad}");
        }
    }

    #[test]
    fn skip_ids_are_a_closed_list() {
        assert!(check_skip_id("duplicateEntries").is_ok());
        assert!(check_skip_id("badTimezone").is_ok());
        assert!(check_skip_id("zeroPaddedFilemode").is_ok());
        for bad in [
            "hasDotgit",
            "hasDotdot",
            "fullPathname",
            "gitmodulesUrl",
            "gitattributesSymlink",
            "badTree",
            "nulInHeader",
            "missingTree",
            "dup=error",
            "",
            "a b",
        ] {
            assert!(check_skip_id(bad).is_err(), "{bad}");
        }
        assert!(check_skip_id(&"a".repeat(65)).is_err());
        assert!(FsckSkip::new("team/**", &[]).is_err());
        assert!(FsckSkip::new("team/[x]", &["duplicateEntries".into()]).is_err());
    }

    #[test]
    fn config_applies_builtins_and_matching_skips() {
        let p = FsckPolicy {
            enabled: true,
            skip: vec![FsckSkip::new("legacy/**", &["duplicateEntries".into()]).unwrap()],
        };
        let c = p.config(Some("legacy/old"));
        assert!(c.contains(&"transfer.fsckObjects=true".to_string()));
        assert!(c.contains(&"fetch.fsckObjects=true".to_string()));
        assert!(c.contains(&"fetch.fsck.badTimezone=warn".to_string()));
        assert!(c.contains(&"fetch.fsck.duplicateEntries=warn".to_string()));
        let other = p.config(Some("team/new"));
        assert!(!other.iter().any(|x| x.contains("duplicateEntries")));
        assert!(
            !p.config(None)
                .iter()
                .any(|x| x.contains("duplicateEntries"))
        );
        let off = FsckPolicy {
            enabled: false,
            skip: vec![],
        };
        assert!(off.config(Some("a")).is_empty());
    }
}

#[cfg(test)]
#[path = "fsck_tests.rs"]
mod fetch_tests;
