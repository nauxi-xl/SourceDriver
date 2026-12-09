use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::core::diff::diff_trees;
use crate::core::draft::WorktreeChanges;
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

/// Current `.sd/HEAD` pointer state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadState {
    Branch(String),
    Detached(ObjectId),
}

/// Summary of repository status across `HEAD`, working tree, and merge conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeStatus {
    pub branch: Option<String>,
    pub head_commit: Option<ObjectId>,
    pub changes: WorktreeChanges,
    pub conflicts: Vec<String>,
    pub in_merge: bool,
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
        Self::init_with_author(root, default_branch, None)
    }

    /// Initializes a new repository at `root` with `default_branch` and an optional `(name, email)` fallback.
    pub fn init_with_author(
        root: &Path,
        default_branch: &str,
        author_fallback: Option<(Option<String>, Option<String>)>,
    ) -> SdResult<Self> {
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

        let (author_name, author_email) =
            resolve_author(author_fallback.as_ref(), |k| std::env::var(k).ok());
        let config = LocalConfig {
            repo_id: None,
            repo_folder_id: None,
            default_branch: default_branch.to_string(),
            author_name,
            author_email,
        };
        repo.save_config(&config)?;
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

    /// Resolves a revision specifier (`HEAD`, local branch, remote ref, or commit prefix) to an `ObjectId`.
    pub fn resolve_revision(&self, spec: &str) -> SdResult<ObjectId> {
        if spec == "HEAD" {
            return self
                .resolve_head_commit()?
                .ok_or_else(|| SdError::Other("HEAD has no commits yet".into()));
        }
        if let Some(oid) = self.read_valid_ref(&format!("refs/heads/{spec}"))? {
            return Ok(oid);
        }
        if let Some(oid) = self.read_valid_ref(&format!("refs/remotes/{spec}"))? {
            return Ok(oid);
        }
        self.store.resolve_commit_prefix(spec)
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

    /// Marks conflicted paths (exact file, directory prefix, or `.`) as resolved in
    /// `.sd/merge_conflicts.json` without deleting `.remote-conflict` sidecars.
    pub fn resolve_conflicts(&self, paths: &[&Path]) -> SdResult<()> {
        let conflict_paths = self.read_conflict_paths()?;
        let mut resolved = HashSet::new();

        for path in paths {
            match self.resolve_input_path(path)? {
                None => {
                    if conflict_paths.is_empty() {
                        return Err(SdError::Other(
                            "pathspec '.' did not match any unresolved conflicts".into(),
                        ));
                    }
                    resolved.extend(conflict_paths.iter().cloned());
                }
                Some(rel) => {
                    let prefix = format!("{rel}/");
                    let matched: Vec<String> = conflict_paths
                        .iter()
                        .filter(|c| *c == &rel || c.starts_with(&prefix))
                        .cloned()
                        .collect();
                    if matched.is_empty() {
                        return Err(SdError::Other(format!(
                            "pathspec '{rel}' did not match any unresolved conflicts"
                        )));
                    }
                    resolved.extend(matched);
                }
            }
        }

        self.clear_resolved_conflicts(&resolved)?;
        Ok(())
    }

    /// Removes matched files from disk (pruning empty parent directories) and clears matching
    /// unresolved merge conflicts. Rejects `.` and errors if any pathspec matches nothing.
    pub fn remove_paths(&self, paths: &[&Path]) -> SdResult<()> {
        let head_tree = self.load_tree_for_commit(self.resolve_head_commit()?.as_ref())?;
        let head_paths: BTreeSet<String> = head_tree.entries.into_iter().map(|e| e.path).collect();
        let conflict_paths = self.read_conflict_paths()?;

        let mut files_to_delete = BTreeSet::new();
        let mut resolved_conflicts = HashSet::new();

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
            let mut matched_any = false;

            if !is_implicit_sd_or_git(&rel) {
                let abs = rel_to_os_path(&self.root, &rel);
                match fs::symlink_metadata(&abs) {
                    Ok(meta) if meta.is_file() => {
                        files_to_delete.insert(rel.clone());
                        matched_any = true;
                    }
                    Ok(meta) if meta.is_dir() => {
                        let mut dir_files = BTreeSet::new();
                        scan_dir_files(&abs, &rel, None, &mut dir_files)?;
                        if !dir_files.is_empty() {
                            files_to_delete.extend(dir_files);
                            matched_any = true;
                        }
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
            }

            if head_paths
                .iter()
                .any(|p| p == &rel || p.starts_with(&prefix))
            {
                matched_any = true;
            }

            for c in &conflict_paths {
                if c == &rel || c.starts_with(&prefix) {
                    resolved_conflicts.insert(c.clone());
                    matched_any = true;
                }
            }

            if !matched_any {
                return Err(SdError::Other(format!(
                    "pathspec '{rel}' did not match any files"
                )));
            }
        }

        for rel in &files_to_delete {
            remove_worktree_file(&self.root, rel)?;
        }

        self.clear_resolved_conflicts(&resolved_conflicts)?;
        Ok(())
    }

    /// Restores tracked files from `HEAD` to the working tree while leaving untracked files
    /// untouched. Refuses to run when a merge or unresolved conflict is in progress.
    pub fn restore_paths(&self, paths: &[&Path], all: bool) -> SdResult<()> {
        if self.read_merge_head()?.is_some() || !self.read_conflict_paths()?.is_empty() {
            return Err(SdError::Other(
                "a merge is in progress; run `sd merge --abort` to abort or `sd resolve`/`sd commit` to finish".into(),
            ));
        }
        if !all && paths.is_empty() {
            return Err(SdError::Other(
                "no paths specified; pass pathspecs or --all".into(),
            ));
        }

        let head_tree = self.load_tree_for_commit(self.resolve_head_commit()?.as_ref())?;
        let mut selected: BTreeMap<&str, &TreeEntry> = BTreeMap::new();

        if all {
            for entry in &head_tree.entries {
                selected.insert(entry.path.as_str(), entry);
            }
        } else {
            for path in paths {
                match self.resolve_input_path(path)? {
                    None => {
                        if head_tree.entries.is_empty() {
                            return Err(SdError::Other(
                                "pathspec '.' did not match any files in HEAD".into(),
                            ));
                        }
                        for entry in &head_tree.entries {
                            selected.insert(entry.path.as_str(), entry);
                        }
                    }
                    Some(rel) => {
                        let prefix = format!("{rel}/");
                        let mut matched = false;
                        for entry in &head_tree.entries {
                            if entry.path == rel || entry.path.starts_with(&prefix) {
                                selected.insert(entry.path.as_str(), entry);
                                matched = true;
                            }
                        }
                        if !matched {
                            return Err(SdError::Other(format!(
                                "pathspec '{rel}' did not match any files in HEAD"
                            )));
                        }
                    }
                }
            }
        }

        let mut to_write: Vec<(&TreeEntry, Vec<u8>)> = Vec::with_capacity(selected.len());
        for entry in selected.into_values() {
            validate_platform_path(&entry.path)?;
            to_write.push((entry, self.store.read_blob(&entry.blob)?));
        }

        for (entry, bytes) in to_write {
            write_worktree_file(&self.root, &entry.path, &bytes, entry.executable)?;
        }

        Ok(())
    }

    /// Computes repository status in a single pass comparing `HEAD` tree directly against disk.
    pub fn status(&self) -> SdResult<WorktreeStatus> {
        let branch = match self.head()? {
            HeadState::Branch(b) => Some(b),
            HeadState::Detached(_) => None,
        };
        let head_commit = self.resolve_head_commit()?;
        let head_tree = self.load_tree_for_commit(head_commit.as_ref())?;
        let ignore = self.ignore_matcher()?;
        let worktree_files = self.scan_worktree_files(&ignore)?;

        let mut head_paths = HashSet::with_capacity(head_tree.entries.len());
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        for entry in &head_tree.entries {
            head_paths.insert(entry.path.as_str());
            let disk_path = rel_to_os_path(&self.root, &entry.path);
            if !disk_path.is_file() {
                deleted.push(entry.path.clone());
                continue;
            }
            let meta = fs::metadata(&disk_path)?;
            if meta.len() != entry.size
                || meta_is_executable(&meta, entry.executable) != entry.executable
            {
                modified.push(entry.path.clone());
                continue;
            }
            let bytes = fs::read(&disk_path)?;
            if sha256_id(&bytes) != entry.blob {
                modified.push(entry.path.clone());
            }
        }

        let mut added = Vec::new();
        for path in worktree_files {
            if !head_paths.contains(path.as_str()) {
                added.push(path);
            }
        }
        modified.sort();
        deleted.sort();

        let conflicts = self.read_conflict_paths()?;
        let in_merge = self.read_merge_head()?.is_some() || !conflicts.is_empty();

        Ok(WorktreeStatus {
            branch,
            head_commit,
            changes: WorktreeChanges {
                added,
                modified,
                deleted,
            },
            conflicts,
            in_merge,
        })
    }

    /// Snapshots the working tree into a sorted `Tree`, writing blobs to the object store.
    /// Preserves tracked files from `HEAD` even if newly matched by `.sdignore`, and enforces
    /// cross-platform path validation and case-insensitive collision detection.
    pub fn snapshot_worktree(&self) -> SdResult<Tree> {
        let ignore = self.ignore_matcher()?;
        let mut paths = self.scan_worktree_files(&ignore)?;

        let head_commit = self.resolve_head_commit()?;
        let head_tree = self.load_tree_for_commit(head_commit.as_ref())?;
        let mut head_exec: HashMap<String, bool> = HashMap::with_capacity(head_tree.entries.len());
        for entry in head_tree.entries {
            if !is_implicit_sd_or_git(&entry.path)
                && rel_to_os_path(&self.root, &entry.path).is_file()
            {
                paths.insert(entry.path.clone());
            }
            head_exec.insert(entry.path, entry.executable);
        }

        let all_paths: Vec<String> = paths.into_iter().collect();
        for rel in &all_paths {
            validate_platform_path(rel)?;
        }
        if let Some((a, b)) = detect_case_collisions(&all_paths).into_iter().next() {
            return Err(SdError::PathCollision { paths: vec![a, b] });
        }

        let mut entries = Vec::with_capacity(all_paths.len());
        for rel in all_paths {
            let disk_path = rel_to_os_path(&self.root, &rel);
            let bytes = fs::read(&disk_path)?;
            let existing_exec = head_exec.get(&rel).copied().unwrap_or(false);
            let executable = is_file_executable(&disk_path, existing_exec);
            let meta = self.store.write_blob(&bytes)?;
            entries.push(TreeEntry {
                path: rel,
                blob: meta.oid,
                md5: meta.md5,
                size: meta.size,
                executable,
            });
        }

        Ok(Tree::new(entries))
    }

    /// Creates a commit pointing to `tree_oid` and advances `HEAD`.
    pub(crate) fn commit_with_tree(
        &self,
        message: &str,
        tree_oid: ObjectId,
        parents_override: Option<Vec<ObjectId>>,
    ) -> SdResult<ObjectId> {
        let conflicts = self.read_conflict_paths()?;
        if !conflicts.is_empty() {
            return Err(SdError::MergeConflicts(conflicts));
        }
        if message.trim().is_empty() {
            return Err(SdError::Other("commit message must not be empty".into()));
        }
        tree_oid.validate()?;

        let config = self.load_config()?;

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
            if let Some(branch_oid) = self.read_valid_ref(&format!("refs/heads/{target}"))? {
                (branch_oid, HeadState::Branch(target.to_string()))
            } else {
                let oid = self.resolve_revision(target)?;
                (oid.clone(), HeadState::Detached(oid))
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

    /// Safely materializes `target_tree` onto the working tree, aborting with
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
            if self.is_path_dirty_for_transition(
                path,
                base_opt,
                target_opt.is_some(),
                &deleted_paths,
            )? {
                dirty_paths.push(path.to_string());
            }
        }

        if !dirty_paths.is_empty() {
            return Err(SdError::DirtyWorktree { paths: dirty_paths });
        }

        // Pre-read all blobs before mutating disk.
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
            remove_worktree_file(&self.root, &entry.path)?;
        }

        for entry in diff
            .added
            .iter()
            .chain(diff.modified.iter().map(|(_, new_e)| new_e))
        {
            write_worktree_file(&self.root, &entry.path, &blobs[&entry.blob], entry.executable)?;
        }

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

    pub(crate) fn scan_worktree_files(&self, ignore: &IgnoreMatcher) -> SdResult<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        scan_dir_files(&self.root, "", Some(ignore), &mut out)?;
        Ok(out)
    }

    pub(crate) fn is_path_dirty_for_transition(
        &self,
        path: &str,
        base_opt: Option<&TreeEntry>,
        will_write_to_disk: bool,
        deleted_paths: &HashSet<&str>,
    ) -> SdResult<bool> {
        let disk_path = rel_to_os_path(&self.root, path);
        match base_opt {
            Some(base) => {
                if !disk_path.is_file() {
                    return Ok(true);
                }
                let meta = fs::metadata(&disk_path)?;
                let exec = meta_is_executable(&meta, base.executable);
                if meta.len() != base.size || exec != base.executable {
                    return Ok(true);
                }
                let bytes = fs::read(&disk_path)?;
                Ok(sha256_id(&bytes) != base.blob)
            }
            None => Ok(will_write_to_disk
                && (has_blocking_disk_entry(&self.root, path, deleted_paths)?
                    || has_blocking_file_ancestor(&self.root, path, deleted_paths))),
        }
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

    fn read_valid_ref(&self, ref_rel_path: &str) -> SdResult<Option<ObjectId>> {
        if self.ref_path(ref_rel_path).is_err() {
            return Ok(None);
        }
        self.read_ref(ref_rel_path)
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

    pub(crate) fn clear_merge_state(&self) -> SdResult<()> {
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
    ignore: Option<&IgnoreMatcher>,
    out: &mut BTreeSet<String>,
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
        let excluded = match ignore {
            Some(matcher) => matcher.is_ignored(&rel, is_dir),
            None => is_implicit_sd_or_git(&rel),
        };
        if excluded {
            continue;
        }
        if is_dir {
            scan_dir_files(&entry.path(), &rel, ignore, out)?;
        } else {
            if ignore.is_some() {
                validate_platform_path(&rel)?;
            }
            out.insert(rel);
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

pub(crate) fn validate_branch_name(name: &str) -> SdResult<()> {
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
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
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

pub(crate) fn write_worktree_file(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    executable: bool,
) -> SdResult<()> {
    let disk_path = rel_to_os_path(root, rel);
    if let Some(parent) = disk_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&disk_path, bytes)?;
    set_file_executable(&disk_path, executable)?;
    Ok(())
}

pub(crate) fn remove_worktree_file(root: &Path, rel: &str) -> SdResult<()> {
    let disk_path = rel_to_os_path(root, rel);
    if disk_path.is_file() {
        fs::remove_file(&disk_path)?;
        prune_empty_parents(&disk_path, root);
    }
    Ok(())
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

fn meta_is_executable(meta: &fs::Metadata, existing_hint: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = existing_hint;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        existing_hint
    }
}

fn is_file_executable(path: &Path, existing_hint: bool) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .map(|m| meta_is_executable(&m, existing_hint))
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

fn non_empty_env(env: &impl Fn(&str) -> Option<String>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| env(k).filter(|v| !v.trim().is_empty()))
}

fn resolve_author(
    fallback: Option<&(Option<String>, Option<String>)>,
    env: impl Fn(&str) -> Option<String>,
) -> (String, String) {
    let fb_name = fallback
        .and_then(|(n, _)| n.as_deref())
        .filter(|s| !s.trim().is_empty());
    let fb_email = fallback
        .and_then(|(_, e)| e.as_deref())
        .filter(|s| !s.trim().is_empty());
    let name = non_empty_env(&env, &["SD_AUTHOR_NAME", "GIT_AUTHOR_NAME"])
        .or_else(|| fb_name.map(str::to_string))
        .or_else(|| non_empty_env(&env, &["USER", "USERNAME"]))
        .unwrap_or_else(|| "SourceDriver User".to_string());
    let email = non_empty_env(&env, &["SD_AUTHOR_EMAIL", "GIT_AUTHOR_EMAIL"])
        .or_else(|| fb_email.map(str::to_string))
        .unwrap_or_else(|| "user@sourcedriver.local".to_string());
    (name, email)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::diff::diff_trees;
    use crate::core::object::sha256_id;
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

        // Write a.txt and commit it
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        let c1 = repo.commit_all("initial commit").unwrap();

        // Create branch feat and checkout
        repo.create_branch("feat", None).unwrap();
        repo.checkout("feat", false).unwrap();
        assert_eq!(repo.head().unwrap(), HeadState::Branch("feat".into()));

        // Modify a.txt and add b.txt -> commit c2
        fs::write(root.join("a.txt"), "hello world\n").unwrap();
        fs::write(root.join("b.txt"), "branch file\n").unwrap();
        let c2 = repo.commit_all("feat changes").unwrap();

        // Checkout main -> add c.txt -> commit c3
        repo.checkout("main", false).unwrap();
        assert!(!root.join("b.txt").exists());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "hello\n");

        fs::write(root.join("c.txt"), "main file\n").unwrap();
        let c3 = repo.commit_all("main changes").unwrap();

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
        repo.commit_all("c1").unwrap();

        repo.checkout("feat", true).unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        repo.commit_all("c2").unwrap();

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
    fn checkout_preserves_unrelated_dirty_file_and_aborts_on_dirty_conflict() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("shared.txt"), "same\n").unwrap();
        repo.commit_all("c1").unwrap();

        repo.checkout("feat", true).unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        repo.commit_all("c2").unwrap();

        repo.checkout("main", false).unwrap();
        // Dirty unrelated file shared.txt (identical in main & feat) -> checkout succeeds and preserves edit
        fs::write(root.join("shared.txt"), "local-edit\n").unwrap();
        repo.checkout("feat", false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "v2\n");
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "local-edit\n"
        );

        // Dirty edit on a.txt conflicts with main -> checkout aborts cleanly
        fs::write(root.join("a.txt"), "dirty-v3\n").unwrap();
        let err = repo.checkout("main", false).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { .. }));
        assert_eq!(repo.head().unwrap(), HeadState::Branch("feat".into()));
    }

    #[test]
    fn snapshot_worktree_respects_sdignore_platform_validation_and_case_collisions() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join(".sdignore"), "*.log\nbuild/\n").unwrap();
        fs::write(root.join("debug.log"), "ignored").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build").join("out.bin"), "ignored").unwrap();
        fs::write(root.join("src.txt"), "tracked\n").unwrap();

        let tree = repo.snapshot_worktree().unwrap();
        let paths: BTreeSet<_> = tree.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains("src.txt"));
        assert!(paths.contains(".sdignore"));
        assert!(!paths.contains("debug.log"));
        assert!(!paths.contains("build/out.bin"));

        // Invalid path rejected
        let err = repo.remove_paths(&[Path::new("CON.txt")]).unwrap_err();
        assert!(matches!(err, SdError::InvalidPath { .. }));
        #[cfg(unix)]
        {
            fs::write(root.join("CON.txt"), "bad").unwrap();
            let err = repo.snapshot_worktree().unwrap_err();
            assert!(matches!(err, SdError::InvalidPath { .. }));
            fs::remove_file(root.join("CON.txt")).unwrap();

            // Case-insensitive collision on disk rejected
            fs::write(root.join("Readme.md"), "hi").unwrap();
            fs::write(root.join("readme.md"), "collision").unwrap();
            let err = repo.snapshot_worktree().unwrap_err();
            assert!(matches!(err, SdError::PathCollision { .. }));
        }
    }

    #[test]
    fn status_rm_and_merge_conflict_guard_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "line1\n").unwrap();
        fs::write(root.join("b.txt"), "keep\n").unwrap();
        let c1 = repo.commit_all("c1").unwrap();

        fs::write(root.join("untracked.txt"), "u").unwrap();
        fs::write(root.join("a.txt"), "line1\nline2\n").unwrap();
        let st = repo.status().unwrap();
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head_commit, Some(c1.clone()));
        assert_eq!(st.changes.modified, vec!["a.txt"]);
        assert_eq!(st.changes.added, vec!["untracked.txt"]);
        assert!(st.changes.deleted.is_empty());

        // remove_paths deletes from disk and rejects "." or unknown paths
        assert!(repo.remove_paths(&[Path::new(".")]).is_err());
        assert!(repo.remove_paths(&[Path::new("missing.txt")]).is_err());
        repo.remove_paths(&[Path::new("b.txt")]).unwrap();
        assert!(!root.join("b.txt").exists());
        assert_eq!(repo.status().unwrap().changes.deleted, vec!["b.txt"]);

        // Merge conflict guard & MERGE_HEAD completion
        fs::write(
            repo.sd_dir().join("merge_conflicts.json"),
            r#"[{"path":"a.txt","kind":"Text","remote_copy_path":null}]"#,
        )
        .unwrap();
        fs::write(repo.sd_dir().join("MERGE_HEAD"), format!("{c1}\n")).unwrap();
        assert_eq!(repo.status().unwrap().conflicts, vec!["a.txt"]);
        assert!(repo.status().unwrap().in_merge);
        assert!(matches!(
            repo.commit_all("blocked"),
            Err(SdError::MergeConflicts(_))
        ));

        repo.resolve_conflicts(&[Path::new("a.txt")]).unwrap();
        assert!(repo.status().unwrap().conflicts.is_empty());
        assert!(repo.status().unwrap().in_merge);
        let merge_cid = repo.commit_all("resolved merge").unwrap();
        let merge_commit = repo.store().read_commit(&merge_cid).unwrap();
        assert_eq!(merge_commit.parents, vec![c1]);
        assert!(!repo.sd_dir().join("MERGE_HEAD").exists());
        assert!(!repo.status().unwrap().in_merge);
    }

    #[test]
    fn find_lca_handles_dag_shortcut_and_unrelated_histories() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("f.txt"), "1").unwrap();
        let c1 = repo.commit_all("c1").unwrap();

        fs::write(root.join("f.txt"), "2").unwrap();
        let c2 = repo.commit_all("c2").unwrap();

        // Create branch at c1 and merge c2 into c4 (so c4 has parents [c1, c2])
        repo.create_branch("side", Some(&c1)).unwrap();
        repo.checkout("side", false).unwrap();
        let tree_c4 = repo
            .store()
            .write_tree(&repo.snapshot_worktree().unwrap())
            .unwrap();
        let c4 = repo
            .commit_with_tree("merge c2 into side", tree_c4.clone(), Some(vec![c1, c2.clone()]))
            .unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("f.txt"), "3").unwrap();
        let c3 = repo.commit_all("c3").unwrap();

        // LCA of c3 (c3 -> c2 -> c1) and c4 (c4 -> [c1, c2]) must be c2, not c1
        assert_eq!(repo.find_lca(&c3, &c4).unwrap(), Some(c2));

        // Unrelated root commit
        let orphan_tree = repo
            .store()
            .write_tree(&repo.snapshot_worktree().unwrap())
            .unwrap();
        let orphan = repo
            .commit_with_tree("orphan", orphan_tree, Some(vec![]))
            .unwrap();
        assert_eq!(repo.find_lca(&c3, &orphan).unwrap(), None);
    }

    #[test]
    fn delete_branch_and_detached_checkout() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("f.txt"), "v1").unwrap();
        let c1 = repo.commit_all("c1").unwrap();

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
        assert!(repo
            .status()
            .unwrap()
            .changes
            .added
            .iter()
            .any(|p| p == "dir/sub.txt"));
    }

    #[test]
    fn snapshot_worktree_keeps_already_tracked_files_and_drops_deleted_ones() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("keep.log"), "v1\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "nested-v1\n").unwrap();
        fs::write(root.join("gone.txt"), "will-delete\n").unwrap();
        repo.commit_all("initial").unwrap();

        // Now ignore *.log, modify tracked .log files, add an untracked .log, and delete gone.txt
        fs::write(root.join(".sdignore"), "*.log\n").unwrap();
        fs::write(root.join("keep.log"), "v2\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "nested-v2\n").unwrap();
        fs::write(root.join("untracked.log"), "should-ignore\n").unwrap();
        fs::remove_file(root.join("gone.txt")).unwrap();

        let tree = repo.snapshot_worktree().unwrap();
        let by_path: BTreeMap<_, _> = tree
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.blob.clone()))
            .collect();
        assert_eq!(by_path.get("keep.log"), Some(&sha256_id(b"v2\n")));
        assert_eq!(
            by_path.get("sub/nested.log"),
            Some(&sha256_id(b"nested-v2\n"))
        );
        assert!(!by_path.contains_key("untracked.log"));
        assert!(!by_path.contains_key("gone.txt"));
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
            assert_eq!(repo.status().unwrap().changes.added, expected);
        }
    }

    #[test]
    fn status_single_pass_and_stale_index_ignored() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();
        assert!(!repo.sd_dir().join("index.json").exists());

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("del.txt"), "gone\n").unwrap();
        let c1 = repo.commit_all("init").unwrap();

        // Write a stale/garbage .sd/index.json containing an extra entry and invalid data
        fs::write(
            repo.sd_dir().join("index.json"),
            r#"{"entries":{"ghost.txt":{"path":"ghost.txt","blob":"0000000000000000000000000000000000000000000000000000000000000000","md5":"00","size":999,"executable":false}}}"#,
        )
        .unwrap();

        let reopened = LocalRepo::open(root).unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        fs::remove_file(root.join("del.txt")).unwrap();
        fs::write(root.join("new.txt"), "added\n").unwrap();

        let st: WorktreeStatus = reopened.status().unwrap();
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head_commit, Some(c1));
        assert_eq!(
            st.changes,
            crate::core::draft::WorktreeChanges {
                added: vec!["new.txt".into()],
                modified: vec!["a.txt".into()],
                deleted: vec!["del.txt".into()],
            }
        );
        assert!(st.conflicts.is_empty());
        assert!(!st.in_merge);
    }

    #[test]
    fn init_skips_drive_state_and_stale_drive_state_ignored() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();
        assert!(!repo.sd_dir().join("drive_state.json").exists());

        fs::write(repo.sd_dir().join("drive_state.json"), "{broken json").unwrap();
        let reopened = LocalRepo::open(root).unwrap();
        assert!(reopened.status().unwrap().changes.is_empty());
    }

    #[test] // Review Focus #1
    fn tracked_file_newly_ignored_stays_tracked_in_status_and_commit_all() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("keep.log"), "v1\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "n1\n").unwrap();
        repo.commit_all("c1").unwrap();

        fs::write(root.join(".sdignore"), "*.log\n").unwrap();
        fs::write(root.join("keep.log"), "v2\n").unwrap();
        fs::write(root.join("sub").join("nested.log"), "n2\n").unwrap();
        fs::write(root.join("ignored.log"), "untracked-ignored\n").unwrap();

        let st = repo.status().unwrap();
        assert_eq!(
            st.changes.modified,
            vec!["keep.log".to_string(), "sub/nested.log".to_string()]
        );
        assert_eq!(st.changes.added, vec![".sdignore".to_string()]);
        assert!(!st.changes.added.iter().any(|p| p == "ignored.log"));

        let c2 = repo.commit_all("update").unwrap();
        let tree = repo
            .store()
            .read_tree(&repo.store().read_commit(&c2).unwrap().tree)
            .unwrap();
        let by_path: BTreeMap<_, _> = tree
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.blob.clone()))
            .collect();
        assert_eq!(by_path.get("keep.log"), Some(&sha256_id(b"v2\n")));
        assert_eq!(by_path.get("sub/nested.log"), Some(&sha256_id(b"n2\n")));
        assert!(!by_path.contains_key("ignored.log"));
        assert!(repo.status().unwrap().changes.is_empty());
    }

    #[test]
    fn resolve_conflicts_clears_matching_and_errors_on_unknown() {
        use crate::core::merge::{merge_commit, MergeOutcome};

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("f.txt"), "a\nb\nc\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x01").unwrap();
        repo.commit_all("base").unwrap();

        repo.checkout("remote", true).unwrap();
        fs::write(root.join("f.txt"), "a\nR\nc\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x09").unwrap();
        let c_remote = repo.commit_all("remote").unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("f.txt"), "a\nL\nc\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x05").unwrap();
        repo.commit_all("local").unwrap();

        let outcome = merge_commit(&repo, &c_remote, false, None).unwrap();
        assert!(matches!(outcome, MergeOutcome::Conflicted(ref c) if c.len() == 2));
        assert!(root.join("bin.dat.remote-conflict").is_file());

        assert!(repo
            .resolve_conflicts(&[Path::new("nonexistent.txt")])
            .is_err());

        fs::write(root.join("f.txt"), "a\nresolved\nc\n").unwrap();
        repo.resolve_conflicts(&[Path::new("f.txt")]).unwrap();
        let st1 = repo.status().unwrap();
        assert_eq!(st1.conflicts, vec!["bin.dat".to_string()]);
        assert!(st1.in_merge);
        assert!(root.join("bin.dat.remote-conflict").is_file());

        repo.resolve_conflicts(&[Path::new("bin.dat")]).unwrap();
        let st2 = repo.status().unwrap();
        assert!(st2.conflicts.is_empty());
        assert!(st2.in_merge);
        assert!(root.join("bin.dat.remote-conflict").is_file());

        fs::remove_file(root.join("bin.dat.remote-conflict")).unwrap();
        repo.commit_all("resolved merge").unwrap();
        assert!(!repo.status().unwrap().in_merge);
    }

    #[test]
    fn resolve_revision_and_checkout_precedence() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        let c1 = repo.commit_all("first").unwrap();
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        let c2 = repo.commit_all("second").unwrap();

        repo.write_ref("refs/remotes/drive/main", &c1).unwrap();

        assert_eq!(repo.resolve_revision("HEAD").unwrap(), c2);
        assert_eq!(repo.resolve_revision("main").unwrap(), c2);
        assert_eq!(repo.resolve_revision("drive/main").unwrap(), c1);
        assert_eq!(repo.resolve_revision(&c1.as_str()[..7]).unwrap(), c1);
        assert!(repo.resolve_revision("../bad").is_err());

        let deadbeef_shard = repo.sd_dir().join("objects").join("commits").join("de");
        fs::create_dir_all(&deadbeef_shard).unwrap();
        let synthetic_oid = format!("deadbeef{:056}", 1);
        fs::write(deadbeef_shard.join(&synthetic_oid[2..]), b"").unwrap();
        assert_eq!(
            repo.store().resolve_commit_prefix("deadbeef").unwrap().as_str(),
            synthetic_oid
        );

        repo.create_branch("deadbeef", Some(&c2)).unwrap();
        assert_eq!(repo.resolve_revision("deadbeef").unwrap(), c2);

        let checked_out = repo.checkout("deadbeef", false).unwrap();
        assert_eq!(checked_out, c2);
        assert_eq!(repo.head().unwrap(), HeadState::Branch("deadbeef".into()));

        let short_out = repo.checkout(&c1.as_str()[..7], false).unwrap();
        assert_eq!(short_out, c1);
        assert_eq!(repo.head().unwrap(), HeadState::Detached(c1.clone()));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "v1\n");

        repo.checkout("main", false).unwrap();
        let remote_out = repo.checkout("drive/main", false).unwrap();
        assert_eq!(remote_out, c1);
        assert_eq!(repo.head().unwrap(), HeadState::Detached(c1));
    }

    #[test]
    fn restore_paths_recovers_modified_and_deleted_keeps_untracked_and_blocks_during_merge() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "original a\n").unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        let b_path = root.join("dir").join("b.txt");
        fs::write(&b_path, "original b\n").unwrap();
        set_file_executable(&b_path, true).unwrap();
        let c1 = repo.commit_all("init").unwrap();

        // Modify a.txt, delete dir/b.txt (and empty dir), and create untracked new.txt
        fs::write(root.join("a.txt"), "edited a\n").unwrap();
        fs::remove_file(&b_path).unwrap();
        fs::remove_dir(root.join("dir")).unwrap();
        fs::write(root.join("new.txt"), "keep me\n").unwrap();

        // Single-path restore recovers a.txt without touching dir/b.txt or new.txt
        repo.restore_paths(&[Path::new("a.txt")], false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "original a\n");
        assert!(!b_path.exists());
        assert_eq!(fs::read_to_string(root.join("new.txt")).unwrap(), "keep me\n");

        // Unknown pathspec errors without mutating earlier valid pathspecs
        fs::write(root.join("a.txt"), "edited again\n").unwrap();
        let err = repo
            .restore_paths(&[Path::new("a.txt"), Path::new("nonexistent.txt")], false)
            .unwrap_err();
        assert!(err.to_string().contains("nonexistent.txt"));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "edited again\n");

        // `--all` restores modified a.txt and deleted dir/b.txt + exec bit while keeping new.txt
        repo.restore_paths(&[], true).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "original a\n");
        assert_eq!(fs::read_to_string(&b_path).unwrap(), "original b\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&b_path).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "expected executable bit restored on dir/b.txt");
        }
        assert_eq!(fs::read_to_string(root.join("new.txt")).unwrap(), "keep me\n");
        let st = repo.status().unwrap();
        assert!(st.changes.modified.is_empty());
        assert!(st.changes.deleted.is_empty());
        assert_eq!(st.changes.added, vec!["new.txt".to_string()]);

        // Directory prefix and `.` pathspecs also work
        fs::remove_file(&b_path).unwrap();
        repo.restore_paths(&[Path::new("dir")], false).unwrap();
        assert_eq!(fs::read_to_string(&b_path).unwrap(), "original b\n");

        fs::write(root.join("a.txt"), "temp edit\n").unwrap();
        repo.restore_paths(&[Path::new(".")], false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "original a\n");

        // Refuses during merge when MERGE_HEAD exists, suggesting `sd merge --abort`
        fs::write(repo.sd_dir().join("MERGE_HEAD"), format!("{c1}\n")).unwrap();
        fs::write(root.join("a.txt"), "during-merge\n").unwrap();
        let err = repo.restore_paths(&[Path::new("a.txt")], false).unwrap_err();
        assert!(err.to_string().contains("sd merge --abort"));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "during-merge\n");
        let err_all = repo.restore_paths(&[], true).unwrap_err();
        assert!(err_all.to_string().contains("sd merge --abort"));
    }

    #[test]
    fn init_with_author_uses_env_over_fallback() {
        let tmp = TempDir::new().unwrap();
        let fallback = Some((Some("Alice".to_string()), Some("alice@gmail.com".to_string())));
        let repo = LocalRepo::init_with_author(tmp.path(), "main", fallback.clone()).unwrap();
        let cfg = repo.load_config().unwrap();
        if std::env::var("SD_AUTHOR_NAME").ok().filter(|s| !s.trim().is_empty()).is_none()
            && std::env::var("GIT_AUTHOR_NAME").ok().filter(|s| !s.trim().is_empty()).is_none()
        {
            assert_eq!(cfg.author_name, "Alice");
        }
        if std::env::var("SD_AUTHOR_EMAIL").ok().filter(|s| !s.trim().is_empty()).is_none()
            && std::env::var("GIT_AUTHOR_EMAIL").ok().filter(|s| !s.trim().is_empty()).is_none()
        {
            assert_eq!(cfg.author_email, "alice@gmail.com");
        }

        // Env vars override Google account fallback, which overrides OS username/default.
        let (name, email) = resolve_author(fallback.as_ref(), |k| match k {
            "SD_AUTHOR_NAME" => Some("Env Name".into()),
            "GIT_AUTHOR_EMAIL" => Some("env@example.com".into()),
            "USER" => Some("osuser".into()),
            _ => None,
        });
        assert_eq!(name, "Env Name");
        assert_eq!(email, "env@example.com");

        // Fallback overrides OS username when SD_AUTHOR_* / GIT_AUTHOR_* are unset.
        let (name, email) = resolve_author(fallback.as_ref(), |k| match k {
            "USER" => Some("osuser".into()),
            _ => None,
        });
        assert_eq!(name, "Alice");
        assert_eq!(email, "alice@gmail.com");

        // Without env author or fallback, OS username and local email fallback are used.
        let (name, email) = resolve_author(None, |k| match k {
            "USER" => Some("osuser".into()),
            _ => None,
        });
        assert_eq!(name, "osuser");
        assert_eq!(email, "user@sourcedriver.local");
    }
}
