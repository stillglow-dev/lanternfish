//! What a git we killed left, with a fake git that is stopped at a chosen
//! place. In a test binary of its own: the fake is pinned for the whole
//! process.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use lanternfish_corpus::mirror::{Caps, MirrorOptions, RefFetchOutcome, write_commit_graph};

/// Takes the chain lock, then puts the mirror over the cap: the kill always
/// finds the lock. In `outside.git` a helper with a session of its own lives
/// on (until the test's directory goes), in `nolock.git` too, where git has let
/// its lock go. In `exits.git` git fails by itself, and the lock is another's.
const FAKE: &str = r#"#!/bin/sh
for a; do [ "$p" = --git-dir ] && d=$a; p=$a; done
g=$d/objects/info/commit-graphs
mkdir -p "$g"
: >"$g/commit-graph-chain.lock"
case $d in *exits.git) exit 1 ;; *outside.git | *nolock.git)
    perl -MPOSIX -e 'my $f = shift; POSIX::setsid(); open F, ">$f"; close F;
        for (1..3000) { last unless -e $f; select undef, undef, undef, 0.02 }' "$d/helper" &
    until [ -e "$d/helper" ]; do sleep 0.01; done ;;
esac
case $d in *nolock.git) rm "$g/commit-graph-chain.lock" ;; esac
head -c 100000 /dev/zero >"$g/tmp_graph_Ab12Cd"
exec sleep 60
"#;

fn pin_fake(root: &Path) {
    let fake = root.join("fake-git");
    std::fs::write(&fake, FAKE).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    lanternfish_core::git::pin_git_binary(&fake).unwrap();
}

/// A commit-graph write we killed: what it left goes only when all it
/// started has ended and the lease is still held.
#[test]
fn a_killed_graph_write_is_cleaned_only_when_all_has_ended_under_the_lease() {
    let root = tempfile::tempdir().unwrap();
    pin_fake(root.path());
    let caps = Caps {
        max_pack_bytes: 1000,
        max_blobs: u64::MAX,
    };
    let mut opts = MirrorOptions::new(root.path(), root.path());
    opts.poll_interval = Duration::from_millis(5);
    for (name, leased, cleaned) in [
        ("exits.git", true, false),
        ("plain.git", true, true),
        ("outside.git", true, false),
        ("nolock.git", true, false),
        ("lost.git", false, false),
    ] {
        let dir = root.path().join(name);
        std::fs::create_dir_all(dir.join("objects/info")).unwrap();
        let log = root.path().join("log");
        let limit = Duration::from_secs(50);
        let got = write_commit_graph(&dir, caps, &opts, limit, &log, &|| leased).unwrap();
        let exits = name == "exits.git";
        let over = matches!(got, RefFetchOutcome::OverCap(_));
        assert_eq!(over, !exits, "{got:?}");
        // A wait to the bound is in the reason, which the caller logs.
        let helper = ["outside.git", "nolock.git"].contains(&name);
        assert_eq!(format!("{got:?}").contains("waited 5."), helper, "{got:?}");
        let graphs = dir.join("objects/info/commit-graphs");
        for left in ["commit-graph-chain.lock", "tmp_graph_Ab12Cd"] {
            let lock = left.ends_with(".lock");
            let written = if lock { name != "nolock.git" } else { !exits };
            let there = graphs.join(left).exists();
            assert_eq!(there, written && !cleaned, "{name}: {left}");
        }
    }
}
