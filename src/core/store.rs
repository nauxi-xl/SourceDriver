use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::core::object::{md5_hex, sha256_id, BlobMeta, Commit, ObjectId, Tree};
use crate::error::{SdError, SdResult};

const ZSTD_LEVEL: i32 = 3;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectKind {
    Blob,
    Tree,
    Commit,
}

impl ObjectKind {
    fn dir_name(self) -> &'static str {
        match self {
            Self::Blob => "blobs",
            Self::Tree => "trees",
            Self::Commit => "commits",
        }
    }

    fn from_dir_name(name: &str) -> Option<Self> {
        match name {
            "blobs" => Some(Self::Blob),
            "trees" => Some(Self::Tree),
            "commits" => Some(Self::Commit),
            _ => None,
        }
    }
}

/// Local `.sd/objects/` zstd-compressed content-addressed store and `.sdpack` archive codec.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    objects_dir: PathBuf,
}

impl ObjectStore {
    /// Creates an `ObjectStore` rooted under `<sd_dir>/objects`.
    pub fn new(sd_dir: &Path) -> Self {
        Self {
            objects_dir: sd_dir.join("objects"),
        }
    }

    /// Creates the `blobs`, `trees`, and `commits` directories inside `<sd_dir>/objects`.
    pub fn init_dirs(&self) -> SdResult<()> {
        for kind in [ObjectKind::Blob, ObjectKind::Tree, ObjectKind::Commit] {
            fs::create_dir_all(self.objects_dir.join(kind.dir_name()))?;
        }
        Ok(())
    }

    /// Compresses and stores `data` as a blob, returning its `BlobMeta`.
    pub fn write_blob(&self, data: &[u8]) -> SdResult<BlobMeta> {
        let oid = sha256_id(data);
        let md5 = md5_hex(data);
        let size = data.len() as u64;
        self.write_raw_object(ObjectKind::Blob, &oid, data)?;
        Ok(BlobMeta { oid, md5, size })
    }

    /// Reads and verifies a blob by `oid`.
    pub fn read_blob(&self, oid: &ObjectId) -> SdResult<Vec<u8>> {
        self.read_raw_object(ObjectKind::Blob, oid)
    }

    /// Serializes, compresses, and stores a `Tree`, returning its `ObjectId`.
    pub fn write_tree(&self, tree: &Tree) -> SdResult<ObjectId> {
        let canonical = tree.canonical_bytes()?;
        let oid = sha256_id(&canonical);
        self.write_raw_object(ObjectKind::Tree, &oid, &canonical)?;
        Ok(oid)
    }

    /// Reads, verifies, and deserializes a `Tree` by `oid`.
    pub fn read_tree(&self, oid: &ObjectId) -> SdResult<Tree> {
        let raw = self.read_raw_object(ObjectKind::Tree, oid)?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Serializes, compresses, and stores a `Commit`, returning its `ObjectId`.
    pub fn write_commit(&self, commit: &Commit) -> SdResult<ObjectId> {
        let canonical = commit.canonical_bytes()?;
        let oid = sha256_id(&canonical);
        self.write_raw_object(ObjectKind::Commit, &oid, &canonical)?;
        Ok(oid)
    }

    /// Reads, verifies, and deserializes a `Commit` by `oid`.
    pub fn read_commit(&self, oid: &ObjectId) -> SdResult<Commit> {
        let raw = self.read_raw_object(ObjectKind::Commit, oid)?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Resolves a 4-to-64 character hexadecimal commit prefix to a full `ObjectId`.
    pub fn resolve_commit_prefix(&self, prefix: &str) -> SdResult<ObjectId> {
        let lower = prefix.to_ascii_lowercase();
        if !(4..=64).contains(&lower.len())
            || !lower
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(SdError::Other(format!(
                "invalid commit prefix '{prefix}': expected 4 to 64 hex characters"
            )));
        }

        if lower.len() == 64 {
            let oid = ObjectId::parse(&lower)?;
            if self.object_path(ObjectKind::Commit, &oid)?.is_file() {
                return Ok(oid);
            }
            return Err(SdError::Other(format!("commit '{prefix}' not found")));
        }

        let (dir_prefix, file_prefix) = lower.split_at(2);
        let shard_dir = self
            .objects_dir
            .join(ObjectKind::Commit.dir_name())
            .join(dir_prefix);
        let mut matches = Vec::new();
        if shard_dir.is_dir() {
            for entry in fs::read_dir(&shard_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if !name.starts_with(file_prefix) {
                    continue;
                }
                let full = format!("{dir_prefix}{name}");
                if let Ok(oid) = ObjectId::parse(&full) {
                    matches.push(oid);
                }
            }
        }
        matches.sort();
        matches.dedup();
        match matches.len() {
            0 => Err(SdError::Other(format!("commit '{prefix}' not found"))),
            1 => Ok(matches.into_iter().next().unwrap()),
            _ => {
                let candidates: Vec<&str> = matches.iter().map(|id| &id.as_str()[..12]).collect();
                Err(SdError::Other(format!(
                    "ambiguous commit prefix '{prefix}': matches {}",
                    candidates.join(", ")
                )))
            }
        }
    }

    /// Returns `true` if `oid` exists in any object namespace (`blobs`, `trees`, or `commits`).
    pub fn has_object(&self, oid: &ObjectId) -> bool {
        matches!(self.locate_object(oid), Ok(Some(_)))
    }

    /// Collects all objects reachable from `roots` that are not reachable from `stop_at`.
    pub fn collect_reachable(
        &self,
        roots: &[ObjectId],
        stop_at: &HashSet<ObjectId>,
    ) -> SdResult<Vec<ObjectId>> {
        let mut excluded = HashSet::new();
        let mut stop_queue: VecDeque<ObjectId> = stop_at.iter().cloned().collect();
        while let Some(oid) = stop_queue.pop_front() {
            if !excluded.insert(oid.clone()) {
                continue;
            }
            if let Some(kind) = self.locate_object(&oid)? {
                self.enqueue_children(kind, &oid, &mut stop_queue)?;
            }
        }

        let mut visited = HashSet::new();
        let mut result = Vec::new();
        let mut queue: VecDeque<ObjectId> = roots.iter().cloned().collect();

        while let Some(oid) = queue.pop_front() {
            if excluded.contains(&oid) || !visited.insert(oid.clone()) {
                continue;
            }
            let kind = self
                .locate_object(&oid)?
                .ok_or_else(|| SdError::Other(format!("missing object {oid}")))?;
            self.enqueue_children(kind, &oid, &mut queue)?;
            result.push(oid);
        }

        Ok(result)
    }

    /// Bundles `oids` into a `zstd`-compressed `tar` archive (`.sdpack`) containing raw canonical bytes.
    pub fn pack_objects(&self, oids: &[ObjectId]) -> SdResult<Vec<u8>> {
        let mut seen = HashSet::new();
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for oid in oids {
                if !seen.insert(oid.clone()) {
                    continue;
                }
                let kind = self
                    .locate_object(oid)?
                    .ok_or_else(|| SdError::Other(format!("missing object {oid}")))?;
                let raw = self.read_raw_object(kind, oid)?;
                let entry_path = format!("{}/{}", kind.dir_name(), oid.as_str());

                let mut header = tar::Header::new_gnu();
                header.set_size(raw.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, &entry_path, &raw[..])?;
            }
            builder.finish()?;
        }
        Ok(encoder.finish()?)
    }

    /// Extracts a `.sdpack` archive, validating SHA-256 of every object before storing it.
    pub fn unpack_archive(&self, pack_bytes: &[u8]) -> SdResult<Vec<ObjectId>> {
        self.init_dirs()?;
        let decoder = zstd::stream::Decoder::new(pack_bytes)?;
        let mut archive = tar::Archive::new(decoder);
        let mut unpacked = Vec::new();

        for entry_res in archive.entries()? {
            let mut entry = entry_res?;
            let entry_type = entry.header().entry_type();
            if entry_type.is_dir() {
                continue;
            }
            if !entry_type.is_file() {
                return Err(SdError::Other(format!(
                    "unsupported tar entry type in .sdpack: {entry_type:?}"
                )));
            }

            let raw_path = entry.path()?.to_string_lossy().replace('\\', "/");
            let (kind, oid) = parse_archive_entry_path(&raw_path)?;

            let mut raw = Vec::new();
            entry.read_to_end(&mut raw)?;

            let actual = sha256_id(&raw);
            if actual != oid {
                return Err(SdError::Other(format!(
                    "sha256 mismatch for {raw_path}: expected {oid}, got {actual}"
                )));
            }

            self.write_raw_object(kind, &oid, &raw)?;
            unpacked.push(oid);
        }

        Ok(unpacked)
    }

    fn object_path(&self, kind: ObjectKind, oid: &ObjectId) -> SdResult<PathBuf> {
        oid.validate()?;
        let hex = oid.as_str();
        let (prefix, rest) = hex.split_at(2);
        Ok(self.objects_dir.join(kind.dir_name()).join(prefix).join(rest))
    }

    fn locate_object(&self, oid: &ObjectId) -> SdResult<Option<ObjectKind>> {
        oid.validate()?;
        for kind in [ObjectKind::Commit, ObjectKind::Tree, ObjectKind::Blob] {
            if self.object_path(kind, oid)?.is_file() {
                return Ok(Some(kind));
            }
        }
        Ok(None)
    }

    fn enqueue_children(
        &self,
        kind: ObjectKind,
        oid: &ObjectId,
        queue: &mut VecDeque<ObjectId>,
    ) -> SdResult<()> {
        match kind {
            ObjectKind::Commit => {
                let commit = self.read_commit(oid)?;
                queue.push_back(commit.tree);
                for parent in commit.parents {
                    queue.push_back(parent);
                }
            }
            ObjectKind::Tree => {
                let tree = self.read_tree(oid)?;
                for entry in tree.entries {
                    queue.push_back(entry.blob);
                }
            }
            ObjectKind::Blob => {}
        }
        Ok(())
    }

    fn write_raw_object(&self, kind: ObjectKind, oid: &ObjectId, raw: &[u8]) -> SdResult<()> {
        let target = self.object_path(kind, oid)?;
        if target.exists() {
            return Ok(());
        }
        let parent = target
            .parent()
            .ok_or_else(|| SdError::Other("invalid object path".into()))?;
        fs::create_dir_all(parent)?;

        let compressed = zstd::stream::encode_all(raw, ZSTD_LEVEL)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
        fs::write(&tmp_path, &compressed)?;

        if let Err(err) = fs::rename(&tmp_path, &target) {
            let _ = fs::remove_file(&tmp_path);
            if target.exists() {
                return Ok(());
            }
            return Err(err.into());
        }
        Ok(())
    }

    fn read_raw_object(&self, kind: ObjectKind, oid: &ObjectId) -> SdResult<Vec<u8>> {
        let path = self.object_path(kind, oid)?;
        let compressed = fs::read(&path)?;
        let raw = zstd::stream::decode_all(&compressed[..])?;
        let actual = sha256_id(&raw);
        if actual != *oid {
            return Err(SdError::Other(format!(
                "corrupt {} object {oid}: sha256 mismatch (got {actual})",
                kind.dir_name()
            )));
        }
        Ok(raw)
    }
}

fn parse_archive_entry_path(path: &str) -> SdResult<(ObjectKind, ObjectId)> {
    let trimmed = path.strip_prefix("./").unwrap_or(path);
    let mut parts = trimmed.split('/');
    let Some(dir) = parts.next() else {
        return Err(SdError::Other(format!("invalid archive entry path: {path}")));
    };
    let Some(oid_str) = parts.next() else {
        return Err(SdError::Other(format!("invalid archive entry path: {path}")));
    };
    if parts.next().is_some() {
        return Err(SdError::Other(format!("invalid archive entry path: {path}")));
    }
    let kind = ObjectKind::from_dir_name(dir)
        .ok_or_else(|| SdError::Other(format!("unknown object directory '{dir}' in archive")))?;
    let oid = ObjectId::parse(oid_str)?;
    Ok((kind, oid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::object::{
        md5_hex, sha256_id, Author, Commit, CommitSource, Tree, TreeEntry,
    };
    use std::collections::HashSet;
    use std::io::Read;
    use tempfile::TempDir;

    #[test]
    fn store_blob_tree_commit_roundtrip_and_layout() {
        let tmp = TempDir::new().unwrap();
        let sd_dir = tmp.path().join(".sd");
        let store = ObjectStore::new(&sd_dir);
        store.init_dirs().unwrap();

        let meta = store.write_blob(b"hello world").unwrap();
        assert_eq!(meta.size, 11);
        assert_eq!(meta.md5, md5_hex(b"hello world"));
        assert_eq!(store.read_blob(&meta.oid).unwrap(), b"hello world");
        assert!(store.has_object(&meta.oid));

        let (p, r) = meta.oid.as_str().split_at(2);
        let blob_path = sd_dir.join("objects").join("blobs").join(p).join(r);
        assert!(blob_path.is_file());

        let tree = Tree::new(vec![TreeEntry {
            path: "hello.txt".into(),
            blob: meta.oid.clone(),
            md5: meta.md5.clone(),
            size: meta.size,
            executable: false,
        }]);
        let tree_oid = store.write_tree(&tree).unwrap();
        assert_eq!(store.read_tree(&tree_oid).unwrap(), tree);
        assert!(store.has_object(&tree_oid));

        let commit = Commit {
            version: 1,
            tree: tree_oid.clone(),
            parents: vec![],
            author: Author {
                name: "Alice".into(),
                email: "alice@example.com".into(),
            },
            timestamp: "2026-12-08T13:00:00Z".into(),
            message: "init".into(),
            source: CommitSource::Cli,
        };
        let commit_oid = store.write_commit(&commit).unwrap();
        assert_eq!(store.read_commit(&commit_oid).unwrap(), commit);
        assert!(store.has_object(&commit_oid));
    }

    #[test]
    fn store_pack_unpack_and_incremental_reachable_roundtrip() {
        let src_tmp = TempDir::new().unwrap();
        let src_store = ObjectStore::new(&src_tmp.path().join(".sd"));
        src_store.init_dirs().unwrap();

        // Commit c1 -> tree t1 -> blob b1
        let b1 = src_store.write_blob(b"file one").unwrap();
        let t1 = Tree::new(vec![TreeEntry {
            path: "one.txt".into(),
            blob: b1.oid.clone(),
            md5: b1.md5.clone(),
            size: b1.size,
            executable: false,
        }]);
        let t1_oid = src_store.write_tree(&t1).unwrap();
        let c1 = Commit {
            version: 1,
            tree: t1_oid.clone(),
            parents: vec![],
            author: Author {
                name: "Alice".into(),
                email: "alice@example.com".into(),
            },
            timestamp: "2026-12-08T13:00:00Z".into(),
            message: "c1".into(),
            source: CommitSource::Cli,
        };
        let c1_oid = src_store.write_commit(&c1).unwrap();

        // Commit c2 (parent c1) -> tree t2 -> (b1, b2)
        let b2 = src_store.write_blob(b"file two").unwrap();
        let t2 = Tree::new(vec![
            TreeEntry {
                path: "one.txt".into(),
                blob: b1.oid.clone(),
                md5: b1.md5.clone(),
                size: b1.size,
                executable: false,
            },
            TreeEntry {
                path: "two.txt".into(),
                blob: b2.oid.clone(),
                md5: b2.md5.clone(),
                size: b2.size,
                executable: true,
            },
        ]);
        let t2_oid = src_store.write_tree(&t2).unwrap();
        let c2 = Commit {
            version: 1,
            tree: t2_oid.clone(),
            parents: vec![c1_oid.clone()],
            author: Author {
                name: "Alice".into(),
                email: "alice@example.com".into(),
            },
            timestamp: "2026-12-08T13:05:00Z".into(),
            message: "c2".into(),
            source: CommitSource::Cli,
        };
        let c2_oid = src_store.write_commit(&c2).unwrap();

        let stop_at: HashSet<ObjectId> = [c1_oid.clone()].into_iter().collect();
        let reachable = src_store
            .collect_reachable(std::slice::from_ref(&c2_oid), &stop_at)
            .unwrap();
        let reachable_set: HashSet<ObjectId> = reachable.iter().cloned().collect();
        let expected_set: HashSet<ObjectId> =
            [c2_oid.clone(), t2_oid.clone(), b2.oid.clone()]
                .into_iter()
                .collect();
        assert_eq!(reachable.len(), 3);
        assert_eq!(reachable_set, expected_set);

        let pack = src_store.pack_objects(&reachable).unwrap();

        let dst_tmp = TempDir::new().unwrap();
        let dst_store = ObjectStore::new(&dst_tmp.path().join(".sd"));
        dst_store.init_dirs().unwrap();
        let unpacked = dst_store.unpack_archive(&pack).unwrap();
        let unpacked_set: HashSet<ObjectId> = unpacked.into_iter().collect();
        assert_eq!(unpacked_set, expected_set);

        assert_eq!(dst_store.read_commit(&c2_oid).unwrap(), c2);
        assert_eq!(dst_store.read_tree(&t2_oid).unwrap(), t2);
        assert_eq!(dst_store.read_blob(&b2.oid).unwrap(), b"file two");
        assert!(!dst_store.has_object(&c1_oid));
        assert!(!dst_store.has_object(&t1_oid));
        assert!(!dst_store.has_object(&b1.oid));
    }

    #[test]
    fn pack_archive_contains_raw_uncompressed_entries_at_expected_paths() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(&tmp.path().join(".sd"));
        store.init_dirs().unwrap();

        let b = store.write_blob(b"raw payload").unwrap();
        let t = Tree::new(vec![TreeEntry {
            path: "p.txt".into(),
            blob: b.oid.clone(),
            md5: b.md5.clone(),
            size: b.size,
            executable: false,
        }]);
        let t_oid = store.write_tree(&t).unwrap();
        let c = Commit {
            version: 1,
            tree: t_oid.clone(),
            parents: vec![],
            author: Author {
                name: "Bob".into(),
                email: "bob@example.com".into(),
            },
            timestamp: "2026-12-08T13:10:00Z".into(),
            message: "msg".into(),
            source: CommitSource::DriveWeb,
        };
        let c_oid = store.write_commit(&c).unwrap();

        let pack = store
            .pack_objects(&[b.oid.clone(), t_oid.clone(), c_oid.clone()])
            .unwrap();

        let decoder = zstd::stream::Decoder::new(&pack[..]).unwrap();
        let mut archive = tar::Archive::new(decoder);
        let mut seen = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            seen.push((path, content));
        }

        assert_eq!(seen.len(), 3);
        assert!(seen.contains(&(format!("blobs/{}", b.oid), b"raw payload".to_vec())));
        assert!(seen.contains(&(
            format!("trees/{}", t_oid),
            t.canonical_bytes().unwrap()
        )));
        assert!(seen.contains(&(
            format!("commits/{}", c_oid),
            c.canonical_bytes().unwrap()
        )));
    }

    #[test]
    fn unpack_archive_rejects_corrupted_object_sha256() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(&tmp.path().join(".sd"));
        store.init_dirs().unwrap();

        let claimed_oid = sha256_id(b"expected data");
        let tampered_data = b"tampered data";

        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(tampered_data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("blobs/{claimed_oid}"),
                    &tampered_data[..],
                )
                .unwrap();
            builder.finish().unwrap();
        }
        let bad_pack = encoder.finish().unwrap();

        let err = store.unpack_archive(&bad_pack).unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("sha256")
                || err.to_string().to_lowercase().contains("mismatch")
        );
        assert!(!store.has_object(&claimed_oid));
    }

    #[test]
    fn unpack_archive_rejects_invalid_entry_paths() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(&tmp.path().join(".sd"));
        store.init_dirs().unwrap();

        let data = b"hello";
        let oid = sha256_id(data);
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("unknown/{oid}"), &data[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let bad_pack = encoder.finish().unwrap();
        assert!(store.unpack_archive(&bad_pack).is_err());
        assert!(!store.has_object(&oid));
    }

    #[test]
    fn pack_objects_deduplicates_and_errors_on_missing_object() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(&tmp.path().join(".sd"));
        store.init_dirs().unwrap();

        let b = store.write_blob(b"dup").unwrap();
        let pack = store
            .pack_objects(&[b.oid.clone(), b.oid.clone()])
            .unwrap();
        let decoder = zstd::stream::Decoder::new(&pack[..]).unwrap();
        let mut archive = tar::Archive::new(decoder);
        assert_eq!(archive.entries().unwrap().count(), 1);

        let missing = sha256_id(b"not in store");
        assert!(store.pack_objects(&[missing]).is_err());
    }

    #[test]
    fn resolve_commit_prefix_handles_short_full_uppercase_short_reject_and_ambiguity() {
        let tmp = TempDir::new().unwrap();
        let sd_dir = tmp.path().join(".sd");
        let store = ObjectStore::new(&sd_dir);
        store.init_dirs().unwrap();

        let blob = store.write_blob(b"hello").unwrap();
        let tree_oid = store
            .write_tree(&Tree::new(vec![TreeEntry {
                path: "hello.txt".into(),
                blob: blob.oid,
                md5: blob.md5,
                size: blob.size,
                executable: false,
            }]))
            .unwrap();
        let commit_oid = store
            .write_commit(&Commit {
                version: 1,
                tree: tree_oid,
                parents: vec![],
                author: Author {
                    name: "Tester".into(),
                    email: "tester@example.com".into(),
                },
                timestamp: "2026-01-01T00:00:00Z".into(),
                message: "initial".into(),
                source: CommitSource::Cli,
            })
            .unwrap();

        let hex = commit_oid.as_str();
        assert_eq!(store.resolve_commit_prefix(&hex[..4]).unwrap(), commit_oid);
        assert_eq!(store.resolve_commit_prefix(&hex[..7]).unwrap(), commit_oid);
        assert_eq!(
            store
                .resolve_commit_prefix(&hex[..8].to_ascii_uppercase())
                .unwrap(),
            commit_oid
        );
        assert_eq!(store.resolve_commit_prefix(hex).unwrap(), commit_oid);

        assert!(store.resolve_commit_prefix(&hex[..3]).is_err());
        assert!(store.resolve_commit_prefix("").is_err());
        assert!(store.resolve_commit_prefix("zzzz").is_err());

        let missing_prefix = if &hex[..4] == "0000" { "ffff" } else { "0000" };
        assert!(store.resolve_commit_prefix(missing_prefix).is_err());

        let shard = if &hex[..2] == "aa" { "bb" } else { "aa" };
        let id1 = format!("{shard}11a{:059}", 1);
        let id2 = format!("{shard}11b{:059}", 2);
        let shard_dir = sd_dir.join("objects").join("commits").join(shard);
        fs::create_dir_all(&shard_dir).unwrap();
        fs::write(shard_dir.join(&id1[2..]), b"").unwrap();
        fs::write(shard_dir.join(&id2[2..]), b"").unwrap();

        let err = store
            .resolve_commit_prefix(&format!("{shard}11"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&id1[..12]), "unexpected ambiguity error: {err}");
        assert!(err.contains(&id2[..12]), "unexpected ambiguity error: {err}");
    }
}
