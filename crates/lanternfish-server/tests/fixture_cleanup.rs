//! Static fixtures outlive the test. Inspect the directory after libtest exits.
#[path = "support/fixture_dir.rs"]
mod dirs;

use std::process::Command;
use std::sync::OnceLock;

#[test]
fn static_fixture_lifetime() {
    const MARKER: &str = "LF_FIXTURE_CLEANUP_TEST_MARKER";
    if let Some(marker) = std::env::var_os(MARKER) {
        static FIXTURE: OnceLock<tempfile::TempDir> = OnceLock::new();
        let dir = FIXTURE.get_or_init(dirs::static_tempdir);
        std::fs::write(dir.path().join("data"), b"fixture").unwrap();
        std::fs::write(marker, dir.path().as_os_str().as_encoded_bytes()).unwrap();
        return;
    }
    for keep in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("path");
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "static_fixture_lifetime"])
            .env(MARKER, &marker)
            .env_remove("LANTERNFISH_KEEP_FIXTURES");
        if keep {
            child.env("LANTERNFISH_KEEP_FIXTURES", "1");
        }
        assert!(child.status().unwrap().success());
        let path = std::path::PathBuf::from(std::fs::read_to_string(marker).unwrap());
        assert_eq!(
            path.parent(),
            Some(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")))
        );
        assert_eq!(path.exists(), keep);
        if keep {
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}
