//! The directory index store: the layout, what is listed, what is said
//! and what is refused.

use std::fs;

use lanternfish_nav::scip_store::{DirStore, MAX_COMMIT_INDEXES, Refused, StoreError};

const C1: &str = "0123456789abcdef0123456789abcdef01234567";
const C2: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn store() -> (tempfile::TempDir, DirStore) {
    let dir = tempfile::tempdir().unwrap();
    let s = DirStore::new(dir.path().join("store"));
    (dir, s)
}

fn put(s: &DirStore, rel: &str, bytes: &[u8]) {
    let p = s.root().join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

#[test]
fn a_commits_indexes_are_listed_by_name_and_read_whole() {
    let (_d, s) = store();
    put(&s, &format!("h/acme/api/{C1}/b-go.scip"), b"go index");
    put(&s, &format!("h/acme/api/{C1}/a-ts.scip"), b"ts");
    put(&s, &format!("h/acme/api/{C1}/notes.txt"), b"not an index");
    put(
        &s,
        &format!("h/acme/api/{C2}/other.scip"),
        b"another commit",
    );
    put(&s, &format!("h/acme/lib/{C1}/lib.scip"), b"another repo");
    let l = s.list("h/acme/api", C1, 1 << 20).unwrap();
    let names: Vec<_> = l
        .iter()
        .map(|e| (e.name.as_str(), e.bytes, e.refused))
        .collect();
    assert_eq!(names, [("a-ts.scip", 2, None), ("b-go.scip", 8, None)]);
    let (bytes, hash) = s.read(&l[1], 1 << 20).unwrap();
    assert_eq!(bytes, b"go index");
    assert_eq!(hash, *blake3::hash(b"go index").as_bytes());
}

#[test]
fn no_directory_is_no_index_and_not_an_error() {
    let (_d, s) = store();
    // No repository, no commit.
    put(&s, &format!("h/acme/api/{C2}/x.scip"), b"x");
    assert_eq!(s.list("h/acme/nothere", C1, 1).unwrap(), []);
    assert_eq!(s.list("h/acme/api", C1, 1).unwrap(), []);
    // A file where a directory is laid out.
    put(
        &s,
        &format!("h/acme/file/{C1}"),
        b"a file named like a commit",
    );
    assert_eq!(s.list("h/acme/file", C1, 1).unwrap(), []);
}

/// A store that is not there (a mount that failed, a path with a typing
/// error) is not a store without an index.
#[test]
fn a_missing_store_is_said() {
    let (d, s) = store();
    assert_eq!(s.list("h/acme/api", C1, 1), Err(StoreError::NoStore));
    fs::write(d.path().join("store"), b"a file").unwrap();
    assert!(matches!(
        s.list("h/acme/api", C1, 1),
        Err(StoreError::Io(_))
    ));
    fs::remove_file(d.path().join("store")).unwrap();
    fs::create_dir(d.path().join("store")).unwrap();
    assert_eq!(s.list("h/acme/api", C1, 1), Ok(vec![]));
}

#[test]
fn names_that_cannot_be_a_store_path_are_refused() {
    let (_d, s) = store();
    fs::create_dir(s.root()).unwrap();
    for repo in [
        "", "/abs", "a//b", "a/../b", "..", "a/./b", "a/b/", "a\\b", "a/b\nc", "a/\0",
    ] {
        assert_eq!(
            s.list(repo, C1, 1),
            Err(StoreError::BadName("repo id")),
            "{repo:?}"
        );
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
        assert_eq!(
            s.list("h/acme/api", commit, 1),
            Err(StoreError::BadName("commit id")),
            "{commit:?}"
        );
    }
    // A SHA-256 commit id is one.
    assert_eq!(
        s.list("h/acme/api", &format!("{C1}{}", &C2[..24]), 1)
            .unwrap(),
        []
    );
}

#[test]
fn what_is_not_an_index_file_is_said_and_never_read() {
    let (_d, s) = store();
    put(&s, &format!("r/{C1}/ok.scip"), b"ok");
    put(&s, &format!("r/{C1}/big.scip"), &[0u8; 100]);
    fs::create_dir_all(s.root().join(format!("r/{C1}/dir.scip"))).unwrap();
    let l = s.list("r", C1, 50).unwrap();
    let got: Vec<_> = l.iter().map(|e| (e.name.as_str(), e.refused)).collect();
    assert_eq!(
        got,
        [
            ("big.scip", Some(Refused::TooLarge)),
            ("dir.scip", Some(Refused::NotAFile)),
            ("ok.scip", None),
        ]
    );
    assert!(s.read(&l[0], 50).is_err());
    assert!(s.read(&l[1], 50).is_err());
    // A file that grew after it was listed is refused, not cut.
    put(&s, &format!("r/{C1}/ok.scip"), &[1u8; 60]);
    assert!(matches!(s.read(&l[2], 50), Err(StoreError::Io(_))));
}

#[cfg(unix)]
#[test]
fn symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let (d, s) = store();
    let outside = d.path().join("outside");
    fs::create_dir_all(outside.join(C1)).unwrap();
    fs::write(outside.join(C1).join("x.scip"), b"outside").unwrap();
    fs::write(outside.join("secret"), b"secret").unwrap();
    // A repository directory that is a link to elsewhere has no indexes.
    fs::create_dir_all(s.root().join("h")).unwrap();
    symlink(&outside, s.root().join("h/linked")).unwrap();
    assert_eq!(s.list("h/linked", C1, 100).unwrap(), []);
    // A commit directory that is a link.
    fs::create_dir_all(s.root().join("h/real")).unwrap();
    symlink(outside.join(C1), s.root().join(format!("h/real/{C1}"))).unwrap();
    assert_eq!(s.list("h/real", C1, 100).unwrap(), []);
    // An index that is a link is listed as refused.
    fs::create_dir_all(s.root().join(format!("h/files/{C1}"))).unwrap();
    symlink(
        outside.join("secret"),
        s.root().join(format!("h/files/{C1}/l.scip")),
    )
    .unwrap();
    let l = s.list("h/files", C1, 100).unwrap();
    assert_eq!((l.len(), l[0].refused), (1, Some(Refused::NotAFile)));
    assert!(s.read(&l[0], 100).is_err());
}

/// What an entry names may change after the listing: a link on the way to
/// it, or in its place, is not followed, and a FIFO does not hold the
/// reader.
#[cfg(unix)]
#[test]
fn an_entry_replaced_after_the_listing_is_not_followed() {
    use std::os::unix::fs::symlink;
    let (d, s) = store();
    let outside = d.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("x.scip"), b"outside").unwrap();
    let dir = s.root().join(format!("h/r/{C1}"));
    let listed = || {
        let _ = fs::remove_file(&dir);
        let _ = fs::remove_dir_all(&dir);
        put(&s, &format!("h/r/{C1}/x.scip"), b"inside");
        let mut l = s.list("h/r", C1, 100).unwrap();
        assert_eq!(s.read(&l[0], 100).unwrap().0, b"inside");
        l.remove(0)
    };
    // The commit's directory becomes a link.
    let e = listed();
    fs::remove_dir_all(&dir).unwrap();
    symlink(&outside, &dir).unwrap();
    assert!(s.read(&e, 100).is_err());
    // The file becomes a link.
    let e = listed();
    fs::remove_file(dir.join("x.scip")).unwrap();
    symlink(outside.join("x.scip"), dir.join("x.scip")).unwrap();
    assert!(s.read(&e, 100).is_err());
    // The file becomes a FIFO that nobody writes to.
    let e = listed();
    fs::remove_file(dir.join("x.scip")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(dir.join("x.scip"))
        .status()
        .unwrap();
    assert!(made.success());
    assert!(s.read(&e, 100).is_err());
    let l = s.list("h/r", C1, 100).unwrap();
    assert_eq!(l[0].refused, Some(Refused::NotAFile));
    // An entry of one store is not read from another.
    let e = listed();
    assert!(DirStore::new(&outside).read(&e, 100).is_err());
}

#[test]
fn too_many_indexes_refuse_the_listing() {
    let (_d, s) = store();
    for i in 0..MAX_COMMIT_INDEXES {
        put(&s, &format!("r/{C1}/{i:03}.scip"), b"x");
    }
    assert_eq!(s.list("r", C1, 10).unwrap().len(), MAX_COMMIT_INDEXES);
    put(&s, &format!("r/{C1}/zzz.scip"), b"x");
    assert_eq!(s.list("r", C1, 10), Err(StoreError::TooMany));
}
