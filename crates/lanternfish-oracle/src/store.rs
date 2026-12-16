//! A content-addressed blob store on disk.
//!
//! Layout: `<root>/<algo>/<oid[0..2]>/<oid>`, exactly
//! [`BlobKey::store_rel_path`]. The shared store is `<data>/blobs/` (used only
//! by the `lanternfish-oracle` CLI); the oracle engines keep a private store under
//! their `index_dir` so that tests never touch `$LANTERNFISH_DATA`.
//!
//! Files hold the raw blob bytes, never transcoded. Writes are atomic
//! (temporary file plus rename), so a crashed or concurrent materializer never
//! leaves a truncated blob behind under its final name.
//!
//! A store may name a *link source* ([`BlobStore::with_link_source`]),
//! another store's root: a blob the source already holds, with exactly the
//! bytes git gave, is hard-linked instead of copied. The two oracles' private
//! stores (rg truth, grep agreement) then share their disk blocks; neither
//! store ever rewrites a file in place (writes are tmp plus rename), so a
//! shared inode is never changed under the other store, and deleting one
//! store leaves the other intact.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use lanternfish_core::BlobKey;

/// A blob store rooted at a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobStore {
    root: PathBuf,
    link_source: Option<PathBuf>,
}

/// Distinguishes temporary file names written by one process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl BlobStore {
    /// A store rooted at `root` (created lazily on the first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        BlobStore {
            root: root.into(),
            link_source: None,
        }
    }

    /// Hard-link blobs from the store rooted at `source` when it holds them
    /// with the right bytes (see the module docs).
    pub fn with_link_source(mut self, source: impl Into<PathBuf>) -> Self {
        self.link_source = Some(source.into());
        self
    }

    /// The store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Absolute path of a blob's file.
    pub fn path(&self, key: &BlobKey) -> PathBuf {
        self.root.join(key.store_rel_path())
    }

    /// Store `content` under `key` unless the file is already there with
    /// exactly these bytes. Returns `true` when it wrote the file.
    ///
    /// `content` comes from git and is authoritative: an existing file is
    /// read back and compared byte for byte, so a corrupted store file (even
    /// one of the right size) is an error, never silently reused.
    pub fn put(&self, key: &BlobKey, content: &[u8]) -> anyhow::Result<bool> {
        let dest = self.path(key);
        if let Ok(meta) = fs::metadata(&dest) {
            if !meta.is_file() || meta.len() != content.len() as u64 {
                bail!(
                    "blob store: {} exists with size {} but {key} has {} bytes",
                    dest.display(),
                    meta.len(),
                    content.len()
                );
            }
            let have = fs::read(&dest).with_context(|| format!("reading {}", dest.display()))?;
            if have != content {
                bail!(
                    "blob store: {} is corrupt: its bytes differ from {key} in git; \
                     delete the store and rebuild it",
                    dest.display()
                );
            }
            return Ok(false);
        }
        let dir = dest
            .parent()
            .with_context(|| format!("blob store: no parent for {}", dest.display()))?;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        if let Some(src_root) = &self.link_source {
            let src = src_root.join(key.store_rel_path());
            // Only bytes equal to git's are shared; anything else (missing,
            // a different size, corrupt) falls back to a fresh write.
            let same = fs::metadata(&src)
                .is_ok_and(|m| m.is_file() && m.len() == content.len() as u64)
                && fs::read(&src).is_ok_and(|b| b == content);
            if same && fs::hard_link(&src, &dest).is_ok() {
                return Ok(true);
            }
        }
        let tmp = dir.join(format!(
            ".{}.tmp.{}.{}",
            key.oid(),
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // No fsync per blob: on APFS it limited a T1 materialize (1.9M
        // blobs) to ~120 blobs/s. Durability is not needed for correctness:
        // a store file that lost its bytes in a crash is caught when the
        // store is reopened (every file is re-hashed against the digest of
        // git's bytes, `ReverseIndex::check_store`) or rewritten (`put`
        // compares existing files byte for byte), and either is a loud error.
        let write = || -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(content)?;
            drop(f);
            fs::rename(&tmp, &dest)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", dest.display()));
        }
        Ok(true)
    }

    /// Read a blob's bytes.
    pub fn read(&self, key: &BlobKey) -> anyhow::Result<Vec<u8>> {
        let p = self.path(key);
        fs::read(&p).with_context(|| format!("reading blob {key} at {}", p.display()))
    }

    /// Whether the blob's file exists with the given size.
    pub fn has(&self, key: &BlobKey, size: u64) -> bool {
        fs::metadata(self.path(key)).is_ok_and(|m| m.is_file() && m.len() == size)
    }

    /// Check that the blob's file exists with `size` bytes whose BLAKE3
    /// digest is `digest` (recorded from git's bytes when it was stored).
    pub fn verify(&self, key: &BlobKey, size: u64, digest: &[u8; 32]) -> anyhow::Result<()> {
        let p = self.path(key);
        let bytes = fs::read(&p).with_context(|| {
            format!(
                "blob {key} ({size} bytes) missing from store at {}",
                p.display()
            )
        })?;
        if bytes.len() as u64 != size {
            bail!(
                "blob store: {} has {} bytes but {key} has {size}",
                p.display(),
                bytes.len()
            );
        }
        if blake3::hash(&bytes).as_bytes() != digest {
            bail!(
                "blob store: {} is corrupt: its BLAKE3 differs from the one recorded for {key}; \
                 delete the store and rebuild it",
                p.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    #[test]
    fn put_read_and_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let key = BlobKey::sha1(OID).unwrap();
        assert!(!store.has(&key, 3));
        assert!(store.put(&key, b"abc").unwrap());
        assert!(!store.put(&key, b"abc").unwrap());
        assert!(store.has(&key, 3));
        assert_eq!(store.read(&key).unwrap(), b"abc");
        assert_eq!(
            store.path(&key),
            dir.path().join("sha1").join(&OID[..2]).join(OID)
        );
        // A size mismatch is a corrupted store, never silently overwritten.
        assert!(store.put(&key, b"abcd").is_err());
        let digest = *blake3::hash(b"abc").as_bytes();
        store.verify(&key, 3, &digest).unwrap();
        assert!(store.verify(&key, 4, &digest).is_err());
        // So are different bytes of the same size.
        std::fs::write(store.path(&key), b"abd").unwrap();
        let err = store.put(&key, b"abc").unwrap_err().to_string();
        assert!(err.contains("corrupt"), "{err}");
        let err = store.verify(&key, 3, &digest).unwrap_err().to_string();
        assert!(err.contains("corrupt"), "{err}");
        assert!(
            store
                .verify(&BlobKey::sha1(&OID.replace('e', "f")).unwrap(), 3, &digest)
                .is_err()
        );
    }

    #[test]
    fn link_source_shares_equal_bytes_only() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let a = BlobStore::new(dir.path().join("a"));
        let key = BlobKey::sha1(OID).unwrap();
        let other = BlobKey::sha1(&OID.replace('e', "f")).unwrap();
        a.put(&key, b"abc").unwrap();
        a.put(&other, b"xyz").unwrap();
        // A corrupt source file is never shared.
        std::fs::write(a.path(&other), b"xyQ").unwrap();
        let b = BlobStore::new(dir.path().join("b")).with_link_source(a.root());
        assert!(b.put(&key, b"abc").unwrap());
        assert!(b.put(&other, b"xyz").unwrap());
        let ino = |s: &BlobStore, k: &BlobKey| std::fs::metadata(s.path(k)).unwrap().ino();
        assert_eq!(ino(&a, &key), ino(&b, &key));
        assert_ne!(ino(&a, &other), ino(&b, &other));
        assert_eq!(b.read(&other).unwrap(), b"xyz");
        // Deleting the source leaves the linked store intact.
        std::fs::remove_dir_all(a.root()).unwrap();
        assert_eq!(b.read(&key).unwrap(), b"abc");
        // A missing source falls back to a write.
        let c = BlobStore::new(dir.path().join("c")).with_link_source(dir.path().join("none"));
        assert!(c.put(&key, b"abc").unwrap());
    }
}
