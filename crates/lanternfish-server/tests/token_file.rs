//! R46: `lanternfish-server serve --tokens` treats the static token file
//! as hostile input. A file it refuses is named, never quoted: a parse
//! error gives serde_json's category with a line and column, an unusable
//! entry its index with a fixed reason. The token file is read before the
//! index is opened, so these runs need no index.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use lanternfish_server::principal::{MAX_TOKEN_FILE_BYTES, token_hash_hex};

#[path = "support/token_cases.rs"]
mod token_cases;

use token_cases::{Case, MARKER, cases};

fn serve(dir: &Path, tokens: &[u8]) -> std::process::Output {
    let p = dir.join("tokens.json");
    std::fs::write(&p, tokens).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
        .args(["serve", "--listen", "127.0.0.1:0", "--index"])
        .arg(dir.join("no-such-index"))
        .arg("--tokens")
        .arg(p)
        .output()
        .unwrap()
}

#[test]
fn serve_refuses_a_hostile_token_file_without_quoting_it() {
    let d = tempfile::tempdir().unwrap();
    let mut all = cases();
    all.push(Case {
        what: "huge",
        bytes: [vec![b' '; MAX_TOKEN_FILE_BYTES], MARKER.as_bytes().to_vec()].concat(),
        want: "token file: larger than 4194304 bytes",
    });
    for Case { what, bytes, want } in all {
        let out = serve(d.path(), &bytes);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{what}: {stderr}");
        assert!(!stdout.contains(MARKER), "{what}: {stdout}");
        assert!(!stderr.contains(MARKER), "{what}: {stderr}");
        assert!(!stderr.contains("FAKESECRET"), "{what}: {stderr}");
        assert!(stderr.contains(want), "{what}: want {want:?}, got {stderr}");
    }
}

/// The control: a good file passes the token check, and the run then
/// fails on the missing index instead.
#[test]
fn serve_reads_a_good_token_file_then_the_index() {
    let d = tempfile::tempdir().unwrap();
    let good = format!(
        r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"alice","display":"alice@example.test","kind":"user"}}}}]}}"#,
        token_hash_hex("t")
    );
    let out = serve(d.path(), good.as_bytes());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(!stderr.contains("token file"), "{stderr}");
}
