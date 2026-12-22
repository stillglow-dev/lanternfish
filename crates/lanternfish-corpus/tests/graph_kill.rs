//! A commit-graph write we killed: what it left goes only when its whole
//! process group has ended and the lease is still held. In a test binary of
//! its own: the fake git is pinned for the whole process.

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use lanternfish_corpus::mirror::{
    Caps, KILL_WAIT, MirrorOptions, RefFetchOutcome, write_commit_graph_leased,
};

#[test]
fn a_killed_graph_write_is_cleaned_only_when_its_group_ended_under_the_lease() {
    let root = tempfile::tempdir().unwrap();
    // Takes the chain lock, then puts the mirror over the cap: the kill
    // always finds the lock.
    let fake = root.path().join("fake-git");
    std::fs::write(
        &fake,
        "#!/bin/sh\nfor a; do case \"$a\" in --git-dir=*) d=${a#--git-dir=} ;; esac\n\
         [ \"$p\" = --git-dir ] && d=$a\np=$a\ndone\n\
         g=$d/objects/info/commit-graphs\nmkdir -p \"$g\"\n: >\"$g/commit-graph-chain.lock\"\n\
         head -c 100000 /dev/zero >\"$g/tmp_graph_Ab12Cd\"\nexec sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    lanternfish_core::git::pin_git_binary(&fake).unwrap();

    let caps = Caps {
        max_pack_bytes: 1000,
        max_blobs: u64::MAX,
    };
    for (n, (kill_wait, leased, cleaned)) in [
        (KILL_WAIT, true, true),
        (Duration::ZERO, true, false),
        (KILL_WAIT, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = root.path().join(format!("{n}.git"));
        std::fs::create_dir_all(dir.join("objects/info")).unwrap();
        let mut opts = MirrorOptions::new(root.path(), root.path());
        opts.poll_interval = Duration::from_millis(5);
        opts.kill_wait = kill_wait;
        let log = root.path().join("log");
        let got =
            write_commit_graph_leased(&dir, caps, &opts, Duration::from_secs(50), &log, &|| leased)
                .unwrap();
        assert!(matches!(got, RefFetchOutcome::OverCap(_)), "{got:?}");
        let graphs = dir.join("objects/info/commit-graphs");
        for left in ["commit-graph-chain.lock", "tmp_graph_Ab12Cd"] {
            assert_eq!(graphs.join(left).exists(), !cleaned, "case {n}: {left}");
        }
    }
}
