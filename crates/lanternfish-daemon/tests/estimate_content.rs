//! The content estimate from fetched mirrors ([`estimate::mirror_content`]):
//! on a fixture mirror with every skip class, it equals the bytes of the
//! `content.bin` a real index build writes from the same manifest and rules,
//! it reads the mirror without changing it, and its text says what it counts.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{
    DEFAULT_MAX_CONTENT_BYTES, Engine, HashAlgo, Manifest, RefEntry, RepoEntry, SkipRules,
};
use lanternfish_daemon::estimate;

/// One commit for `git fast-import`: `(mode, path, content)` entries,
/// replacing the whole tree, optionally on top of mark `from`.
fn commit(
    stream: &mut Vec<u8>,
    refname: &str,
    mark: u32,
    from: Option<u32>,
    files: &[(&str, &str, &[u8])],
) {
    let msg = format!("commit {mark}\n");
    stream.extend_from_slice(
        format!(
            "commit {refname}\nmark :{mark}\ncommitter Fixture <fixture@example.invalid> \
             1700000000 +0000\ndata {}\n{msg}",
            msg.len()
        )
        .as_bytes(),
    );
    if let Some(f) = from {
        stream.extend_from_slice(format!("from :{f}\n").as_bytes());
    }
    stream.extend_from_slice(b"deleteall\n");
    for (mode, path, data) in files {
        if *mode == "160000" {
            // A gitlink names a commit id, not inline data.
            let id = std::str::from_utf8(data).unwrap();
            stream.extend_from_slice(format!("M 160000 {id} {path}\n").as_bytes());
        } else {
            stream.extend_from_slice(
                format!("M {mode} inline {path}\ndata {}\n", data.len()).as_bytes(),
            );
            stream.extend_from_slice(data);
            stream.push(b'\n');
        }
    }
    stream.push(b'\n');
}

fn rev(dir: &Path, spec: &str) -> String {
    let out = git_cmd(dir).args(["rev-parse", spec]).output().unwrap();
    assert!(out.status.success(), "rev-parse {spec}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Every file under `dir` with its length and modification time.
fn tree_state(dir: &Path) -> BTreeMap<PathBuf, (u64, SystemTime)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let md = std::fs::symlink_metadata(e.path()).unwrap();
            if md.is_dir() {
                stack.push(e.path());
            }
            out.insert(e.path(), (md.len(), md.modified().unwrap()));
        }
    }
    out
}

fn find(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == name) {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn estimate_mirror_content_equals_the_built_content_bin() {
    let tmp = tempfile::tempdir().unwrap();
    let mirror = tmp.path().join("fixture.git");
    let status = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(&mirror)
        .status()
        .unwrap();
    assert!(status.success(), "git init");

    let cap = DEFAULT_MAX_CONTENT_BYTES as usize;
    let text: &[u8] = b"fn main() { println!(\"shared\"); }\n";
    // A NUL inside the first 8 KiB: binary, left out.
    let mut bin_early = vec![b'x'; 9000];
    bin_early[100] = 0;
    // A NUL only after the first 8 KiB: indexed.
    let mut bin_late = vec![b'y'; 9000];
    bin_late[8500] = 0;
    // Exactly the cap: indexed; one byte over: path-only.
    let exact = vec![b'e'; cap];
    let over = vec![b'o'; cap + 1];
    let lfs: &[u8] = b"version https://git-lfs.github.com/spec/v1\n\
        oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
        size 12345\n";
    let history_only: &[u8] = b"only in an old commit, at no tip\n";
    let dev_only: &[u8] = b"only on dev\n";
    let gitlink = "1234567890abcdef1234567890abcdef12345678";

    let mut s = Vec::new();
    commit(
        &mut s,
        "refs/heads/main",
        1,
        None,
        &[
            ("100644", "old.txt", history_only),
            ("100644", "a.txt", text),
        ],
    );
    let main_files: Vec<(&str, &str, &[u8])> = vec![
        ("100644", "a.txt", text),
        // The same blob at a second path.
        ("100755", "bin/copy.sh", text),
        ("100644", "bin_early.dat", &bin_early),
        ("100644", "bin_late.dat", &bin_late),
        ("100644", "exact.txt", &exact),
        ("100644", "over.txt", &over),
        ("100644", "big.lfs", lfs),
        ("120000", "link", b"a.txt"),
        ("160000", "sub", gitlink.as_bytes()),
    ];
    commit(&mut s, "refs/heads/main", 2, Some(1), &main_files);
    // A second ref sharing every blob of main, plus one of its own.
    let mut dev_files = main_files.clone();
    dev_files.push(("100644", "dev.txt", dev_only));
    commit(&mut s, "refs/heads/dev", 3, Some(2), &dev_files);
    let mut child = git_cmd(&mirror)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&s).unwrap();
    assert!(child.wait().unwrap().success(), "git fast-import");

    let refs = ["refs/heads/dev", "refs/heads/main"]
        .iter()
        .map(|r| RefEntry {
            name: (*r).to_owned(),
            commit: rev(&mirror, r),
            root_tree: rev(&mirror, &format!("{r}^{{tree}}")),
        })
        .collect();
    let manifest = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: "fixtures/estimate".into(),
            host: "fixtures.local".into(),
            clone_url: "file:///nowhere".into(),
            mirror_path: mirror.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs,
        }],
    };
    manifest.validate().unwrap();
    let rules = SkipRules::with_max_content_bytes(DEFAULT_MAX_CONTENT_BYTES).unwrap();

    // The estimate, with the mirror checked unchanged around it.
    let before = tree_state(&mirror);
    let est = estimate::mirror_content(&manifest, &rules).unwrap();
    assert_eq!(
        tree_state(&mirror),
        before,
        "the estimate changed the mirror"
    );

    // An independent oracle: the blobs the rules index, each once.
    let want = (text.len() + bin_late.len() + exact.len() + dev_only.len()) as u64;
    assert_eq!(est.content_bytes, want, "estimate against the hand count");
    assert_eq!(est.unique_blobs, 4);

    // The real index of the same manifest under the same rules.
    let index_dir = tmp.path().join("index");
    std::fs::create_dir(&index_dir).unwrap();
    let mut engine = lanternfish_index::SpikeEngine::legacy_d2().with_rules(rules.clone());
    engine.index(&manifest, &index_dir).unwrap();
    let content = find(&index_dir, lanternfish_index::format::CONTENT_FILE);
    assert_eq!(content.len(), 1, "one content file: {content:?}");
    let built = std::fs::metadata(&content[0]).unwrap().len();
    assert_eq!(est.content_bytes, built, "estimate against content.bin");

    // What it counts and leaves out, in words.
    assert_eq!(est.refs, 2);
    assert_eq!(est.repos, 1);
    assert_eq!(est.files, 19);
    let t = est.text();
    for want in [
        &format!("index content (content.bin): {built} bytes"),
        "unique blobs of the kept refs' tip trees (2 refs in 1 repos, 19 files)",
        "regular files only",
        &format!("at most {DEFAULT_MAX_CONTENT_BYTES} bytes each"),
        "without a NUL byte in the first 8192 bytes",
        "LFS pointers left out",
        "not counted: blobs only in history, lanternfish.idx",
        "binary 2",
        "too_large 2",
        "lfs_pointer 2",
        "symlink 2",
        "submodule 2",
    ] {
        assert!(t.contains(want), "{want:?} not in:\n{t}");
    }
}

/// The CLI (`estimate --manifest`) applies the config's content rules: its
/// `content` equals the library's `mirror_content` under
/// `Config::content_rules()`, and a lower `max_content_bytes` in the config
/// lowers it (a CLI that used default rules would give the same figure
/// for both configs).
#[test]
fn the_cli_estimate_applies_the_configs_content_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mirror = d.join("fixture.git");
    assert!(
        hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&mirror)
            .status()
            .unwrap()
            .success()
    );
    let small = vec![b's'; 300];
    let large = vec![b'l'; 5000];
    let mut s = Vec::new();
    commit(
        &mut s,
        "refs/heads/main",
        1,
        None,
        &[
            ("100644", "small.txt", &small),
            ("100644", "large.txt", &large),
        ],
    );
    let mut child = git_cmd(&mirror)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&s).unwrap();
    assert!(child.wait().unwrap().success(), "git fast-import");
    let manifest = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: "fixtures/cli".into(),
            host: "fixtures.local".into(),
            clone_url: "file:///nowhere".into(),
            mirror_path: mirror.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit: rev(&mirror, "refs/heads/main"),
                root_tree: rev(&mirror, "refs/heads/main^{tree}"),
            }],
        }],
    };
    manifest.validate().unwrap();
    let mpath = d.join("manifest.json");
    manifest.save(&mpath).unwrap();
    let inventory = d.join("repos.json");
    std::fs::write(
        &inventory,
        r#"{"pagelen":100,"page":1,"size":1,"values":[{"type":"repository",
        "uuid":"{c0000000-0000-4000-8000-000000000001}","full_name":"acme/r1",
        "is_private":true}]}"#,
    )
    .unwrap();

    let config_for = |name: &str, index: &str| -> PathBuf {
        let secret = d.join("secret");
        std::fs::write(&secret, "lfsecret\n").unwrap();
        std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let tokens = d.join("tokens.json");
        std::fs::write(&tokens, "{\"tokens\":[]}").unwrap();
        std::fs::set_permissions(&tokens, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let p = d.join(name);
        std::fs::write(
            &p,
            format!(
                r#"data_dir = "{data}"
roles = ["sync"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
repo_sweep_interval_s = 300

{index}

[[host]]
id = "bbc"
kind = "bbc"
base_url = "https://api.bbc.example.test"

[host.sync_identity]
cred_kind = "api_token"
secret = "file:{secret}"

[host.bbc]
workspaces = ["acme"]
git_base = "https://api.bbc.example.test"

[[host.bbc.user_token]]
account = "{{a1000000-0000-4000-8000-0000000000a1}}"
secret = "file:{secret}"

[[principal]]
id = "alice"
links = {{ bbc = {{ id = "{{a1000000-0000-4000-8000-0000000000a1}}" }} }}
"#,
                data = d.join("data").display(),
                tokens = tokens.display(),
                secret = secret.display(),
            ),
        )
        .unwrap();
        p
    };
    let cli = |cfg: &Path| -> u64 {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
            .args(["estimate", "--json", "--config"])
            .arg(cfg)
            .arg("--inventory")
            .arg(&inventory)
            .arg("--manifest")
            .arg(&mpath)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["content"]["content_bytes"].as_u64().unwrap()
    };
    let lib = |cfg: &Path| -> u64 {
        let c = lanternfish_daemon::config::Config::load_without_secrets(cfg).unwrap();
        estimate::mirror_content(&manifest, &c.content_rules().unwrap())
            .unwrap()
            .content_bytes
    };

    let default_cfg = config_for("default.toml", "");
    let capped_cfg = config_for("capped.toml", "[index]\nmax_content_bytes = 1000\n");
    assert_eq!(cli(&default_cfg), (small.len() + large.len()) as u64);
    assert_eq!(cli(&default_cfg), lib(&default_cfg));
    assert_eq!(
        cli(&capped_cfg),
        small.len() as u64,
        "the cap reaches the CLI"
    );
    assert_eq!(cli(&capped_cfg), lib(&capped_cfg));
}
