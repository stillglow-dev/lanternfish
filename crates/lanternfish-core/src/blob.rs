//! Blob identifiers (strategy §4.2).
//!
//! A [`BlobKey`] is the content address of a git blob: the hash algorithm plus
//! the lowercase hex object id. It is what dedup keys on. A [`BlobId`] is a
//! dense engine-local number assigned to a unique blob and never reused.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The object-hash algorithm of a repository (decision D11: dedup is within
/// one algorithm in v1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgo {
    /// SHA-1, 40 hex digits. The default for almost every repository.
    #[default]
    Sha1,
    /// SHA-256, 64 hex digits.
    Sha256,
}

impl HashAlgo {
    /// Number of hex digits in an object id of this algorithm.
    pub const fn hex_len(self) -> usize {
        match self {
            HashAlgo::Sha1 => 40,
            HashAlgo::Sha256 => 64,
        }
    }

    /// The name git uses (`git rev-parse --show-object-format`).
    pub const fn as_str(self) -> &'static str {
        match self {
            HashAlgo::Sha1 => "sha1",
            HashAlgo::Sha256 => "sha256",
        }
    }
}

impl fmt::Display for HashAlgo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HashAlgo {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "sha1" => Ok(HashAlgo::Sha1),
            "sha256" => Ok(HashAlgo::Sha256),
            other => Err(Error::Invalid(format!("unknown hash algorithm {other:?}"))),
        }
    }
}

/// Content address of a blob: `(hash_algo, oid)`. The oid is always stored as
/// lowercase hex of the right length for its algorithm.
///
/// Ordering is `(algo, oid)`, so sorting keys groups them by algorithm.
/// Serialized as the string `"<algo>:<hex>"`, e.g. `"sha1:e69de29b…"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobKey {
    algo: HashAlgo,
    oid: String,
}

impl BlobKey {
    /// Build a key, validating and lowercasing the hex oid.
    pub fn new(algo: HashAlgo, oid: &str) -> Result<Self> {
        let oid = oid.trim().to_ascii_lowercase();
        if oid.len() != algo.hex_len() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Invalid(format!("bad {algo} object id {oid:?}")));
        }
        Ok(BlobKey { algo, oid })
    }

    /// Shorthand for a SHA-1 key.
    pub fn sha1(oid: &str) -> Result<Self> {
        Self::new(HashAlgo::Sha1, oid)
    }

    /// The hash algorithm.
    pub fn algo(&self) -> HashAlgo {
        self.algo
    }

    /// Lowercase hex object id, as git prints it.
    pub fn oid(&self) -> &str {
        &self.oid
    }

    /// Relative storage path for a blob store: `<algo>/<oid[0..2]>/<oid>`.
    /// Every lane that materializes blobs uses this layout under
    /// `<data>/blobs/`.
    pub fn store_rel_path(&self) -> std::path::PathBuf {
        let mut p = std::path::PathBuf::from(self.algo.as_str());
        p.push(&self.oid[..2]);
        p.push(&self.oid);
        p
    }
}

impl fmt::Display for BlobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algo, self.oid)
    }
}

impl FromStr for BlobKey {
    type Err = Error;

    /// Parses `"<algo>:<hex>"`, or a bare hex id whose length picks the
    /// algorithm (40 → SHA-1, 64 → SHA-256).
    fn from_str(s: &str) -> Result<Self> {
        match s.split_once(':') {
            Some((algo, oid)) => BlobKey::new(algo.parse()?, oid),
            None => match s.trim().len() {
                40 => BlobKey::new(HashAlgo::Sha1, s),
                64 => BlobKey::new(HashAlgo::Sha256, s),
                _ => Err(Error::Invalid(format!("bad blob key {s:?}"))),
            },
        }
    }
}

impl Serialize for BlobKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for BlobKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Dense engine-local blob number. Never reused (strategy §4.2).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct BlobId(pub u64);

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    #[test]
    fn parse_roundtrip() {
        let k = BlobKey::sha1(&EMPTY.to_uppercase()).unwrap();
        assert_eq!(k.oid(), EMPTY);
        assert_eq!(k.to_string(), format!("sha1:{EMPTY}"));
        assert_eq!(k.to_string().parse::<BlobKey>().unwrap(), k);
        assert_eq!(EMPTY.parse::<BlobKey>().unwrap(), k);
        let json = serde_json::to_string(&k).unwrap();
        assert_eq!(serde_json::from_str::<BlobKey>(&json).unwrap(), k);
    }

    #[test]
    fn rejects_bad_ids() {
        assert!(BlobKey::sha1("abc").is_err());
        assert!(BlobKey::sha1(&"g".repeat(40)).is_err());
        assert!(BlobKey::new(HashAlgo::Sha256, EMPTY).is_err());
    }

    #[test]
    fn store_path() {
        let k = BlobKey::sha1(EMPTY).unwrap();
        assert_eq!(
            k.store_rel_path(),
            std::path::Path::new("sha1/e6").join(EMPTY)
        );
    }
}
