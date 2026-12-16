//! The test git helper must not let git start background maintenance.
//!
//! Since git 2.5x, `git commit` runs `git maintenance run --auto --detach`,
//! which creates `objects/maintenance.lock` (and may repack) while a test
//! copies or clones the repository. This pins that the shared `corpus::git`
//! helper turns it off, so a corpus build leaves no maintenance lock behind.

#[path = "support/corpus.rs"]
mod corpus;

#[test]
fn commits_made_by_the_helper_leave_no_maintenance_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let w = tmp.path();
    corpus::git(w, &["init", "-q"]);
    for i in 0..20 {
        std::fs::write(w.join("f"), i.to_string()).unwrap();
        corpus::git(w, &["add", "-A"]);
        corpus::git(w, &["commit", "-qm", "c"]);
        assert!(
            !w.join(".git/objects/maintenance.lock").exists(),
            "commit {i} started background maintenance"
        );
    }
}
