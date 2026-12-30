//! The directory index store: the layout, the manifest, what waits, what is
//! said and what is never read.

use std::fs;
use std::path::PathBuf;

use lanternfish_nav::scip_store::{
    Commit, DirStore, Found, MANIFEST, MARKER, MAX_COMMIT_ENTRIES, MAX_COMMIT_INDEXES,
    MAX_MANIFEST_BYTES, StoreError, Wait,
};
use serde_json::{Value, json};

const C1: &str = "0123456789abcdef0123456789abcdef01234567";
const C2: &str = "fedcba9876543210fedcba9876543210fedcba98";
const R: &str = "h/acme/api";

/// A store with its marker.
fn store() -> (tempfile::TempDir, DirStore) {
    let dir = tempfile::tempdir().unwrap();
    let s = DirStore::new(dir.path().join("store"));
    fs::create_dir(s.root()).unwrap();
    fs::write(s.root().join(MARKER), b"").unwrap();
    (dir, s)
}

fn dir_of(s: &DirStore, repo: &str, commit: &str) -> PathBuf {
    s.root()
        .join(repo.replace('%', "%25").replace('/', "%2F"))
        .join(commit)
}

/// The entry of a file of `bytes` bytes. The hash is not checked here.
fn entry(name: &str, bytes: usize) -> Value {
    json!({"name": name, "bytes": bytes, "sha256": "0f".repeat(32), "root": ""})
}

fn manifest(repo: &str, commit: &str, indexes: &[Value]) -> Value {
    json!({"format": 1, "repo": repo, "commit": commit, "indexes": indexes})
}

/// Write a commit's files and a manifest that lists them.
fn put(s: &DirStore, repo: &str, commit: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = dir_of(s, repo, commit);
    fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap();
    }
    let listed: Vec<_> = files.iter().map(|(n, b)| entry(n, b.len())).collect();
    write_manifest(&dir, &manifest(repo, commit, &listed));
    dir
}

fn write_manifest(dir: &std::path::Path, m: &Value) {
    fs::write(dir.join(MANIFEST), m.to_string()).unwrap();
}

fn ready(s: &DirStore, repo: &str, commit: &str) -> Commit {
    match s.commit(repo, commit).unwrap() {
        Found::Ready(c) => c,
        other => panic!("{other:?}"),
    }
}

fn is_none(s: &DirStore, repo: &str, commit: &str) -> bool {
    matches!(s.commit(repo, commit).unwrap(), Found::None)
}

fn waits(s: &DirStore, repo: &str, commit: &str) -> Wait {
    match s.commit(repo, commit).unwrap() {
        Found::Waiting(w) => w,
        other => panic!("{other:?}"),
    }
}

fn is_bad(w: Wait) -> bool {
    matches!(w, Wait::BadManifest(_))
}

#[test]
fn a_commits_indexes_are_listed_by_name_and_read_whole() {
    let (_d, s) = store();
    let files: &[(&str, &[u8])] = &[("b-go.scip", b"go index"), ("a-ts.scip", b"ts")];
    let dir = put(&s, R, C1, files);
    // A file of another kind is no matter.
    fs::write(dir.join("notes.txt"), b"not an index").unwrap();
    put(&s, R, C2, &[("other.scip", b"another commit")]);
    put(&s, "h/acme/lib", C1, &[("lib.scip", b"another repo")]);
    let c = ready(&s, R, C1);
    let got: Vec<_> = c.indexes().map(|i| (i.name.as_str(), i.bytes)).collect();
    assert_eq!(got, [("a-ts.scip", 2), ("b-go.scip", 8)]);
    assert_eq!(c.indexes().next().unwrap().sha256, [0x0f; 32]);
    assert_eq!(c.read("b-go.scip").unwrap().unwrap(), b"go index");
    assert!(c.read("other.scip").is_err());
}

#[test]
fn no_directory_is_no_index_and_not_an_error() {
    let (_d, s) = store();
    put(&s, R, C2, &[("x.scip", b"x")]);
    assert!(is_none(&s, "h/acme/nothere", C1));
    assert!(is_none(&s, R, C1));
    // A file where a directory is laid out.
    fs::create_dir(s.root().join("file")).unwrap();
    fs::write(s.root().join("file").join(C1), b"named like a commit").unwrap();
    assert!(is_none(&s, "file", C1));
    // A SHA-256 commit id is one.
    assert!(is_none(&s, R, &format!("{C1}{}", &C2[..24])));
}

/// A store that is not there (a mount that failed, a path with a typing
/// error) is not a store without an index.
#[test]
fn an_empty_store_root_is_unavailable_and_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let s = DirStore::new(dir.path().join("store"));
    let err = || s.commit(R, C1).unwrap_err();
    assert_eq!(err(), StoreError::Unavailable);
    fs::write(s.root(), b"a file").unwrap();
    assert!(matches!(err(), StoreError::Io(_)));
    fs::remove_file(s.root()).unwrap();
    fs::create_dir(s.root()).unwrap();
    assert_eq!(err(), StoreError::Unavailable);
    // Whatever else is there.
    put(&s, R, C1, &[("x.scip", b"x")]);
    assert_eq!(err(), StoreError::Unavailable);
    fs::write(s.root().join(MARKER), b"").unwrap();
    ready(&s, R, C1);
}

#[test]
fn names_that_cannot_be_a_store_path_are_refused() {
    let (_d, s) = store();
    for repo in [
        "", "/abs", "a//b", "a/../b", "..", ".", "a/./b", "a/b/", "a\\b", "a/b\nc", "a/\0",
    ] {
        let e = s.commit(repo, C1).unwrap_err();
        assert_eq!(e, StoreError::BadName("repo id"), "{repo:?}");
    }
    let upper = C1.to_uppercase();
    for commit in [
        "",
        "abc",
        "main",
        &C1[..39],
        upper.as_str(),
        "../../../../../../../../../../etc/passwd000",
        &format!("{C1}0"),
    ] {
        let e = s.commit(R, commit).unwrap_err();
        assert_eq!(e, StoreError::BadName("commit id"), "{commit:?}");
    }
    // As long as a directory name may be, once encoded.
    let fits = format!("a/{}", "b".repeat(251));
    put(&s, &fits, C1, &[("x.scip", b"x")]);
    ready(&s, &fits, C1);
    let e = s.commit(&format!("{fits}b"), C1).unwrap_err();
    assert_eq!(e, StoreError::NameTooLong);
}

/// Whoever writes the directory of `a` does not write for `a/b`, and an id
/// that looks like an encoded one is another id.
#[test]
fn a_nested_repository_id_is_not_served_from_its_parents_directory() {
    let (_d, s) = store();
    let nested = s.root().join("a/b").join(C1);
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("x.scip"), b"x").unwrap();
    write_manifest(&nested, &manifest("a/b", C1, &[entry("x.scip", 1)]));
    assert!(is_none(&s, "a/b", C1));
    put(&s, "a/b", C1, &[("x.scip", b"x")]);
    ready(&s, "a/b", C1);
    assert!(is_none(&s, "a%2Fb", C1));
    assert!(s.root().join("a%2Fb").is_dir());
}

#[test]
fn a_manifest_for_another_repository_or_commit_is_refused() {
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("x.scip", b"x")]);
    let x = [entry("x.scip", 1)];
    for (repo, commit) in [
        ("h/acme/lib", C1),
        ("h/Acme/api", C1),
        ("h/acme/api/", C1),
        (R, C2),
        (R, &C1.to_uppercase()),
        (R, &C1[..12]),
    ] {
        write_manifest(&dir, &manifest(repo, commit, &x));
        assert!(is_bad(waits(&s, R, C1)), "{repo} {commit}");
    }
    write_manifest(&dir, &manifest(R, C1, &x));
    ready(&s, R, C1);
}

#[test]
fn a_manifest_name_with_a_separator_reads_nothing() {
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("x.scip", b"x")]);
    put(&s, R, C2, &[("x.scip", b"x")]);
    let long = format!("{}.scip", "n".repeat(251));
    for name in [
        &format!("../{C2}/x.scip"),
        "./x.scip",
        "/x.scip",
        "a\\x.scip",
        "x\n.scip",
        "x.scip/",
        "x.txt",
        "..",
        "",
        long.as_str(),
    ] {
        let m = manifest(R, C1, &[entry("x.scip", 1), entry(name, 1)]);
        write_manifest(&dir, &m);
        assert!(is_bad(waits(&s, R, C1)), "{name:?}");
    }
}

#[test]
fn a_manifest_that_breaks_a_rule_is_refused() {
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("x.scip", b"x")]);
    let good = manifest(R, C1, &[entry("x.scip", 1)]);
    let with = |at: &str, v: Value| {
        let mut m = good.clone();
        *m.pointer_mut(at).unwrap() = v;
        m
    };
    let long_root = "r".repeat(4097);
    let mut bad = vec![
        with("/format", json!(2)),
        with("/format", json!("1")),
        with("/indexes", json!([entry("x.scip", 1), entry("x.scip", 1)])),
        with("/indexes/0/bytes", json!(-1)),
        with("/indexes/0/sha256", json!("0f")),
        with("/indexes/0/sha256", json!("0F".repeat(32))),
        with("/indexes/0/sha256", json!("0g".repeat(32))),
        json!([good.clone()]),
        json!({}),
    ];
    for root in [
        "/", "/a", "a/", "a//b", ".", "./a", "a/..", "../a", "a\nb", "a\u{85}b", &long_root,
    ] {
        bad.push(with("/indexes/0/root", json!(root)));
    }
    let mut extra = good.clone();
    extra["later"] = json!(1);
    bad.push(extra);
    for m in bad {
        write_manifest(&dir, &m);
        assert!(is_bad(waits(&s, R, C1)), "{m}");
    }
    for root in ["", "a", "services/api", "a b/..c"] {
        write_manifest(&dir, &with("/indexes/0/root", json!(root)));
        assert_eq!(ready(&s, R, C1).indexes().next().unwrap().root, root);
    }
    // Its size is bounded, and it is one JSON value.
    let mut text = good.to_string();
    text.push_str(&" ".repeat(MAX_MANIFEST_BYTES as usize - text.len()));
    fs::write(dir.join(MANIFEST), &text).unwrap();
    ready(&s, R, C1);
    fs::write(dir.join(MANIFEST), text + " ").unwrap();
    assert!(is_bad(waits(&s, R, C1)));
    fs::write(dir.join(MANIFEST), format!("{good}{good}")).unwrap();
    assert!(is_bad(waits(&s, R, C1)));
    fs::remove_file(dir.join(MANIFEST)).unwrap();
    assert_eq!(waits(&s, R, C1), Wait::NoManifest);
}

#[test]
fn a_listed_file_that_is_missing_or_of_another_size_makes_the_commit_wait() {
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("a.scip", b"aa"), ("b.scip", b"bb")]);
    let c = ready(&s, R, C1);
    // Cut or grown, after the listing or before it.
    for now in [&b"b"[..], b"bbb"] {
        fs::write(dir.join("b.scip"), now).unwrap();
        assert_eq!(c.read("b.scip").unwrap(), None);
        assert_eq!(waits(&s, R, C1), Wait::NotWhole);
    }
    fs::remove_file(dir.join("b.scip")).unwrap();
    assert_eq!(c.read("b.scip").unwrap(), None);
    assert_eq!(waits(&s, R, C1), Wait::NotWhole);
    // A directory of that name.
    fs::create_dir(dir.join("b.scip")).unwrap();
    assert_eq!(waits(&s, R, C1), Wait::NotWhole);
}

#[test]
fn an_unlisted_scip_file_makes_the_commit_wait() {
    use std::os::unix::ffi::OsStrExt;
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("a.scip", b"aa")]);
    let not_utf8 = std::ffi::OsStr::from_bytes(b"\xff.scip");
    let mut names = vec![dir.join("b.scip")];
    // Where a file system takes such a name.
    if fs::write(dir.join(not_utf8), b"b").is_ok() {
        fs::remove_file(dir.join(not_utf8)).unwrap();
        names.push(dir.join(not_utf8));
    }
    for name in names {
        fs::write(&name, b"b").unwrap();
        assert_eq!(waits(&s, R, C1), Wait::Unlisted);
        fs::remove_file(&name).unwrap();
        ready(&s, R, C1);
    }
}

#[test]
fn symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let (d, s) = store();
    // A whole commit directory, elsewhere.
    let (_e, other) = store();
    let whole = put(&other, "h/x", C1, &[("x.scip", b"outside")]);
    // A repository's directory that is a link, and a commit's.
    symlink(whole.parent().unwrap(), s.root().join("h%2Fx")).unwrap();
    assert!(is_none(&s, "h/x", C1));
    fs::remove_file(s.root().join("h%2Fx")).unwrap();
    fs::create_dir(s.root().join("h%2Fx")).unwrap();
    symlink(&whole, dir_of(&s, "h/x", C1)).unwrap();
    assert!(is_none(&s, "h/x", C1));
    // An index that is a link, to a file of the listed size.
    let dir = put(&s, R, C1, &[("x.scip", b"inside!")]);
    fs::remove_file(dir.join("x.scip")).unwrap();
    symlink(whole.join("x.scip"), dir.join("x.scip")).unwrap();
    assert_eq!(waits(&s, R, C1), Wait::NotWhole);
    // A manifest that is one.
    let dir = put(&s, R, C2, &[("x.scip", b"x")]);
    fs::rename(dir.join(MANIFEST), d.path().join("m")).unwrap();
    symlink(d.path().join("m"), dir.join(MANIFEST)).unwrap();
    assert!(is_bad(waits(&s, R, C2)));
    // A marker that is one.
    fs::remove_file(s.root().join(MARKER)).unwrap();
    symlink(d.path().join("m"), s.root().join(MARKER)).unwrap();
    assert_eq!(s.commit(R, C1).unwrap_err(), StoreError::Unavailable);
}

fn mkfifo(path: &std::path::Path) {
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// What a name stands for may change after the listing: a link in its place
/// is not followed, and a FIFO does not hold the reader.
#[test]
fn an_entry_replaced_after_the_listing_is_not_followed() {
    use std::os::unix::fs::symlink;
    let (d, s) = store();
    let outside = d.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("x.scip"), b"outsid").unwrap();
    let dir = dir_of(&s, R, C1);
    let listed = || {
        let _ = fs::remove_file(&dir);
        let _ = fs::remove_dir_all(&dir);
        put(&s, R, C1, &[("x.scip", b"inside")]);
        let c = ready(&s, R, C1);
        assert_eq!(c.read("x.scip").unwrap().unwrap(), b"inside");
        c
    };
    // The commit's directory becomes a link: what was opened is read.
    let c = listed();
    fs::rename(&dir, d.path().join("moved")).unwrap();
    symlink(&outside, &dir).unwrap();
    assert_eq!(c.read("x.scip").unwrap().unwrap(), b"inside");
    assert!(is_none(&s, R, C1));
    // The file becomes a link.
    let c = listed();
    fs::remove_file(dir.join("x.scip")).unwrap();
    symlink(outside.join("x.scip"), dir.join("x.scip")).unwrap();
    assert_eq!(c.read("x.scip").unwrap(), None);
    // The file becomes a FIFO that nobody writes to.
    let c = listed();
    fs::remove_file(dir.join("x.scip")).unwrap();
    mkfifo(&dir.join("x.scip"));
    assert_eq!(c.read("x.scip").unwrap(), None);
    assert_eq!(waits(&s, R, C1), Wait::NotWhole);
    // So does the manifest.
    listed();
    fs::remove_file(dir.join(MANIFEST)).unwrap();
    mkfifo(&dir.join(MANIFEST));
    assert!(is_bad(waits(&s, R, C1)));
}

#[test]
fn too_many_entries_or_indexes_are_refused() {
    let (_d, s) = store();
    let names: Vec<String> = (0..=MAX_COMMIT_INDEXES)
        .map(|i| format!("{i:03}.scip"))
        .collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
    put(&s, R, C1, &files[1..]);
    assert_eq!(ready(&s, R, C1).indexes().count(), MAX_COMMIT_INDEXES);
    put(&s, R, C1, &files);
    assert!(is_bad(waits(&s, R, C1)));
    // Entries of any name count.
    let dir = put(&s, R, C2, &[("x.scip", b"x")]);
    for i in 2..MAX_COMMIT_ENTRIES {
        fs::write(dir.join(format!("{i}.txt")), b"").unwrap();
    }
    ready(&s, R, C2);
    fs::write(dir.join("one-more"), b"").unwrap();
    assert_eq!(waits(&s, R, C2), Wait::TooManyEntries);
}

/// Each of the manifest's objects has its fields by name, each once, and no
/// other.
#[test]
fn a_manifest_of_positional_arrays_or_repeated_fields_is_refused() {
    let (_d, s) = store();
    let dir = put(&s, R, C1, &[("x.scip", b"x")]);
    let sha = "0f".repeat(32);
    let bad = |text: String| {
        fs::write(dir.join(MANIFEST), &text).unwrap();
        assert!(is_bad(waits(&s, R, C1)), "{text}");
    };
    let good = manifest(R, C1, &[entry("x.scip", 1)]);
    // The values of either object, in order, without their names.
    bad(json!([1, R, C1, [entry("x.scip", 1)]]).to_string());
    let positional = json!(["x.scip", 1, sha, ""]);
    bad(manifest(R, C1, &[positional]).to_string());
    // A field twice, with the same value, in either object.
    let twice = |field: &str| {
        let text = good.to_string();
        assert_eq!(text.matches(field).count(), 1, "{field}");
        text.replace(field, &format!("{field},{field}"))
    };
    bad(twice("\"format\":1"));
    bad(twice("\"bytes\":1"));
    // An unknown one in an index's object.
    let mut extra = good.clone();
    extra["indexes"][0]["later"] = json!(1);
    bad(extra.to_string());
    fs::write(dir.join(MANIFEST), good.to_string()).unwrap();
    ready(&s, R, C1);
}

/// What cannot be opened, or is no regular file, is a bad manifest and not a
/// store that failed.
#[test]
fn a_manifest_that_is_a_socket_or_a_directory_is_a_bad_one() {
    let (d, s) = store();
    let dir = put(&s, R, C1, &[("x.scip", b"x")]);
    let c = ready(&s, R, C1);
    // Bound at a short path: a socket's address holds few bytes.
    let socket = |to: PathBuf| {
        let at = d.path().join("s");
        let bound = std::os::unix::net::UnixListener::bind(&at).unwrap();
        fs::remove_file(&to).unwrap();
        fs::rename(&at, to).unwrap();
        bound
    };
    let _x = socket(dir.join("x.scip"));
    assert_eq!(c.read("x.scip").unwrap(), None);
    assert_eq!(waits(&s, R, C1), Wait::NotWhole);
    let _m = socket(dir.join(MANIFEST));
    assert!(is_bad(waits(&s, R, C1)));
    fs::remove_file(dir.join(MANIFEST)).unwrap();
    fs::create_dir(dir.join(MANIFEST)).unwrap();
    assert!(is_bad(waits(&s, R, C1)));
}
