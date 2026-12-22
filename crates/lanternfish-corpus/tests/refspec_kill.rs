//! A git that does not take its refspecs is not left running. In a test
//! binary of its own: the fake git is pinned for the whole process.

use std::os::unix::fs::PermissionsExt;

use lanternfish_corpus::mirror::{Caps, MirrorOptions, fetch_refs};

#[test]
fn a_git_that_does_not_read_its_refspecs_is_killed() {
    let root = tempfile::tempdir().unwrap();
    let fake = root.path().join("fake-git");
    let script = "#!/bin/sh\necho $$ >\"$0.pid\"\nexec 0<&-\nexec sleep 60\n";
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    lanternfish_core::git::pin_git_binary(&fake).unwrap();

    let caps = Caps {
        max_pack_bytes: 1000,
        max_blobs: u64::MAX,
    };
    let opts = MirrorOptions::new(root.path(), root.path());
    // More than a pipe holds: the write waits until git closes its end.
    let refs = vec!["+refs/heads/main:refs/heads/main".to_owned(); 10_000];
    let log = root.path().join("log");
    let e = fetch_refs(root.path(), "x", &refs, caps, &opts, &[], &log).unwrap_err();
    assert!(e.to_string().contains("writing refspecs"), "{e:#}");
    let pid = std::fs::read_to_string(root.path().join("fake-git.pid")).unwrap();
    // SAFETY: signal 0 sends nothing; no memory is touched.
    #[allow(unsafe_code)]
    let r = unsafe { libc::kill(pid.trim().parse().unwrap(), 0) };
    assert_eq!(r, -1, "git is still running");
}
