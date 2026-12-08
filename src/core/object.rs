use std::fmt;
use std::str::FromStr;

use md5::Md5;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{SdError, SdResult};

/// Validated 64-character lowercase SHA-256 hex object identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ObjectId(pub String);

impl ObjectId {
    /// Constructs and validates an `ObjectId` from an owned or borrowed string.
    pub fn new(s: impl Into<String>) -> SdResult<Self> {
        let s = s.into();
        Self::validate_str(&s)?;
        Ok(Self(s))
    }

    /// Parses and validates an `ObjectId` from a string slice.
    pub fn parse(s: &str) -> SdResult<Self> {
        Self::validate_str(s)?;
        Ok(Self(s.to_owned()))
    }

    /// Returns the 64-character lowercase hex representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn validate(&self) -> SdResult<()> {
        Self::validate_str(&self.0)
    }

    fn validate_str(s: &str) -> SdResult<()> {
        if s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(())
        } else {
            Err(SdError::Other(format!(
                "invalid object id '{s}': expected 64 lowercase hex characters"
            )))
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ObjectId {
    type Err = SdError;

    fn from_str(s: &str) -> SdResult<Self> {
        Self::parse(s)
    }
}

impl AsRef<str> for ObjectId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        ObjectId::new(s).map_err(serde::de::Error::custom)
    }
}

/// Metadata produced when storing a blob in the local object store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobMeta {
    pub oid: ObjectId,
    pub md5: String,
    pub size: u64,
}

/// Single file entry in a flat sorted `Tree` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub blob: ObjectId,
    pub md5: String,
    pub size: u64,
    pub executable: bool,
}

/// Flat sorted tree manifest with deterministic JSON serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub version: u32,
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    /// Creates a version-1 `Tree` with entries sorted by `path` in UTF-8 byte order.
    pub fn new(mut entries: Vec<TreeEntry>) -> Tree {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Tree {
            version: 1,
            entries,
        }
    }

    /// Serializes the tree to compact canonical JSON bytes with entries sorted by `path`.
    pub fn canonical_bytes(&self) -> SdResult<Vec<u8>> {
        if self.entries.windows(2).all(|w| w[0].path <= w[1].path) {
            Ok(serde_json::to_vec(self)?)
        } else {
            let mut entries = self.entries.clone();
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            let sorted = Tree {
                version: self.version,
                entries,
            };
            Ok(serde_json::to_vec(&sorted)?)
        }
    }
}

/// Commit author identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub name: String,
    pub email: String,
}

/// Origin of a commit (`cli` or `drive-web`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitSource {
    #[serde(rename = "cli")]
    Cli,
    #[serde(rename = "drive-web")]
    DriveWeb,
    #[serde(rename = "publish")]
    Publish,
}

/// Content-addressed commit object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub version: u32,
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Author,
    pub timestamp: String,
    pub message: String,
    pub source: CommitSource,
}

impl Commit {
    /// Serializes the commit to compact canonical JSON bytes.
    pub fn canonical_bytes(&self) -> SdResult<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }
}

/// Computes the SHA-256 `ObjectId` of `bytes`.
pub fn sha256_id(bytes: &[u8]) -> ObjectId {
    let digest = Sha256::digest(bytes);
    ObjectId(hex::encode(digest))
}

/// Computes the lowercase MD5 hex digest of `bytes`.
pub fn md5_hex(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_canonical_serialization_is_order_independent() {
        let e1 = TreeEntry {
            path: "b.txt".into(),
            blob: sha256_id(b"b"),
            md5: md5_hex(b"b"),
            size: 1,
            executable: false,
        };
        let e2 = TreeEntry {
            path: "a.txt".into(),
            blob: sha256_id(b"a"),
            md5: md5_hex(b"a"),
            size: 1,
            executable: false,
        };
        let t1 = Tree::new(vec![e1.clone(), e2.clone()]);
        let t2 = Tree::new(vec![e2, e1]);
        assert_eq!(t1.canonical_bytes().unwrap(), t2.canonical_bytes().unwrap());
        assert_eq!(
            sha256_id(&t1.canonical_bytes().unwrap()),
            sha256_id(&t2.canonical_bytes().unwrap())
        );
    }

    #[test]
    fn object_id_validation_accepts_64_lowercase_hex_and_rejects_invalid() {
        let valid = "a".repeat(64);
        assert!(ObjectId::new(valid.clone()).is_ok());
        assert!(ObjectId::parse(&valid).is_ok());

        // Uppercase rejected
        assert!(ObjectId::new("A".repeat(64)).is_err());
        // Wrong length rejected
        assert!(ObjectId::new("a".repeat(63)).is_err());
        assert!(ObjectId::new("a".repeat(65)).is_err());
        // Non-hex rejected
        assert!(ObjectId::new(format!("{}g", "a".repeat(63))).is_err());
    }

    #[test]
    fn commit_source_serializes_cli_and_drive_web() {
        let cli = serde_json::to_string(&CommitSource::Cli).unwrap();
        let web = serde_json::to_string(&CommitSource::DriveWeb).unwrap();
        assert_eq!(cli, "\"cli\"");
        assert_eq!(web, "\"drive-web\"");
        assert_eq!(
            serde_json::from_str::<CommitSource>("\"cli\"").unwrap(),
            CommitSource::Cli
        );
        assert_eq!(
            serde_json::from_str::<CommitSource>("\"drive-web\"").unwrap(),
            CommitSource::DriveWeb
        );
    }

    #[test]
    fn sha256_and_md5_match_known_vectors() {
        let oid = sha256_id(b"hello");
        assert_eq!(
            oid.as_str(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(md5_hex(b"hello"), "5d41402abc4b2a76b9719d911017c592");
    }

    #[test]
    fn commit_canonical_bytes_is_deterministic() {
        let commit = Commit {
            version: 1,
            tree: sha256_id(b"tree"),
            parents: vec![sha256_id(b"parent")],
            author: Author {
                name: "Alice".into(),
                email: "alice@example.com".into(),
            },
            timestamp: "2026-12-08T13:00:00Z".into(),
            message: "initial".into(),
            source: CommitSource::Cli,
        };
        let bytes = commit.canonical_bytes().unwrap();
        let parsed: Commit = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed, commit);
        assert_eq!(parsed.canonical_bytes().unwrap(), bytes);
    }
}
