use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::core::diff::{diff_trees, format_unified_diff, TreeDiff};
use crate::core::ignore::IgnoreMatcher;
use crate::core::object::{sha256_id, Author, Commit, CommitSource, ObjectId, Tree, TreeEntry};
use crate::core::path::{detect_case_collisions, normalize_rel_path, validate_platform_path};
use crate::core::store::ObjectStore;
use crate::error::{SdError, SdResult};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Repository-local configuration persisted in `.sd/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalConfig {
    pub repo_id: Option<String>,
    pub repo_folder_id: Option<String>,
    pub default_branch: String,
    pub author_name: String,
    pub author_email: String,
}

/// Single staged entry persisted in `.sd/index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub path: String,
    pub blob: ObjectId,
    pub md5: String,
    pub size: u64,
    pub executable: bool,
}

/// Staging index persisted in `.sd/index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Index {
    pub entries: BTreeMap<String, IndexEntry>,
}

impl Index {
    /// Converts the staging index into a sorted `Tree`.
    pub fn to_tree(&self) -> Tree {
        let entries = self
            .entries
            .values()
            .map(|e| TreeEntry {
                path: e.path.clone(),
                blob: e.blob.clone(),
                md5: e.md5.clone(),
                size: e.size,
                executable: e.executable,
            })
            .collect();
        Tree::new(entries)
    }
}

/// Cached metadata of a single Google Drive file/folder entry in `.sd/drive_state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveEntryState {
    pub file_id: String,
    pub parent_id: String,
    pub md5: Option<String>,
    pub modified_time: String,
    pub size: u64,
    pub mime_type: String,
    pub is_folder: bool,
}

/// Synced Google Drive tree state persisted in `.sd/drive_state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DriveState {
    pub last_synced_commit: Option<ObjectId>,
    pub entries: BTreeMap<String, DriveEntryState>,
}

/// Current `.sd/HEAD` pointer state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadState {
    Branch(String),
    Detached(ObjectId),
}

/// Summary of repository status across HEAD, staging index, working tree, and conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    pub branch: Option<String>,
    pub head_commit: Option<ObjectId>,
    pub staged: TreeDiff,
    pub unstaged_modified: Vec<String>,
    pub unstaged_deleted: Vec<String>,
    pub untracked: Vec<String>,
    pub conflicts: Vec<String>,
}

/// Handle to an initialized local SourceDriver repository.
#[derive(Debug, Clone)]
pub struct LocalRepo {
    root: PathBuf,
    sd_dir: PathBuf,
    store: ObjectStore,
}

impl LocalRepo {
    /// Initializes a new repository at `root` with `default_branch`.
    pub fn init(root: &Path, default_branch: &str) -> SdResult<Self> {
        validate_branch_name(default_branch)?;
        let sd_dir = root.join(".sd");
        if sd_dir.join("HEAD").exists() {
            return Err(SdError::Other(format!(
                "repository already initialized at '{}'",
                root.display()
            )));
        }

        fs::create_dir_all(sd_dir.join("refs").join("heads"))?;
        fs::create_dir_all(sd_dir.join("refs").join("remotes").join("drive"))?;

        let store = ObjectStore::new(&sd_dir);
        store.init_dirs()?;

        let repo = Self {
            root: root.to_path_buf(),
            sd_dir,
            store,
        };

        let config = LocalConfig {
            repo_id: None,
            repo_folder_id: None,
            default_branch: default_branch.to_string(),
            author_name: default_author_name(),
            author_email: default_author_email(),
        };
        repo.save_config(&config)?;
        repo.save_index(&Index::default())?;
        repo.save_drive_state(&DriveState::default())?;
        repo.set_head(&HeadState::Branch(default_branch.to_string()))?;

        Ok(repo)
    }

    /// Opens an existing repository by searching `start` and its ancestor directories.
    pub fn open(start: &Path) -> SdResult<Self> {
        let abs_start = if start.is_relative() {
            std::env::current_dir()?.join(start)
        } else {
            start.to_path_buf()
        };

        for dir in abs_start.ancestors() {
            let sd_dir = dir.join(".sd");
            if sd_dir.join("HEAD").is_file() && sd_dir.join("config.json").is_file() {
                let store = ObjectStore::new(&sd_dir);
                return Ok(Self {
                    root: dir.to_path_buf(),
                    sd_dir,
                    store,
                });
            }
        }

        Err(SdError::NotARepo)
    }

    /// Returns the working tree root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the `.sd` metadata directory path.
    pub fn sd_dir(&self) -> &Path {
        &self.sd_dir
    }

    /// Returns a reference to the content-addressed object store.
    pub fn store(&self) -> &ObjectStore {
        &self.store
    }

    /// Loads `.sd/config.json`.
    pub fn load_config(&self) -> SdResult<LocalConfig> {
        let bytes = fs::read(self.sd_dir.join("config.json"))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Atomically saves `.sd/config.json`.
    pub fn save_config(&self, config: &LocalConfig) -> SdResult<()> {
        let bytes = serde_json::to_vec_pretty(config)?;
        atomic_write(&self.sd_dir.join("config.json"), &bytes)
    }

    /// Loads `.sd/index.json`.
    pub fn load_index(&self) -> SdResult<Index> {
        let path = self.sd_dir.join("index.json");
        if !path.exists() {
            return Ok(Index::default());
        }
        let bytes = fs::read(&path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Atomically saves `.sd/index.json`.
    pub fn save_index(&self, index: &Index) -> SdResult<()> {
        let bytes = serde_json::to_vec_pretty(index)?;
        atomic_write(&self.sd_dir.join("index.json"), &bytes)
    }

    /// Loads `.sd/drive_state.json`.
    pub fn load_drive_state(&self) -> SdResult<DriveState> {
        let path = self.sd_dir.join("drive_state.json");
        if !path.exists() {
            return Ok(DriveState::default());
        }
        let bytes = fs::read(&path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Atomically saves `.sd/drive_state.json`.
    pub fn save_drive_state(&self, state: &DriveState) -> SdResult<()> {
        let bytes = serde_json::to_vec_pretty(state)?;
        atomic_write(&self.sd_dir.join("drive_state.json"), &bytes)
    }

    /// Loads `.sdignore` plus implicit `.sd/` and `.git/` rules from `self.root`.
    pub fn ignore_matcher(&self) -> SdResult<IgnoreMatcher> {
        IgnoreMatcher::from_root(&self.root)
    }

    /// Reads `.sd/HEAD`.
    pub fn head(&self) -> SdResult<HeadState> {
        let raw = fs::read_to_string(self.sd_dir.join("HEAD"))?;
        let trimmed = raw.trim();
        if let Some(target) = trimmed.strip_prefix("ref:") {
            let ref_path = target.trim();
            let branch = ref_path
                .strip_prefix("refs/heads/")
                .ok_or_else(|| SdError::Other(format!("invalid HEAD ref '{ref_path}'")))?;
            validate_branch_name(branch)?;
            Ok(HeadState::Branch(branch.to_string()))
        } else {
            let oid = ObjectId::parse(trimmed)?;
            Ok(HeadState::Detached(oid))
        }
    }

    /// Atomically updates `.sd/HEAD`.
    pub fn set_head(&self, head: &HeadState) -> SdResult<()> {
        let content = match head {
            HeadState::Branch(branch) => {
                validate_branch_name(branch)?;
                format!("ref: refs/heads/{branch}\n")
            }
            HeadState::Detached(oid) => {
                oid.validate()?;
                format!("{oid}\n")
            }
        };
        atomic_write(&self.sd_dir.join("HEAD"), content.as_bytes())
    }

    /// Resolves `HEAD` to its commit `ObjectId`, or `None` for an unborn branch.
    pub fn resolve_head_commit(&self) -> SdResult<Option<ObjectId>> {
        match self.head()? {
            HeadState::Branch(branch) => self.read_ref(&format!("refs/heads/{branch}")),
            HeadState::Detached(oid) => Ok(Some(oid)),
        }
    }

    /// Reads a ref relative to `.sd/` (for example `"refs/heads/main"`).
    pub fn read_ref(&self, ref_rel_path: &str) -> SdResult<Option<ObjectId>> {
        let path = self.ref_path(ref_rel_path)?;
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let oid = ObjectId::parse(raw.trim())?;
        Ok(Some(oid))
    }

    /// Atomically writes a ref relative to `.sd/`.
    pub fn write_ref(&self, ref_rel_path: &str, oid: &ObjectId) -> SdResult<()> {
        oid.validate()?;
        let path = self.ref_path(ref_rel_path)?;
        atomic_write(&path, format!("{oid}\n").as_bytes())
    }

    /// Deletes a local branch `name` if it exists and is not currently checked out.
    pub fn delete_branch(&self, name: &str) -> SdResult<()> {
        validate_branch_name(name)?;
        if let HeadState::Branch(cur) = self.head()? {
            if cur == name {
                return Err(SdError::Other(format!(
                    "cannot delete checked-out branch '{name}'"
                )));
            }
        }
        let path = self.ref_path(&format!("refs/heads/{name}"))?;
        if !path.is_file() {
            return Err(SdError::Other(format!("branch '{name}' not found")));
        }
        fs::remove_file(&path)?;
        prune_empty_parents(&path, &self.sd_dir.join("refs").join("heads"));
        Ok(())
    }

    /// Lists all local branches as `(name, commit_oid, is_current)` sorted by name.
    pub fn list_branches(&self) -> SdResult<Vec<(String, ObjectId, bool)>> {
        let heads_dir = self.sd_dir.join("refs").join("heads");
        let current = match self.head()? {
            HeadState::Branch(b) => Some(b),
            HeadState::Detached(_) => None,
        };
        let mut branches = Vec::new();
        if heads_dir.is_dir() {
            collect_branch_refs(&heads_dir, &heads_dir, &current, &mut branches)?;
        }
        branches.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(branches)
    }

    /// Creates a new branch `name` pointing to `target` (or current `HEAD` commit).
    pub fn create_branch(&self, name: &str, target: Option<&ObjectId>) -> SdResult<ObjectId> {
        validate_branch_name(name)?;
        let ref_rel = format!("refs/heads/{name}");
        if self.read_ref(&ref_rel)?.is_some() {
            return Err(SdError::Other(format!("branch '{name}' already exists")));
        }

        let oid = match target {
            Some(oid) => {
                oid.validate()?;
                oid.clone()
            }
            None => self.resolve_head_commit()?.ok_or_else(|| {
                SdError::Other("cannot create branch: HEAD has no commits yet".into())
            })?,
        };
        self.store.read_commit(&oid)?;
        self.write_ref(&ref_rel, &oid)?;
        Ok(oid)
    }

    /// Stages files or directories into `.sd/index.json`, honoring `.sdignore` and path rules.
    pub fn stage_paths(&self, paths: &[&Path]) -> SdResult<()> {
        let mut index = self.load_index()?;
        let ignore = self.ignore_matcher()?;
        let conflict_paths: HashSet<String> =
            self.read_conflict_paths()?.into_iter().collect();
        let mut resolved_paths = HashSet::new();

        for path in paths {
            match self.resolve_input_path(path)? {
                None => {
                    let disk_files = self.scan_worktree_files(&ignore)?;
                    self.sync_scanned_entries(&disk_files, None, &mut index, &mut resolved_paths)?;
                    self.resolve_conflicts_in_scope(
                        &disk_files,
                        None,
                        None,
                        &conflict_paths,
                        &mut index,
                        &mut resolved_paths,
                    )?;
                }
                Some(rel) => {
                    let abs = rel_to_os_path(&self.root, &rel);
                    if is_implicit_sd_or_git(&rel) {
                        continue;
                    }

                    if abs.is_dir() {
                        let prefix = format!("{rel}/");
                        let mut disk_files = BTreeMap::new();
                        if !ignore.is_ignored(&rel, true) {
                            scan_dir_files(&abs, &rel, &ignore, &mut disk_files)?;
                        }
                        let scanned: BTreeSet<String> = disk_files.into_keys().collect();
                        self.sync_scanned_entries(
                            &scanned,
                            Some(&prefix),
                            &mut index,
                            &mut resolved_paths,
                        )?;
                        self.resolve_conflicts_in_scope(
                            &scanned,
                            Some(&prefix),
                            Some(&rel),
                            &conflict_paths,
                            &mut index,
                            &mut resolved_paths,
                        )?;
                    } else if abs.is_file() {
                        if !ignore.is_ignored(&rel, false)
                            || index.entries.contains_key(&rel)
                            || conflict_paths.contains(&rel)
                        {
                            self.stage_single_file(&rel, &mut index)?;
                            resolved_paths.insert(rel);
                        }
                    } else {
                        let prefix = format!("{rel}/");
                        let mut matched_deleted = false;
                        if index.entries.remove(&rel).is_some() {
                            resolved_paths.insert(rel.clone());
                            matched_deleted = true;
                        }
                        let under_dir: Vec<String> = index
                            .entries
                            .keys()
                            .filter(|k| k.starts_with(&prefix))
                            .cloned()
                            .collect();
                        for k in under_dir {
                            index.entries.remove(&k);
                            resolved_paths.insert(k);
                            matched_deleted = true;
                        }
                        for c in &conflict_paths {
                            if c == &rel || c.starts_with(&prefix) {
                                resolved_paths.insert(c.clone());
                                matched_deleted = true;
                            }
                        }
                        if !matched_deleted {
                            return Err(SdError::Other(format!(
                                "pathspec '{rel}' did not match any files"
                            )));
                        }
                    }
                }
            }
        }

        let all_paths: Vec<String> = index.entries.keys().cloned().collect();
        let collisions = detect_case_collisions(&all_paths);
        if let Some((a, b)) = collisions.into_iter().next() {
            return Err(SdError::PathCollision { paths: vec![a, b] });
        }

        self.save_index(&index)?;
        self.clear_resolved_conflicts(&resolved_paths)?;
        Ok(())
    }

    /// Removes tracked paths from the index (and from disk unless `cached_only` is true).
    pub fn remove_paths(&self, paths: &[&Path], cached_only: bool) -> SdResult<()> {
        let mut index = self.load_index()?;
        let conflict_paths = self.read_conflict_paths()?;
        let mut to_remove = Vec::new();
        let mut conflict_only_resolved = Vec::new();

        for path in paths {
            let rel = match self.resolve_input_path(path)? {
                Some(r) => r,
                None => {
                    return Err(SdError::InvalidPath {
                        path: ".".into(),
                        reason: "cannot remove repository root".into(),
                    })
                }
            };
            let prefix = format!("{rel}/");
            let matched: Vec<String> = index
                .entries
                .keys()
                .filter(|k| *k == &rel || k.starts_with(&prefix))
                .cloned()
                .collect();
            let matched_conflicts: Vec<String> = conflict_paths
                .iter()
                .filter(|c| *c == &rel || c.starts_with(&prefix))
                .cloned()
                .collect();
            if matched.is_empty() && matched_conflicts.is_empty() {
                return Err(SdError::Other(format!(
                    "pathspec '{rel}' did not match any tracked files"
                )));
            }
            to_remove.extend(matched);
            conflict_only_resolved.extend(matched_conflicts);
        }

        let mut removed_set = HashSet::new();
        for rel in to_remove {
            index.entries.remove(&rel);
            if !cached_only {
                let disk_path = rel_to_os_path(&self.root, &rel);
                if disk_path.is_file() {
                    fs::remove_file(&disk_path)?;
                    prune_empty_parents(&disk_path, &self.root);
                }
            }
            removed_set.insert(rel);
        }
        removed_set.extend(conflict_only_resolved);

        self.save_index(&index)?;
        self.clear_resolved_conflicts(&removed_set)?;
        Ok(())
    }

    /// Computes repository status across `HEAD`, staging index, working tree, and merge conflicts.
    pub fn status(&self) -> SdResult<StatusReport> {
        let branch = match self.head()? {
            HeadState::Branch(b) => Some(b),
            HeadState::Detached(_) => None,
        };
        let head_commit = self.resolve_head_commit()?;
        let head_tree = self.load_tree_for_commit(head_commit.as_ref())?;
        let index = self.load_index()?;
        let index_tree = index.to_tree();
        let staged = diff_trees(&head_tree, &index_tree);

        let ignore = self.ignore_matcher()?;
        let worktree_files = self.scan_worktree_files(&ignore)?;

        let mut unstaged_modified = Vec::new();
        let mut unstaged_deleted = Vec::new();
        let mut untracked = Vec::new();

        for (path, entry) in &index.entries {
            let disk_path = rel_to_os_path(&self.root, path);
            if !disk_path.is_file() {
                unstaged_deleted.push(path.clone());
                continue;
            }
            let bytes = fs::read(&disk_path)?;
            let exec = is_file_executable(&disk_path, entry.executable);
            if bytes.len() as u64 != entry.size
                || sha256_id(&bytes) != entry.blob
                || exec != entry.executable
            {
                unstaged_modified.push(path.clone());
            }
        }

        for path in worktree_files {
            if !index.entries.contains_key(&path) {
                untracked.push(path);
            }
        }

        let conflicts = self.read_conflict_paths()?;

        Ok(StatusReport {
            branch,
            head_commit,
            staged,
            unstaged_modified,
            unstaged_deleted,
            untracked,
            conflicts,
        })
    }

    /// Returns unified diff between staging index and working tree.
    pub fn diff_worktree(&self) -> SdResult<String> {
        let index = self.load_index()?;
        let mut out = String::new();

        for (path, entry) in &index.entries {
            let old_bytes = self.store.read_blob(&entry.blob)?;
            let disk_path = rel_to_os_path(&self.root, path);
            let new_bytes = if disk_path.is_file() {
                fs::read(&disk_path)?
            } else {
                Vec::new()
            };
            if old_bytes != new_bytes {
                out.push_str(&format_unified_diff(path, &old_bytes, &new_bytes));
            }
        }

        Ok(out)
    }

    /// Returns unified diff between `HEAD` tree and staging index.
    pub fn diff_staged(&self) -> SdResult<String> {
        let head_commit = self.resolve_head_commit()?;
        let head_tree = self.load_tree_for_commit(head_commit.as_ref())?;
        let index = self.load_index()?;
        let diff = diff_trees(&head_tree, &index.to_tree());

        enum Change<'a> {
            Added(&'a TreeEntry),
            Modified(&'a TreeEntry, &'a TreeEntry),
            Deleted(&'a TreeEntry),
        }

        let mut by_path: BTreeMap<&str, Change<'_>> = BTreeMap::new();
        for e in &diff.added {
            by_path.insert(&e.path, Change::Added(e));
        }
        for (old_e, new_e) in &diff.modified {
            by_path.insert(&new_e.path, Change::Modified(old_e, new_e));
        }
        for e in &diff.deleted {
            by_path.insert(&e.path, Change::Deleted(e));
        }

        let mut out = String::new();
        for (path, change) in by_path {
            let (old_bytes, new_bytes) = match change {
                Change::Added(new_e) => (Vec::new(), self.store.read_blob(&new_e.blob)?),
                Change::Modified(old_e, new_e) => (
                    self.store.read_blob(&old_e.blob)?,
                    self.store.read_blob(&new_e.blob)?,
                ),
                Change::Deleted(old_e) => (self.store.read_blob(&old_e.blob)?, Vec::new()),
            };
            out.push_str(&format_unified_diff(path, &old_bytes, &new_bytes));
        }

        Ok(out)
    }

    /// Creates a commit from the current staging index and advances `HEAD`.
    pub fn commit(
        &self,
        message: &str,
        parents_override: Option<Vec<ObjectId>>,
    ) -> SdResult<ObjectId> {
        let conflicts = self.read_conflict_paths()?;
        if !conflicts.is_empty() {
            return Err(SdError::MergeConflicts(conflicts));
        }
        if message.trim().is_empty() {
            return Err(SdError::Other("commit message must not be empty".into()));
        }

        let config = self.load_config()?;
        let index = self.load_index()?;
        let tree = index.to_tree();
        let tree_oid = self.store.write_tree(&tree)?;

        let parents = match parents_override {
            Some(p) => {
                for oid in &p {
                    oid.validate()?;
                }
                p
            }
            None => {
                let mut p = Vec::new();
                if let Some(head_oid) = self.resolve_head_commit()? {
                    p.push(head_oid);
                }
                if let Some(merge_head) = self.read_merge_head()? {
                    if !p.contains(&merge_head) {
                        p.push(merge_head);
                    }
                }
                p
            }
        };

        let commit = Commit {
            version: 1,
            tree: tree_oid,
            parents,
            author: Author {
                name: config.author_name,
                email: config.author_email,
            },
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            message: message.to_string(),
            source: CommitSource::Cli,
        };
        let commit_oid = self.store.write_commit(&commit)?;
        self.advance_head(&commit_oid)?;
        self.clear_merge_state()?;
        Ok(commit_oid)
    }

    /// Traverses commit history from `HEAD` up to `max_count` commits.
    pub fn log(&self, max_count: usize) -> SdResult<Vec<(ObjectId, Commit)>> {
        if max_count == 0 {
            return Ok(Vec::new());
        }
        let Some(head_oid) = self.resolve_head_commit()? else {
            return Ok(Vec::new());
        };

        #[derive(Clone, Eq, PartialEq)]
        struct LogItem {
            timestamp: String,
            seq: usize,
            oid: ObjectId,
            commit: Commit,
        }

        impl Ord for LogItem {
            fn cmp(&self, other: &Self) -> Ordering {
                self.timestamp
                    .cmp(&other.timestamp)
                    .then_with(|| other.seq.cmp(&self.seq))
                    .then_with(|| self.oid.cmp(&other.oid))
            }
        }

        impl PartialOrd for LogItem {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        let mut seq = 0usize;
        let head_commit = self.store.read_commit(&head_oid)?;
        let mut heap = BinaryHeap::new();
        let mut seen = HashSet::new();
        seen.insert(head_oid.clone());
        heap.push(LogItem {
            timestamp: head_commit.timestamp.clone(),
            seq,
            oid: head_oid,
            commit: head_commit,
        });

        let mut result = Vec::new();
        while let Some(item) = heap.pop() {
            let parents = item.commit.parents.clone();
            result.push((item.oid, item.commit));
            if result.len() >= max_count {
                break;
            }
            for parent_oid in parents {
                if seen.insert(parent_oid.clone()) {
                    let parent_commit = self.store.read_commit(&parent_oid)?;
                    seq += 1;
                    heap.push(LogItem {
                        timestamp: parent_commit.timestamp.clone(),
                        seq,
                        oid: parent_oid,
                        commit: parent_commit,
                    });
                }
            }
        }

        Ok(result)
    }

    /// Switches to `target` (branch name or commit ID), or creates & switches to a new branch if `create_branch` is true.
    pub fn checkout(&self, target: &str, create_branch: bool) -> SdResult<ObjectId> {
        let conflicts = self.read_conflict_paths()?;
        if !conflicts.is_empty() {
            return Err(SdError::MergeConflicts(conflicts));
        }

        if create_branch {
            let oid = self.create_branch(target, None)?;
            self.set_head(&HeadState::Branch(target.to_string()))?;
            return Ok(oid);
        }

        let (target_oid, new_head) =
            if let Some(branch_oid) = self.read_ref(&format!("refs/heads/{target}"))? {
                (branch_oid, HeadState::Branch(target.to_string()))
            } else if let Ok(oid) = ObjectId::parse(target) {
                self.store.read_commit(&oid)?;
                (oid.clone(), HeadState::Detached(oid))
            } else {
                return Err(SdError::Other(format!(
                    "unknown branch or commit '{target}'"
                )));
            };

        let target_commit = self.store.read_commit(&target_oid)?;
        let target_tree = self.store.read_tree(&target_commit.tree)?;
        let current_head = self.resolve_head_commit()?;
        let base_tree = self.load_tree_for_commit(current_head.as_ref())?;

        self.materialize_tree(&target_tree, Some(&base_tree))?;
        self.set_head(&new_head)?;
        Ok(target_oid)
    }

    /// Finds the Lowest Common Ancestor (merge base) of commits `a` and `b` via BFS over parent links.
    pub fn find_lca(&self, a: &ObjectId, b: &ObjectId) -> SdResult<Option<ObjectId>> {
        if a == b {
            self.store.read_commit(a)?;
            return Ok(Some(a.clone()));
        }

        let dist_a = self.bfs_ancestors(a)?;
        let dist_b = self.bfs_ancestors(b)?;

        let common: HashSet<ObjectId> = dist_a
            .keys()
            .filter(|oid| dist_b.contains_key(*oid))
            .cloned()
            .collect();

        if common.is_empty() {
            return Ok(None);
        }

        // Any common ancestor reachable from a parent of another common ancestor is dominated.
        let mut dominated = HashSet::new();
        let mut queue = VecDeque::new();
        for oid in &common {
            let commit = self.store.read_commit(oid)?;
            for parent in commit.parents {
                if dominated.insert(parent.clone()) {
                    queue.push_back(parent);
                }
            }
        }
        while let Some(oid) = queue.pop_front() {
            let commit = self.store.read_commit(&oid)?;
            for parent in commit.parents {
                if dominated.insert(parent.clone()) {
                    queue.push_back(parent);
                }
            }
        }

        let best = common
            .into_iter()
            .filter(|oid| !dominated.contains(oid))
            .min_by(|x, y| {
                let score_x = dist_a[x] + dist_b[x];
                let score_y = dist_a[y] + dist_b[y];
                score_x.cmp(&score_y).then_with(|| x.cmp(y))
            });

        Ok(best)
    }

    /// Safely materializes `target_tree` onto the working tree and index, aborting with
    /// `SdError::DirtyWorktree` before modifying disk if any touched path has uncommitted edits.
    pub fn materialize_tree(&self, target_tree: &Tree, base_tree: Option<&Tree>) -> SdResult<()> {
        let target_paths: Vec<String> = target_tree
            .entries
            .iter()
            .map(|e| e.path.clone())
            .collect();
        for path in &target_paths {
            validate_platform_path(path)?;
        }
        if let Some((a, b)) = detect_case_collisions(&target_paths).into_iter().next() {
            return Err(SdError::PathCollision { paths: vec![a, b] });
        }

        let empty_tree = Tree::new(Vec::new());
        let base = base_tree.unwrap_or(&empty_tree);
        let diff = diff_trees(base, target_tree);
        if diff.is_empty() {
            return Ok(());
        }

        let mut index = self.load_index()?;
        let base_map: HashMap<&str, &TreeEntry> =
            base.entries.iter().map(|e| (e.path.as_str(), e)).collect();

        let mut touched: BTreeMap<&str, Option<&TreeEntry>> = BTreeMap::new();
        for e in &diff.added {
            touched.insert(e.path.as_str(), Some(e));
        }
        for (_, new_e) in &diff.modified {
            touched.insert(new_e.path.as_str(), Some(new_e));
        }
        for e in &diff.deleted {
            touched.insert(e.path.as_str(), None);
        }

        let deleted_paths: HashSet<&str> = diff.deleted.iter().map(|e| e.path.as_str()).collect();
        let mut dirty_paths = Vec::new();
        for (&path, &target_opt) in &touched {
            let base_opt = base_map.get(path).copied();
            let idx_opt = index.entries.get(path);
            if self.is_path_dirty_for_transition(
                path,
                base_opt,
                idx_opt,
                target_opt.is_some(),
                &deleted_paths,
            )? {
                dirty_paths.push(path.to_string());
            }
        }

        if !dirty_paths.is_empty() {
            return Err(SdError::DirtyWorktree { paths: dirty_paths });
        }

        // Pre-read all blobs before mutating disk or index.
        let mut blobs: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        for entry in diff
            .added
            .iter()
            .chain(diff.modified.iter().map(|(_, new_e)| new_e))
        {
            if !blobs.contains_key(&entry.blob) {
                blobs.insert(entry.blob.clone(), self.store.read_blob(&entry.blob)?);
            }
        }

        for entry in &diff.deleted {
            let disk_path = rel_to_os_path(&self.root, &entry.path);
            if disk_path.is_file() {
                fs::remove_file(&disk_path)?;
                prune_empty_parents(&disk_path, &self.root);
            }
            index.entries.remove(&entry.path);
        }

        for entry in diff
            .added
            .iter()
            .chain(diff.modified.iter().map(|(_, new_e)| new_e))
        {
            let disk_path = rel_to_os_path(&self.root, &entry.path);
            if let Some(parent) = disk_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let bytes = &blobs[&entry.blob];
            fs::write(&disk_path, bytes)?;
            set_file_executable(&disk_path, entry.executable)?;
            index.entries.insert(
                entry.path.clone(),
                IndexEntry {
                    path: entry.path.clone(),
                    blob: entry.blob.clone(),
                    md5: entry.md5.clone(),
                    size: entry.size,
                    executable: entry.executable,
                },
            );
        }

        self.save_index(&index)?;
        Ok(())
    }

    fn sync_scanned_entries(
        &self,
        scanned: &BTreeSet<String>,
        dir_prefix: Option<&str>,
        index: &mut Index,
        resolved_paths: &mut HashSet<String>,
    ) -> SdResult<()> {
        for rel in scanned {
            self.stage_single_file(rel, index)?;
            resolved_paths.insert(rel.clone());
        }

        let tracked_not_scanned: Vec<String> = index
            .entries
            .keys()
            .filter(|k| {
                let in_scope = dir_prefix.is_none_or(|p| k.starts_with(p));
                in_scope && !scanned.contains(*k)
            })
            .cloned()
            .collect();

        for rel in tracked_not_scanned {
            if !is_implicit_sd_or_git(&rel) && rel_to_os_path(&self.root, &rel).is_file() {
                self.stage_single_file(&rel, index)?;
            } else {
                index.entries.remove(&rel);
            }
            resolved_paths.insert(rel);
        }

        Ok(())
    }

    fn resolve_conflicts_in_scope(
        &self,
        scanned: &BTreeSet<String>,
        dir_prefix: Option<&str>,
        exact_rel: Option<&str>,
        conflict_paths: &HashSet<String>,
        index: &mut Index,
        resolved_paths: &mut HashSet<String>,
    ) -> SdResult<()> {
        for c in conflict_paths {
            let in_scope = match dir_prefix {
                None => true,
                Some(prefix) => c.starts_with(prefix) || exact_rel == Some(c.as_str()),
            };
            if !in_scope {
                continue;
            }
            if !scanned.contains(c) && rel_to_os_path(&self.root, c).is_file() {
                self.stage_single_file(c, index)?;
            }
            resolved_paths.insert(c.clone());
        }
        Ok(())
    }

    fn stage_single_file(&self, rel: &str, index: &mut Index) -> SdResult<()> {
        validate_platform_path(rel)?;
        let disk_path = rel_to_os_path(&self.root, rel);
        let bytes = fs::read(&disk_path)?;
        let existing_exec = index
            .entries
            .get(rel)
            .map(|e| e.executable)
            .unwrap_or(false);
        let executable = is_file_executable(&disk_path, existing_exec);
        let meta = self.store.write_blob(&bytes)?;
        index.entries.insert(
            rel.to_string(),
            IndexEntry {
                path: rel.to_string(),
                blob: meta.oid,
                md5: meta.md5,
                size: meta.size,
                executable,
            },
        );
        Ok(())
    }

    fn resolve_input_path(&self, path: &Path) -> SdResult<Option<String>> {
        if path.is_absolute() {
            let rel_path = path
                .strip_prefix(&self.root)
                .map(Path::to_path_buf)
                .or_else(|_| {
                    let canon_root = fs::canonicalize(&self.root).ok();
                    let canon_p = fs::canonicalize(path).ok();
                    match (canon_root, canon_p) {
                        (Some(r), Some(p)) => p
                            .strip_prefix(&r)
                            .map(Path::to_path_buf)
                            .map_err(|_| ()),
                        _ => Err(()),
                    }
                })
                .map_err(|_| SdError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: "path is outside repository root".into(),
                })?;
            if rel_path.as_os_str().is_empty() {
                return Ok(None);
            }
            return Ok(Some(normalize_rel_path(&rel_path)?));
        }

        let raw = path.to_string_lossy();
        let replaced = raw.replace('\\', "/");
        if replaced == "." || replaced == "./" {
            return Ok(None);
        }
        Ok(Some(normalize_rel_path(path)?))
    }

    fn scan_worktree_files(&self, ignore: &IgnoreMatcher) -> SdResult<BTreeSet<String>> {
        let mut out = BTreeMap::new();
        scan_dir_files(&self.root, "", ignore, &mut out)?;
        Ok(out.into_keys().collect())
    }

    pub(crate) fn is_path_dirty_for_transition(
        &self,
        path: &str,
        base_opt: Option<&TreeEntry>,
        idx_opt: Option<&IndexEntry>,
        will_write_to_disk: bool,
        deleted_paths: &HashSet<&str>,
    ) -> SdResult<bool> {
        let staged_dirty = match (base_opt, idx_opt) {
            (Some(b), Some(i)) => b.blob != i.blob || b.executable != i.executable,
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        };
        if staged_dirty {
            return Ok(true);
        }

        let disk_path = rel_to_os_path(&self.root, path);
        let worktree_dirty = match idx_opt {
            Some(i) => {
                if !disk_path.is_file() {
                    true
                } else {
                    let bytes = fs::read(&disk_path)?;
                    let exec = is_file_executable(&disk_path, i.executable);
                    bytes.len() as u64 != i.size
                        || sha256_id(&bytes) != i.blob
                        || exec != i.executable
                }
            }
            None => {
                will_write_to_disk
                    && (has_blocking_disk_entry(&self.root, path, deleted_paths)?
                        || has_blocking_file_ancestor(&self.root, path, deleted_paths))
            }
        };
        Ok(worktree_dirty)
    }

    pub(crate) fn advance_head(&self, commit_oid: &ObjectId) -> SdResult<()> {
        match self.head()? {
            HeadState::Branch(branch) => {
                self.write_ref(&format!("refs/heads/{branch}"), commit_oid)
            }
            HeadState::Detached(_) => self.set_head(&HeadState::Detached(commit_oid.clone())),
        }
    }

    pub(crate) fn load_tree_for_commit(&self, commit_oid: Option<&ObjectId>) -> SdResult<Tree> {
        match commit_oid {
            Some(oid) => {
                let commit = self.store.read_commit(oid)?;
                self.store.read_tree(&commit.tree)
            }
            None => Ok(Tree::new(Vec::new())),
        }
    }

    fn bfs_ancestors(&self, start: &ObjectId) -> SdResult<HashMap<ObjectId, usize>> {
        let mut dist = HashMap::new();
        let mut queue = VecDeque::new();
        dist.insert(start.clone(), 0);
        queue.push_back((start.clone(), 0usize));

        while let Some((oid, d)) = queue.pop_front() {
            let commit = self.store.read_commit(&oid)?;
            for parent in commit.parents {
                if !dist.contains_key(&parent) {
                    dist.insert(parent.clone(), d + 1);
                    queue.push_back((parent, d + 1));
                }
            }
        }

        Ok(dist)
    }

    fn ref_path(&self, ref_rel_path: &str) -> SdResult<PathBuf> {
        let replaced = ref_rel_path.replace('\\', "/");
        if replaced.is_empty() || replaced.starts_with('/') || replaced.ends_with('/') {
            return Err(SdError::Other(format!("invalid ref path '{ref_rel_path}'")));
        }
        let mut path = self.sd_dir.clone();
        for seg in replaced.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(SdError::Other(format!("invalid ref path '{ref_rel_path}'")));
            }
            path.push(seg);
        }
        Ok(path)
    }

    pub(crate) fn read_merge_head(&self) -> SdResult<Option<ObjectId>> {
        let path = self.sd_dir.join("MERGE_HEAD");
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(ObjectId::parse(raw.trim())?))
    }

    pub(crate) fn write_merge_state(
        &self,
        merge_head: &ObjectId,
        conflicts_json: &[u8],
    ) -> SdResult<()> {
        merge_head.validate()?;
        atomic_write(
            &self.sd_dir.join("MERGE_HEAD"),
            format!("{merge_head}\n").as_bytes(),
        )?;
        atomic_write(&self.sd_dir.join("merge_conflicts.json"), conflicts_json)?;
        Ok(())
    }

    pub(crate) fn read_conflict_paths(&self) -> SdResult<Vec<String>> {
        let path = self.sd_dir.join("merge_conflicts.json");
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let bytes = fs::read(&path)?;
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes)?;
        let mut paths: Vec<String> = entries
            .into_iter()
            .filter_map(|v| v.get("path").and_then(|p| p.as_str()).map(String::from))
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn clear_resolved_conflicts(&self, resolved: &HashSet<String>) -> SdResult<()> {
        if resolved.is_empty() {
            return Ok(());
        }
        let path = self.sd_dir.join("merge_conflicts.json");
        if !path.is_file() {
            return Ok(());
        }
        let bytes = fs::read(&path)?;
        let mut entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes)?;
        let orig_len = entries.len();
        entries.retain(|v| {
            v.get("path")
                .and_then(|p| p.as_str())
                .map(|p| !resolved.contains(p))
                .unwrap_or(true)
        });
        if entries.len() != orig_len {
            if entries.is_empty() {
                fs::remove_file(&path)?;
            } else {
                let updated = serde_json::to_vec_pretty(&entries)?;
                atomic_write(&path, &updated)?;
            }
        }
        Ok(())
    }

    fn clear_merge_state(&self) -> SdResult<()> {
        let merge_head = self.sd_dir.join("MERGE_HEAD");
        if merge_head.exists() {
            fs::remove_file(merge_head)?;
        }
        let conflicts = self.sd_dir.join("merge_conflicts.json");
        if conflicts.exists() {
            fs::remove_file(conflicts)?;
        }
        Ok(())
    }
}

fn scan_dir_files(
    dir: &Path,
    prefix: &str,
    ignore: &IgnoreMatcher,
    out: &mut BTreeMap<String, PathBuf>,
) -> SdResult<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_type = entry.file_type()?;
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }
        let name_os = entry.file_name();
        let name = name_os.to_str().ok_or_else(|| SdError::InvalidPath {
            path: entry.path().to_string_lossy().into_owned(),
            reason: "path is not valid UTF-8".into(),
        })?;
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let is_dir = file_type.is_dir();
        if ignore.is_ignored(&rel, is_dir) {
            continue;
        }
        if is_dir {
            scan_dir_files(&entry.path(), &rel, ignore, out)?;
        } else {
            validate_platform_path(&rel)?;
            out.insert(rel, entry.path());
        }
    }

    Ok(())
}

pub(crate) fn collect_branch_refs(
    base_dir: &Path,
    cur_dir: &Path,
    current_branch: &Option<String>,
    out: &mut Vec<(String, ObjectId, bool)>,
) -> SdResult<()> {
    for entry in fs::read_dir(cur_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_branch_refs(base_dir, &path, current_branch, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base_dir)
                .map_err(|e| SdError::Other(e.to_string()))?;
            let name = rel.to_string_lossy().replace('\\', "/");
            let raw = fs::read_to_string(&path)?;
            let oid = ObjectId::parse(raw.trim())?;
            let is_cur = current_branch.as_deref() == Some(name.as_str());
            out.push((name, oid, is_cur));
        }
    }
    Ok(())
}

fn validate_branch_name(name: &str) -> SdResult<()> {
    if name.is_empty() || name.starts_with('/') || name.ends_with('/') {
        return Err(SdError::Other(format!("invalid branch name '{name}'")));
    }
    for seg in name.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.chars().any(|c| c.is_whitespace() || (c as u32) < 0x20)
        {
            return Err(SdError::Other(format!("invalid branch name '{name}'")));
        }
    }
    Ok(())
}

fn is_implicit_sd_or_git(rel_posix: &str) -> bool {
    rel_posix == ".sd"
        || rel_posix.starts_with(".sd/")
        || rel_posix == ".git"
        || rel_posix.starts_with(".git/")
}

fn has_blocking_disk_entry(
    root: &Path,
    rel_posix: &str,
    deleted_paths: &HashSet<&str>,
) -> SdResult<bool> {
    let disk_path = rel_to_os_path(root, rel_posix);
    match fs::symlink_metadata(&disk_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            if meta.is_dir() {
                dir_has_non_deleted_entries(&disk_path, rel_posix, deleted_paths)
            } else {
                Ok(true)
            }
        }
    }
}

fn dir_has_non_deleted_entries(
    dir: &Path,
    rel_prefix: &str,
    deleted_paths: &HashSet<&str>,
) -> SdResult<bool> {
    let dir_prefix = format!("{rel_prefix}/");
    if !deleted_paths.iter().any(|d| d.starts_with(&dir_prefix)) {
        return Ok(true);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            return Ok(true);
        };
        let child_rel = format!("{dir_prefix}{name}");
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if dir_has_non_deleted_entries(&entry.path(), &child_rel, deleted_paths)? {
                return Ok(true);
            }
        } else if !deleted_paths.contains(child_rel.as_str()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_blocking_file_ancestor(root: &Path, rel_posix: &str, deleted_paths: &HashSet<&str>) -> bool {
    let mut cur = root.to_path_buf();
    let mut prefix = String::new();
    let mut segs = rel_posix.split('/').peekable();
    while let Some(seg) = segs.next() {
        cur.push(seg);
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if segs.peek().is_some() && cur.is_file() && !deleted_paths.contains(prefix.as_str()) {
            return true;
        }
    }
    false
}

pub(crate) fn rel_to_os_path(root: &Path, rel_posix: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for seg in rel_posix.split('/') {
        path.push(seg);
    }
    path
}

pub(crate) fn prune_empty_parents(file_path: &Path, stop_at: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == stop_at {
            break;
        }
        match fs::remove_dir(dir) {
            Ok(()) => cur = dir.parent(),
            Err(_) => break,
        }
    }
}

pub(crate) fn atomic_write(target: &Path, bytes: &[u8]) -> SdResult<()> {
    let parent = target
        .parent()
        .ok_or_else(|| SdError::Other("invalid target path".into()))?;
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp, bytes)?;
    if let Err(err) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn is_file_executable(path: &Path, existing_hint: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = existing_hint;
        fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        existing_hint
    }
}

pub(crate) fn set_file_executable(path: &Path, executable: bool) -> SdResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, executable);
    }
    Ok(())
}

fn default_author_name() -> String {
    for key in ["SD_AUTHOR_NAME", "GIT_AUTHOR_NAME", "USER", "USERNAME"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    "SourceDriver User".to_string()
}

fn default_author_email() -> String {
    for key in ["SD_AUTHOR_EMAIL", "GIT_AUTHOR_EMAIL"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    "user@sourcedriver.local".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::diff::diff_trees;
    use crate::core::object::{md5_hex, sha256_id};
    use crate::error::SdError;
    use tempfile::TempDir;

    #[test]
    fn local_workflow_init_add_commit_branch_diff_log_and_lca() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        // Open from nested subdirectory
        let sub = root.join("nested").join("dir");
        fs::create_dir_all(&sub).unwrap();
        let reopened = LocalRepo::open(&sub).unwrap();
        assert_eq!(reopened.root(), root);

        // Write a.txt and stage it
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        let c1 = repo.commit("initial commit", None).unwrap();

        // Create branch feat and checkout
        repo.create_branch("feat", None).unwrap();
        repo.checkout("feat", false).unwrap();
        assert_eq!(repo.head().unwrap(), HeadState::Branch("feat".into()));

        // Modify a.txt and add b.txt -> commit c2
        fs::write(root.join("a.txt"), "hello world\n").unwrap();
        fs::write(root.join("b.txt"), "branch file\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c2 = repo.commit("feat changes", None).unwrap();

        // Checkout main -> add c.txt -> commit c3
        repo.checkout("main", false).unwrap();
        assert!(!root.join("b.txt").exists());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "hello\n");

        fs::write(root.join("c.txt"), "main file\n").unwrap();
        repo.stage_paths(&[Path::new("c.txt")]).unwrap();
        let c3 = repo.commit("main changes", None).unwrap();

        assert_eq!(repo.find_lca(&c2, &c3).unwrap(), Some(c1.clone()));

        let t2 = repo
            .store()
            .read_tree(&repo.store().read_commit(&c2).unwrap().tree)
            .unwrap();
        let t3 = repo
            .store()
            .read_tree(&repo.store().read_commit(&c3).unwrap().tree)
            .unwrap();
        let d = diff_trees(&t3, &t2);
        assert_eq!(
            d.added.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["b.txt"]
        );
        assert_eq!(d.modified.len(), 1);
        assert_eq!(d.modified[0].0.path, "a.txt");
        assert_eq!(
            d.deleted
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            vec!["c.txt"]
        );

        let history = repo.log(10).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].0, c3);
        assert_eq!(history[1].0, c1);

        let branches = repo.list_branches().unwrap();
        assert_eq!(
            branches,
            vec![
                ("feat".into(), c2, false),
                ("main".into(), c3, true),
            ]
        );
    }

    #[test] // Review Focus #5
    fn checkout_aborts_when_dirty_worktree_conflicts_with_target() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        repo.commit("c1", None).unwrap();

        repo.checkout("feat", true).unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        repo.commit("c2", None).unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("a.txt"), "dirty\n").unwrap();

        let err = repo.checkout("feat", false).unwrap_err();
        assert!(
            matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["a.txt".to_string()])
        );
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "dirty\n");
        assert_eq!(repo.head().unwrap(), HeadState::Branch("main".into()));
    }

    #[test]
    fn checkout_preserves_unrelated_dirty_file_and_aborts_on_staged_conflict() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("shared.txt"), "same\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        repo.commit("c1", None).unwrap();

        repo.checkout("feat", true).unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        repo.commit("c2", None).unwrap();

        repo.checkout("main", false).unwrap();
        // Dirty unrelated file shared.txt (identical in main & feat) -> checkout succeeds and preserves edit
        fs::write(root.join("shared.txt"), "local-edit\n").unwrap();
        repo.checkout("feat", false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "v2\n");
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "local-edit\n"
        );

        // Staged edit on a.txt conflicts with main -> checkout aborts cleanly
        fs::write(root.join("a.txt"), "staged-v3\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        let err = repo.checkout("main", false).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { .. }));
        assert_eq!(repo.head().unwrap(), HeadState::Branch("feat".into()));
    }

    #[test]
    fn stage_respects_sdignore_platform_validation_and_case_collisions() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join(".sdignore"), "*.log\nbuild/\n").unwrap();
        fs::write(root.join("debug.log"), "ignored").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build").join("out.bin"), "ignored").unwrap();
        fs::write(root.join("src.txt"), "tracked\n").unwrap();

        repo.stage_paths(&[Path::new(".")]).unwrap();
        let idx = repo.load_index().unwrap();
        assert!(idx.entries.contains_key("src.txt"));
        assert!(idx.entries.contains_key(".sdignore"));
        assert!(!idx.entries.contains_key("debug.log"));
        assert!(!idx.entries.contains_key("build/out.bin"));

        // Invalid path rejected
        let err = repo.stage_paths(&[Path::new("CON.txt")]).unwrap_err();
        assert!(matches!(err, SdError::InvalidPath { .. }));

        // Case-insensitive collision with existing index entry rejected
        let mut idx = repo.load_index().unwrap();
        idx.entries.insert(
            "Readme.md".into(),
            IndexEntry {
                path: "Readme.md".into(),
                blob: sha256_id(b"hi"),
                md5: md5_hex(b"hi"),
                size: 2,
                executable: false,
            },
        );
        repo.save_index(&idx).unwrap();
        fs::write(root.join("readme.md"), "collision").unwrap();
        let err = repo.stage_paths(&[Path::new("readme.md")]).unwrap_err();
        assert!(matches!(err, SdError::PathCollision { .. }));
    }

    #[test]
    fn status_diff_rm_and_merge_conflict_guard_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "line1\n").unwrap();
        fs::write(root.join("b.txt"), "keep\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c1 = repo.commit("c1", None).unwrap();

        // Staged diff + worktree diff
        fs::write(root.join("a.txt"), "line1\nline2\n").unwrap();
        assert!(repo.diff_worktree().unwrap().contains("+line2"));
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        assert!(repo.diff_staged().unwrap().contains("+line2"));

        fs::write(root.join("untracked.txt"), "u").unwrap();
        fs::write(root.join("a.txt"), "line1\nline2\nline3\n").unwrap();
        let st = repo.status().unwrap();
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head_commit, Some(c1.clone()));
        assert_eq!(st.staged.modified.len(), 1);
        assert_eq!(st.unstaged_modified, vec!["a.txt"]);
        assert_eq!(st.untracked, vec!["untracked.txt"]);

        // remove_paths cached vs disk
        repo.remove_paths(&[Path::new("b.txt")], true).unwrap();
        assert!(root.join("b.txt").exists());
        assert!(!repo.load_index().unwrap().entries.contains_key("b.txt"));

        // Merge conflict guard & MERGE_HEAD completion
        fs::write(
            repo.sd_dir().join("merge_conflicts.json"),
            r#"[{"path":"a.txt","kind":"Text","remote_copy_path":null}]"#,
        )
        .unwrap();
        fs::write(repo.sd_dir().join("MERGE_HEAD"), format!("{c1}\n")).unwrap();
        assert_eq!(repo.status().unwrap().conflicts, vec!["a.txt"]);
        assert!(matches!(
            repo.commit("blocked", None),
            Err(SdError::MergeConflicts(_))
        ));

        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        assert!(repo.status().unwrap().conflicts.is_empty());
        let merge_cid = repo.commit("resolved merge", None).unwrap();
        let merge_commit = repo.store().read_commit(&merge_cid).unwrap();
        assert_eq!(merge_commit.parents, vec![c1]);
        assert!(!repo.sd_dir().join("MERGE_HEAD").exists());
    }

    #[test]
    fn find_lca_handles_dag_shortcut_and_unrelated_histories() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("f.txt"), "1").unwrap();
        repo.stage_paths(&[Path::new("f.txt")]).unwrap();
        let c1 = repo.commit("c1", None).unwrap();

        fs::write(root.join("f.txt"), "2").unwrap();
        repo.stage_paths(&[Path::new("f.txt")]).unwrap();
        let c2 = repo.commit("c2", None).unwrap();

        // Create branch at c1 and merge c2 into c4 (so c4 has parents [c1, c2])
        repo.create_branch("side", Some(&c1)).unwrap();
        repo.checkout("side", false).unwrap();
        let c4 = repo.commit("merge c2 into side", Some(vec![c1, c2.clone()])).unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("f.txt"), "3").unwrap();
        repo.stage_paths(&[Path::new("f.txt")]).unwrap();
        let c3 = repo.commit("c3", None).unwrap();

        // LCA of c3 (c3 -> c2 -> c1) and c4 (c4 -> [c1, c2]) must be c2, not c1
        assert_eq!(repo.find_lca(&c3, &c4).unwrap(), Some(c2));

        // Unrelated root commit
        let orphan = repo.commit("orphan", Some(vec![])).unwrap();
        assert_eq!(repo.find_lca(&c3, &orphan).unwrap(), None);
    }

    #[test]
    fn delete_branch_and_detached_checkout() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("f.txt"), "v1").unwrap();
        repo.stage_paths(&[Path::new("f.txt")]).unwrap();
        let c1 = repo.commit("c1", None).unwrap();

        repo.create_branch("feat/sub", None).unwrap();
        assert!(repo.delete_branch("main").is_err());
        repo.delete_branch("feat/sub").unwrap();
        assert!(repo.delete_branch("feat/sub").is_err());

        repo.checkout(c1.as_str(), false).unwrap();
        assert_eq!(repo.head().unwrap(), HeadState::Detached(c1.clone()));
        assert_eq!(repo.resolve_head_commit().unwrap(), Some(c1));
    }

    #[test]
    fn materialize_tree_from_none_and_rejects_blocking_untracked_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        let blob = repo.store().write_blob(b"hello nested").unwrap();
        let target_tree = Tree::new(vec![TreeEntry {
            path: "dir/sub.txt".into(),
            blob: blob.oid,
            md5: blob.md5,
            size: blob.size,
            executable: false,
        }]);

        // Untracked file blocking parent directory "dir" aborts safely
        fs::write(root.join("dir"), "blocker").unwrap();
        let err = repo.materialize_tree(&target_tree, None).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["dir/sub.txt".to_string()]));
        assert!(root.join("dir").is_file());

        // Removing blocker lets materialize_tree succeed cleanly
        fs::remove_file(root.join("dir")).unwrap();
        repo.materialize_tree(&target_tree, None).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("dir").join("sub.txt")).unwrap(),
            "hello nested"
        );
        assert!(repo.load_index().unwrap().entries.contains_key("dir/sub.txt"));
    }

    #[test]
    fn stage_paths_keeps_already_tracked_files_even_when_newly_ignored() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("keep.log"), "v1\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "nested-v1\n").unwrap();
        fs::write(root.join("gone.txt"), "will-delete\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        repo.commit("initial", None).unwrap();

        // Now ignore *.log, modify tracked .log files, add an untracked .log, and delete gone.txt
        fs::write(root.join(".sdignore"), "*.log\n").unwrap();
        fs::write(root.join("keep.log"), "v2\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "nested-v2\n").unwrap();
        fs::write(root.join("untracked.log"), "should-ignore\n").unwrap();
        fs::remove_file(root.join("gone.txt")).unwrap();

        // Staging "." must preserve/update already-tracked .log files, ignore untracked.log, and drop deleted gone.txt
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let idx = repo.load_index().unwrap();
        assert!(idx.entries.contains_key("keep.log"));
        assert!(idx.entries.contains_key("sub/nested.log"));
        assert_eq!(idx.entries["keep.log"].blob, sha256_id(b"v2\n"));
        assert_eq!(idx.entries["sub/nested.log"].blob, sha256_id(b"nested-v2\n"));
        assert!(!idx.entries.contains_key("untracked.log"));
        assert!(!idx.entries.contains_key("gone.txt"));

        // Staging "sub" directly must also keep sub/nested.log
        fs::write(root.join("sub").join("nested.log"), "nested-v3\n").unwrap();
        repo.stage_paths(&[Path::new("sub")]).unwrap();
        let idx2 = repo.load_index().unwrap();
        assert!(idx2.entries.contains_key("sub/nested.log"));
        assert_eq!(idx2.entries["sub/nested.log"].blob, sha256_id(b"nested-v3\n"));
    }

    #[test]
    fn status_untracked_is_deterministically_sorted() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("b_dir")).unwrap();
        fs::write(root.join("z.txt"), "z").unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b_dir").join("c.txt"), "c").unwrap();
        fs::write(root.join("b_dir").join("a.txt"), "ba").unwrap();
        fs::write(root.join("m.txt"), "m").unwrap();

        let expected = vec![
            "a.txt".to_string(),
            "b_dir/a.txt".to_string(),
            "b_dir/c.txt".to_string(),
            "m.txt".to_string(),
            "z.txt".to_string(),
        ];
        for _ in 0..5 {
            assert_eq!(repo.status().unwrap().untracked, expected);
        }
    }
}
