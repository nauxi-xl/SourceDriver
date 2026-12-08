use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{stream, StreamExt};

use crate::core::ignore::IgnoreMatcher;
use crate::core::object::{
    md5_hex, sha256_id, Author, Commit, CommitSource, ObjectId, Tree, TreeEntry,
};
use crate::core::path::{detect_case_collisions, validate_platform_path};
use crate::drive::client::DriveClient;
use crate::drive::types::{DriveFile, GdocMode, FOLDER_MIME};
use crate::error::{SdError, SdResult};
use crate::sync::gdoc::{is_native_google_workspace, pointer_filename, to_pointer_bytes};

const DOWNLOAD_CONCURRENCY: usize = 4;
/// Author used when a delete-only drift has no modifying file to take it from.
const FALLBACK_AUTHOR_NAME: &str = "Google Drive";
const FALLBACK_AUTHOR_EMAIL: &str = "drive-web@sourcedriver.local";

#[derive(Debug, Clone)]
pub struct ScannedEntry {
    pub path: String,
    pub drive_file: DriveFile,
    pub is_gdoc_pointer: bool,
    pub expected_md5: Option<String>,
    pub pointer_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct DriveScanResult {
    pub entries: BTreeMap<String, ScannedEntry>,
    pub parent_folder_mtime: String,
}

#[derive(Debug, Clone)]
pub struct WebDriftReport {
    pub web_commit: Commit,
    pub web_commit_id: ObjectId,
    pub new_tree: Tree,
    pub new_tree_id: ObjectId,
    pub downloaded_blobs: Vec<(ObjectId, Vec<u8>)>,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub scanned_entries: BTreeMap<String, ScannedEntry>,
}

fn invalid(path: &str, reason: &str) -> SdError {
    SdError::InvalidPath {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

/// Lists the live Drive tree under `repo_folder_id`, rejecting duplicate names,
/// Windows-illegal paths and case-insensitive collisions before anything is written locally.
pub async fn scan_live_tree(
    client: &dyn DriveClient,
    repo_folder_id: &str,
    ignore: &IgnoreMatcher,
    gdoc_mode: GdocMode,
) -> SdResult<DriveScanResult> {
    let items = client.list_subtree(repo_folder_id).await?;
    let by_id: HashMap<&str, &DriveFile> = items.iter().map(|f| (f.id.as_str(), f)).collect();

    let dir_path = |item: &DriveFile| -> SdResult<String> {
        let mut segs: Vec<&str> = Vec::new();
        let mut cur = item;
        for _ in 0..=items.len() {
            if cur.name.is_empty() || cur.name.contains('/') {
                return Err(invalid(&cur.name, &format!("unsupported Drive name (fileId {})", cur.id)));
            }
            segs.push(&cur.name);
            let parent = cur
                .parents
                .iter()
                .find(|p| p.as_str() == repo_folder_id || by_id.contains_key(p.as_str()));
            match parent {
                Some(p) if p == repo_folder_id => {
                    segs.reverse();
                    return Ok(segs.join("/"));
                }
                Some(p) => cur = by_id[p.as_str()],
                None => return Err(SdError::Other(format!("Drive item {} is outside the repo folder", cur.id))),
            }
        }
        Err(SdError::Other(format!("cycle in Drive folder structure at {}", item.id)))
    };

    // (path, file, is_folder)
    let mut found: Vec<(String, &DriveFile, bool)> = Vec::new();
    for item in &items {
        let is_folder = item.mime_type == FOLDER_MIME;
        let is_gdoc = is_native_google_workspace(&item.mime_type);
        if is_gdoc && gdoc_mode == GdocMode::Ignore {
            continue;
        }
        let mut path = dir_path(item)?;
        if is_gdoc {
            // The pointer lives next to the doc, named `<name>.gdoc.json`.
            let name_len = item.name.len();
            path.truncate(path.len() - name_len);
            path.push_str(&pointer_filename(&item.name));
        }
        if ignore.is_ignored(&path, is_folder) {
            continue;
        }
        validate_platform_path(&path)?;
        found.push((path, item, is_folder));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    for w in found.windows(2) {
        if w[0].0 == w[1].0 {
            let mut ids: Vec<String> = found
                .iter()
                .filter(|f| f.0 == w[0].0)
                .map(|f| f.1.id.clone())
                .collect();
            ids.sort();
            return Err(SdError::DuplicateDriveFiles {
                path: w[0].0.clone(),
                file_ids: ids,
            });
        }
    }

    let file_paths: Vec<String> = found.iter().filter(|f| !f.2).map(|f| f.0.clone()).collect();
    if let Some((a, b)) = detect_case_collisions(&file_paths).into_iter().next() {
        return Err(SdError::PathCollision { paths: vec![a, b] });
    }

    let mut entries = BTreeMap::new();
    for (path, file, is_folder) in found {
        if is_folder {
            continue;
        }
        let is_gdoc_pointer = is_native_google_workspace(&file.mime_type);
        let pointer_bytes = if is_gdoc_pointer { Some(to_pointer_bytes(file)?) } else { None };
        let expected_md5 = match &pointer_bytes {
            Some(b) => Some(md5_hex(b)),
            None => file.md5_checksum.clone(),
        };
        entries.insert(
            path.clone(),
            ScannedEntry {
                path,
                drive_file: file.clone(),
                is_gdoc_pointer,
                expected_md5,
                pointer_bytes,
            },
        );
    }

    let parent_folder_mtime = client.get_file_meta(repo_folder_id).await?.modified_time;
    Ok(DriveScanResult {
        entries,
        parent_folder_mtime,
    })
}

pub fn tree_map(tree: Option<&Tree>) -> BTreeMap<&str, &TreeEntry> {
    tree.map(|t| t.entries.iter().map(|e| (e.path.as_str(), e)).collect())
        .unwrap_or_default()
}

/// Compares scanned Drive entries with a base tree by md5: returns `(added, modified, deleted)` paths.
pub fn classify_changes(
    entries: &BTreeMap<String, ScannedEntry>,
    base: &BTreeMap<&str, &TreeEntry>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    for (path, e) in entries {
        match base.get(path.as_str()) {
            None => added.push(path.clone()),
            Some(b) if Some(&b.md5) != e.expected_md5.as_ref() => modified.push(path.clone()),
            Some(_) => {}
        }
    }
    let deleted = base
        .keys()
        .filter(|p| !entries.contains_key(**p))
        .map(|p| p.to_string())
        .collect();
    (added, modified, deleted)
}

fn normalize_ts(s: &str) -> String {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|_| s.to_string())
}

/// Compares the live Drive tree with `base_tree` and, if they differ, builds the deterministic
/// `C_web` commit (identical for every teammate that sees the same Drive state).
pub async fn detect_and_build_web_commit(
    client: &dyn DriveClient,
    repo_folder_id: &str,
    base_commit: Option<&ObjectId>,
    base_tree: Option<&Tree>,
    refs_updated_at: &str,
    ignore: &IgnoreMatcher,
    gdoc_mode: GdocMode,
) -> SdResult<Option<WebDriftReport>> {
    let scan = scan_live_tree(client, repo_folder_id, ignore, gdoc_mode).await?;
    let base = tree_map(base_tree);
    let (added, modified, deleted) = classify_changes(&scan.entries, &base);
    if added.is_empty() && modified.is_empty() && deleted.is_empty() {
        return Ok(None);
    }

    let changed: Vec<&String> = added.iter().chain(modified.iter()).collect();
    let fetched: Vec<SdResult<(String, Vec<u8>)>> = stream::iter(changed.iter().copied())
        .map(|path| {
            let e = &scan.entries[path];
            async move {
                let bytes = match &e.pointer_bytes {
                    Some(b) => b.clone(),
                    None => client.download_bytes(&e.drive_file.id).await?,
                };
                if let Some(want) = &e.expected_md5 {
                    if &md5_hex(&bytes) != want {
                        return Err(SdError::Other(format!(
                            "'{path}' changed on Drive while downloading; retry"
                        )));
                    }
                }
                Ok((path.clone(), bytes))
            }
        })
        .buffered(DOWNLOAD_CONCURRENCY)
        .collect()
        .await;

    let mut new_entries: BTreeMap<String, TreeEntry> = BTreeMap::new();
    for (path, e) in &scan.entries {
        if let Some(b) = base.get(path.as_str()) {
            if Some(&b.md5) == e.expected_md5.as_ref() {
                new_entries.insert(path.clone(), (*b).clone());
            }
        }
    }
    let mut downloaded_blobs = Vec::new();
    for r in fetched {
        let (path, bytes) = r?;
        let blob = sha256_id(&bytes);
        new_entries.insert(
            path.clone(),
            TreeEntry {
                path: path.clone(),
                blob: blob.clone(),
                md5: md5_hex(&bytes),
                size: bytes.len() as u64,
                executable: base.get(path.as_str()).is_some_and(|b| b.executable),
            },
        );
        downloaded_blobs.push((blob, bytes));
    }

    let new_tree = Tree::new(new_entries.into_values().collect());
    let new_tree_id = sha256_id(&new_tree.canonical_bytes()?);

    // Newest changed file decides timestamp and author; ties break on file id.
    let newest = changed
        .iter()
        .map(|p| &scan.entries[*p].drive_file)
        .max_by(|a, b| a.modified_time.cmp(&b.modified_time).then_with(|| a.id.cmp(&b.id)));
    let (timestamp, author) = match newest {
        Some(f) => (
            normalize_ts(&f.modified_time),
            f.last_modifying_user
                .as_ref()
                .map(|u| Author {
                    name: u.display_name.clone(),
                    email: u.email.clone(),
                })
                .unwrap_or_else(fallback_author),
        ),
        // Delete-only: refs.updated_at is the one timestamp every teammate agrees on.
        None => (normalize_ts(refs_updated_at), fallback_author()),
    };

    let mut parts = Vec::new();
    for (label, list) in [("added", &added), ("modified", &modified), ("deleted", &deleted)] {
        if !list.is_empty() {
            parts.push(format!("{label}: {}", list.join(", ")));
        }
    }
    let message = format!(
        "sync(drive-web): +{} ~{} -{} ({})",
        added.len(),
        modified.len(),
        deleted.len(),
        parts.join("; ")
    );

    let web_commit = Commit {
        version: 1,
        tree: new_tree_id.clone(),
        parents: base_commit.cloned().into_iter().collect(),
        author,
        timestamp,
        message,
        source: CommitSource::DriveWeb,
    };
    let web_commit_id = sha256_id(&web_commit.canonical_bytes()?);

    Ok(Some(WebDriftReport {
        web_commit,
        web_commit_id,
        new_tree,
        new_tree_id,
        downloaded_blobs,
        added,
        modified,
        deleted,
        scanned_entries: scan.entries,
    }))
}

fn fallback_author() -> Author {
    Author {
        name: FALLBACK_AUTHOR_NAME.into(),
        email: FALLBACK_AUTHOR_EMAIL.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::mock::MockDriveClient;
    use crate::drive::types::{DriveRole, DriveUser};

    fn user(n: &str) -> DriveUser {
        DriveUser {
            display_name: n.into(),
            email: format!("{n}@x.com"),
        }
    }

    async fn drift(
        c: &MockDriveClient,
        repo: &str,
        base: Option<(&ObjectId, &Tree)>,
    ) -> SdResult<Option<WebDriftReport>> {
        detect_and_build_web_commit(
            c,
            repo,
            base.map(|b| b.0),
            base.map(|b| b.1),
            "2026-12-08T10:00:00Z",
            &IgnoreMatcher::from_patterns("").unwrap(),
            GdocMode::Pointer,
        )
        .await
    }

    #[tokio::test] // Review Focus #1 & #4
    async fn deterministic_web_commit_for_delete_only_edit_and_invalid_path_rejection() {
        let alice = MockDriveClient::new(user("alice"));
        let bob = alice.clone_as(user("bob"), DriveRole::Editor);
        let repo = alice.create_folder("root", "repo").await.unwrap();
        let sd = alice.create_folder(&repo.id, ".sd").await.unwrap();
        alice.create_file(&sd.id, "refs.json", "application/json", b"{}").await.unwrap();
        let docs = alice.create_folder(&repo.id, "docs").await.unwrap();
        alice.create_file(&docs.id, "a.md", "text/plain", b"A").await.unwrap();
        let b = alice.create_file(&repo.id, "b.txt", "text/plain", b"B").await.unwrap();

        // Initial ingest: no base, everything is added, .sd/ is ignored.
        let first = drift(&alice, &repo.id, None).await.unwrap().unwrap();
        assert_eq!(first.added, vec!["b.txt", "docs/a.md"]);
        assert!(first.web_commit.parents.is_empty());
        assert_eq!(first.downloaded_blobs.len(), 2);
        assert!(drift(&bob, &repo.id, Some((&first.web_commit_id, &first.new_tree))).await.unwrap().is_none());

        // Delete-only web edit: same C_web for both teammates, timestamp from refs.updated_at.
        alice.simulate_web_delete(&b.id, user("bob")).unwrap();
        let base = Some((&first.web_commit_id, &first.new_tree));
        let ra = drift(&alice, &repo.id, base).await.unwrap().unwrap();
        let rb = drift(&bob, &repo.id, base).await.unwrap().unwrap();
        assert_eq!(ra.deleted, vec!["b.txt"]);
        assert_eq!(ra.web_commit_id, rb.web_commit_id);
        assert_eq!(ra.web_commit.timestamp, "2026-12-08T10:00:00Z");
        assert_eq!(ra.web_commit.parents, vec![first.web_commit_id.clone()]);
        assert_eq!(ra.web_commit.message, "sync(drive-web): +0 ~0 -1 (deleted: b.txt)");

        // Edit: only the modified file is downloaded; author is the last modifier.
        let a_id = alice.find_children(&docs.id, Some("a.md")).await.unwrap()[0].id.clone();
        alice.simulate_web_edit(&a_id, b"A2", user("bob")).unwrap();
        let re = drift(&alice, &repo.id, base).await.unwrap().unwrap();
        assert_eq!(re.modified, vec!["docs/a.md"]);
        assert_eq!(re.downloaded_blobs.len(), 1);
        assert_eq!(re.web_commit.author.email, "bob@x.com");

        // Duplicate names -> both fileIds reported.
        let dup = alice.simulate_duplicate_file(&repo.id, "b.txt", "text/plain", b"B2", user("bob")).unwrap();
        alice.simulate_web_upload(&repo.id, "b.txt", "text/plain", b"B3", user("bob")).unwrap();
        match scan_live_tree(&alice, &repo.id, &IgnoreMatcher::from_patterns("").unwrap(), GdocMode::Pointer).await {
            Err(SdError::DuplicateDriveFiles { path, file_ids }) => {
                assert_eq!(path, "b.txt");
                assert_eq!(file_ids.len(), 2);
                assert!(file_ids.contains(&dup.id));
            }
            other => panic!("expected DuplicateDriveFiles, got {other:?}"),
        }
    }

    #[tokio::test] // Review Focus #4
    async fn scan_rejects_illegal_names_and_case_collisions() {
        let ign = IgnoreMatcher::from_patterns("").unwrap();
        let c = MockDriveClient::new(user("alice"));
        let repo = c.create_folder("root", "repo").await.unwrap();
        c.create_file(&repo.id, "bad:name?.txt", "text/plain", b"x").await.unwrap();
        assert!(matches!(
            scan_live_tree(&c, &repo.id, &ign, GdocMode::Pointer).await,
            Err(SdError::InvalidPath { .. })
        ));

        let c = MockDriveClient::new(user("alice"));
        let repo = c.create_folder("root", "repo").await.unwrap();
        c.create_file(&repo.id, "A.txt", "text/plain", b"x").await.unwrap();
        c.create_file(&repo.id, "a.txt", "text/plain", b"y").await.unwrap();
        assert!(matches!(
            scan_live_tree(&c, &repo.id, &ign, GdocMode::Pointer).await,
            Err(SdError::PathCollision { .. })
        ));

        // Native docs: pointer file in pointer mode, skipped in ignore mode.
        let c = MockDriveClient::new(user("alice"));
        let repo = c.create_folder("root", "repo").await.unwrap();
        c.create_file(&repo.id, "Spec", "application/vnd.google-apps.document", b"").await.unwrap();
        let s = scan_live_tree(&c, &repo.id, &ign, GdocMode::Pointer).await.unwrap();
        assert!(s.entries["Spec.gdoc.json"].is_gdoc_pointer);
        let s = scan_live_tree(&c, &repo.id, &ign, GdocMode::Ignore).await.unwrap();
        assert!(s.entries.is_empty());
    }
}
