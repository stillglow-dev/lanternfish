//! A commit-graph write killed at the fetch deadline is cleaned up only
//! while the fetcher holds the mirror's lease. In a test binary of its own:
//! the fake git is pinned for the whole process.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use lanternfish_scm::fetch::{FetchOutcome, FetcherConfig, HardenedFetcher, RefFetcher};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey};

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd: Command = lanternfish_core::git::git_cmd(dir);
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "Fixture")
            .env(format!("GIT_{who}_EMAIL"), "fixture@example.test");
    }
    let out = cmd
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn a_graph_write_killed_at_the_deadline_is_cleaned_only_under_the_lease() {
    let root = tempfile::tempdir().unwrap();
    // The real git, but `commit-graph` takes the chain lock and hangs.
    let fake = root.path().join("fake-git");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' commit-graph '*) ;; *) exec '{}' \"$@\" ;; esac\n\
             for a; do case \"$a\" in --git-dir=*) d=${{a#--git-dir=}} ;; esac\n\
             [ \"$p\" = --git-dir ] && d=$a\np=$a\ndone\n\
             g=$d/objects/info/commit-graphs\nmkdir -p \"$g\"\n\
             : >\"$g/commit-graph-chain.lock\"\nexec sleep 60\n",
            lanternfish_core::git::git_binary().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    lanternfish_core::git::pin_git_binary(&fake).unwrap();

    let remote = root.path().join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    let tree = git(&remote, &["mktree"]);
    let commit = git(&remote, &["commit-tree", &tree, "-m", "c"]);
    git(&remote, &["update-ref", "refs/heads/main", &commit]);

    let mut opts = GitOptions::new(root.path().join("tmp"));
    opts.extra_config.push("protocol.file.allow=always".into());
    opts.fetch_deadline = Duration::from_secs(5);
    let mut cfg = FetcherConfig::new(root.path().join("mirrors"), opts);
    cfg.commit_graph_v2 = true;
    let f = HardenedFetcher::new(cfg);
    let run = |name: &str, leased: bool| {
        let key = RepoKey::new(
            HostId::new("plain").unwrap(),
            HostRepoId::new(name).unwrap(),
        );
        let m = f.ensure_mirror(&key).unwrap();
        let _l = leased.then(|| f.lock(&m).unwrap());
        let url = format!("file://{}", remote.display());
        let refs = ["refs/heads/main".to_owned()];
        let got = f.fetch_refs(&m, &url, &refs, &GitCred::none(), u64::MAX);
        assert_eq!(got.unwrap(), FetchOutcome::Done);
        // The directory shows that the write had begun.
        let graphs = m.dir.join("objects/info/commit-graphs");
        assert!(graphs.is_dir());
        assert_eq!(graphs.join("commit-graph-chain.lock").exists(), !leased);
    };
    std::thread::scope(|s| {
        s.spawn(|| run("leased", true));
        s.spawn(|| run("not", false));
    });
    assert_eq!(f.graph_writes.counts(), (0, 2));
}
