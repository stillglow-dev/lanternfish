//! Review M3 (lane index-robust): the fault seams
//! (`LANTERNFISH_TEST_CRASH_AT`, `LANTERNFISH_TEST_ENOSPC_AT`,
//! `LANTERNFISH_TEST_UPDATE_PAUSE_MS`, `LANTERNFISH_TEST_COUNT_FAULTS`)
//! exist only with the `test-seams` feature. Tests get it through a
//! dev-dependency (this crate's on itself, and lanternfish-daemon's), so
//! the binaries `cargo test` spawns have the seams; any build without test targets
//! (release, dist and image binaries) compiles them out and ignores the
//! variables. A build with test targets (`cargo build --all-targets`)
//! unifies them in: such binaries warn at start
//! (`update::warn_if_test_seams`) and the release build refuses them
//! (`ops/release/check-no-seams.sh`).

use std::process::Command;

/// This test build has the seams (otherwise the crash, ENOSPC and pause
/// tests would test nothing: they also assert the points are reached).
#[test]
fn tests_are_built_with_the_seams() {
    const { assert!(lanternfish_index::update::TEST_SEAMS) };
    // The nav worker hooks too (`tests/nav.rs` crashes and hangs workers).
    const { assert!(lanternfish_nav::supervisor::TEST_SEAMS) };
}

/// The release guard finds every seam in a seamed binary: this test
/// build's `lanternfish` carries both crates' seams, so
/// `ops/release/check-no-seams.sh` must refuse it and name each variable,
/// the nav worker's included.
#[test]
fn the_release_guard_refuses_a_seamed_binary() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let out = Command::new("bash")
        .arg(root.join("ops/release/check-no-seams.sh"))
        .arg(env!("CARGO_BIN_EXE_lanternfish"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a seamed binary passed: {err}");
    for name in [
        "LANTERNFISH_TEST_CRASH_AT",
        "LANTERNFISH_TEST_ENOSPC_AT",
        "LANTERNFISH_TEST_UPDATE_PAUSE_MS",
        "LANTERNFISH_TEST_COUNT_FAULTS",
        "LANTERNFISH_TEST_NAV_WORKER",
    ] {
        assert!(err.contains(name), "{name} not found: {err}");
    }
}

/// No normal (non-dev) dependency edge of any workspace member enables
/// `test-seams`: a build of any binary without test targets compiles the
/// seams out.
#[test]
fn no_default_build_enables_the_seams() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let out = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "tree",
            "--workspace",
            "--offline",
            "-e",
            "normal,build,features",
            "--prefix",
            "none",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "cargo tree: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("lanternfish-index"),
        "cargo tree printed no index: {text}"
    );
    let on: Vec<&str> = text.lines().filter(|l| l.contains("test-seams")).collect();
    assert!(on.is_empty(), "a normal build enables the seams: {on:?}");
    // And the feature is not a default one (index or nav).
    for krate in ["lanternfish-index", "lanternfish-nav"] {
        let manifest =
            std::fs::read_to_string(root.join("crates").join(krate).join("Cargo.toml")).unwrap();
        assert!(
            manifest.contains("test-seams = []"),
            "{krate} declares no test-seams feature"
        );
        assert!(
            !manifest
                .lines()
                .any(|l| l.trim_start().starts_with("default") && l.contains("test-seams")),
            "test-seams is a default feature of {krate}"
        );
    }
}
