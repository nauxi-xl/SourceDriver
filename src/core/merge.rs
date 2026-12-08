use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::{SecondsFormat, Utc};
use diffy::{ConflictStyle, MergeOptions};
use serde::{Deserialize, Serialize};

use crate::core::object::{Author, Commit, CommitSource, ObjectId, Tree, TreeEntry};
use crate::core::path::{detect_case_collisions, validate_platform_path};
use crate::core::repo::{
    prune_empty_parents, rel_to_os_path, set_file_executable, IndexEntry, LocalRepo,
};
use crate::error::{SdError, SdResult};

/// Category of conflict encountered during a 3-way merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
    Text,
    Binary,
    ModifyDelete,
}

/// Persistent conflict record stored in `.sd/merge_conflicts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: String,
    pub kind: ConflictKind,
    pub remote_copy_path: Option<String>,
}

/// Result of attempting to merge a commit into the current `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    FastForward(ObjectId),
    Clean(ObjectId),
    Conflicted(Vec<MergeConflict>),
}

/// Returns `true` if `bytes` contains a NUL byte or is not valid UTF-8.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// Performs a line-level 3-way text merge returning `(merged_text, has_conflict)`
/// with standard `<<<<<<< LOCAL`, `=======`, `>>>>>>> REMOTE` conflict markers.
pub fn three_way_text_merge(base: &str, local: &str, remote: &str) -> (String, bool) {
    let marker_len = choose_non_colliding_marker_len(&[base, local, remote]);
    let mut opts = MergeOptions::new();
    opts.set_conflict_style(ConflictStyle::Merge)
        .set_conflict_marker_length(marker_len);

    match opts.merge(base, local, remote) {
        Ok(merged) => (merged, false),
        Err(conflicted) => (reformat_conflict_markers(&conflicted, marker_len), true),
    }
}

/// Merges `target_commit` into current `HEAD` (fast-forward or 3-way merge).
pub fn merge_commit(
    repo: &LocalRepo,
    target_commit: &ObjectId,
    allow_unrelated: bool,
    author_override: Option<Author>,
) -> SdResult<MergeOutcome> {
    let existing_conflicts = repo.read_conflict_paths()?;
    if !existing_conflicts.is_empty() {
        return Err(SdError::MergeConflicts(existing_conflicts));
    }
    if repo.read_merge_head()?.is_some() {
        return Err(SdError::Other(
            "a merge is already in progress; commit before merging again".into(),
        ));
    }

    target_commit.validate()?;
    let target_obj = repo.store().read_commit(target_commit)?;
    let target_tree = repo.store().read_tree(&target_obj.tree)?;

    let Some(local_oid) = repo.resolve_head_commit()? else {
        let empty_tree = Tree::new(Vec::new());
        repo.materialize_tree(&target_tree, Some(&empty_tree))?;
        repo.advance_head(target_commit)?;
        return Ok(MergeOutcome::FastForward(target_commit.clone()));
    };

    let lca_opt = repo.find_lca(&local_oid, target_commit)?;
    if lca_opt.as_ref() == Some(target_commit) {
        return Ok(MergeOutcome::FastForward(local_oid));
    }

    let local_tree = repo.load_tree_for_commit(Some(&local_oid))?;
    if lca_opt.as_ref() == Some(&local_oid) {
        repo.materialize_tree(&target_tree, Some(&local_tree))?;
        repo.advance_head(target_commit)?;
        return Ok(MergeOutcome::FastForward(target_commit.clone()));
    }

    let base_tree = match lca_opt {
        Some(base_oid) => repo.load_tree_for_commit(Some(&base_oid))?,
        None if allow_unrelated => Tree::new(Vec::new()),
        None => return Err(SdError::UnrelatedHistories),
    };

    let actions = build_merge_plan(repo, &base_tree, &local_tree, &target_tree)?;
    validate_plan_paths(&actions)?;
    ensure_worktree_clean_for_plan(repo, &local_tree, &actions)?;

    let has_conflicts = actions.iter().any(PathAction::is_conflict);
    if !has_conflicts {
        return finalize_clean_merge(
            repo,
            &local_oid,
            target_commit,
            &local_tree,
            actions,
            author_override,
        );
    }

    apply_conflicted_merge(repo, target_commit, actions)
}

enum PathAction {
    KeepLocal(TreeEntry),
    KeepDeleted,
    DeleteLocal(String),
    WriteExisting(TreeEntry),
    WriteMergedText {
        path: String,
        bytes: Vec<u8>,
        executable: bool,
    },
    ConflictText {
        path: String,
        bytes: Vec<u8>,
        local_entry: TreeEntry,
        executable: bool,
    },
    ConflictBinary {
        path: String,
        local_entry: TreeEntry,
        remote_bytes: Vec<u8>,
        sidecar_path: String,
    },
    ConflictModifyDeleteKeepLocal {
        path: String,
        local_entry: TreeEntry,
    },
    ConflictModifyDeleteRemoteSidecar {
        path: String,
        remote_bytes: Vec<u8>,
        sidecar_path: String,
    },
}

impl PathAction {
    fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::ConflictText { .. }
                | Self::ConflictBinary { .. }
                | Self::ConflictModifyDeleteKeepLocal { .. }
                | Self::ConflictModifyDeleteRemoteSidecar { .. }
        )
    }

    fn active_paths(&self) -> [Option<&str>; 2] {
        match self {
            Self::KeepLocal(e) | Self::WriteExisting(e) => [Some(e.path.as_str()), None],
            Self::WriteMergedText { path, .. }
            | Self::ConflictText { path, .. }
            | Self::ConflictModifyDeleteKeepLocal { path, .. } => [Some(path.as_str()), None],
            Self::ConflictBinary {
                path, sidecar_path, ..
            } => [Some(path.as_str()), Some(sidecar_path.as_str())],
            Self::ConflictModifyDeleteRemoteSidecar { sidecar_path, .. } => {
                [Some(sidecar_path.as_str()), None]
            }
            Self::KeepDeleted | Self::DeleteLocal(_) => [None, None],
        }
    }
}

fn build_merge_plan(
    repo: &LocalRepo,
    base_tree: &Tree,
    local_tree: &Tree,
    target_tree: &Tree,
) -> SdResult<Vec<PathAction>> {
    for entry in &target_tree.entries {
        validate_platform_path(&entry.path)?;
    }

    let base_map: HashMap<&str, &TreeEntry> =
        base_tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let local_map: HashMap<&str, &TreeEntry> =
        local_tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let target_map: HashMap<&str, &TreeEntry> =
        target_tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();

    let mut all_paths = BTreeSet::new();
    for entry in base_tree
        .entries
        .iter()
        .chain(&local_tree.entries)
        .chain(&target_tree.entries)
    {
        all_paths.insert(entry.path.as_str());
    }

    let mut actions = Vec::with_capacity(all_paths.len());
    for path in all_paths {
        let base_opt = base_map.get(path).copied();
        let local_opt = local_map.get(path).copied();
        let remote_opt = target_map.get(path).copied();
        actions.push(plan_single_path(repo, path, base_opt, local_opt, remote_opt)?);
    }
    Ok(actions)
}

fn plan_single_path(
    repo: &LocalRepo,
    path: &str,
    base_opt: Option<&TreeEntry>,
    local_opt: Option<&TreeEntry>,
    remote_opt: Option<&TreeEntry>,
) -> SdResult<PathAction> {
    match (base_opt, local_opt, remote_opt) {
        (None, None, None) | (Some(_), None, None) => Ok(PathAction::KeepDeleted),
        (None, Some(l), None) => Ok(PathAction::KeepLocal(l.clone())),
        (None, None, Some(r)) => Ok(PathAction::WriteExisting(r.clone())),
        (None, Some(l), Some(r)) => {
            let exec = l.executable || r.executable;
            if l.blob == r.blob {
                if exec == l.executable {
                    Ok(PathAction::KeepLocal(l.clone()))
                } else {
                    Ok(PathAction::WriteExisting(TreeEntry {
                        executable: exec,
                        ..l.clone()
                    }))
                }
            } else {
                resolve_diverged_content(repo, path, None, l, r, exec)
            }
        }
        (Some(b), Some(l), None) => {
            if entries_equal(l, b) {
                Ok(PathAction::DeleteLocal(path.to_string()))
            } else {
                Ok(PathAction::ConflictModifyDeleteKeepLocal {
                    path: path.to_string(),
                    local_entry: l.clone(),
                })
            }
        }
        (Some(b), None, Some(r)) => {
            if entries_equal(r, b) {
                Ok(PathAction::KeepDeleted)
            } else {
                let remote_bytes = repo.store().read_blob(&r.blob)?;
                Ok(PathAction::ConflictModifyDeleteRemoteSidecar {
                    path: path.to_string(),
                    remote_bytes,
                    sidecar_path: sidecar_path_for(path),
                })
            }
        }
        (Some(b), Some(l), Some(r)) => {
            if entries_equal(l, r) || entries_equal(r, b) {
                Ok(PathAction::KeepLocal(l.clone()))
            } else if entries_equal(l, b) {
                Ok(PathAction::WriteExisting(r.clone()))
            } else {
                let exec = resolve_exec_bit(b.executable, l.executable, r.executable);
                if l.blob == r.blob {
                    if exec == l.executable {
                        Ok(PathAction::KeepLocal(l.clone()))
                    } else {
                        Ok(PathAction::WriteExisting(TreeEntry {
                            executable: exec,
                            ..l.clone()
                        }))
                    }
                } else {
                    resolve_diverged_content(repo, path, Some(b), l, r, exec)
                }
            }
        }
    }
}

fn resolve_diverged_content(
    repo: &LocalRepo,
    path: &str,
    base_opt: Option<&TreeEntry>,
    local: &TreeEntry,
    remote: &TreeEntry,
    executable: bool,
) -> SdResult<PathAction> {
    let base_bytes = match base_opt {
        Some(b) => repo.store().read_blob(&b.blob)?,
        None => Vec::new(),
    };
    let local_bytes = repo.store().read_blob(&local.blob)?;
    let remote_bytes = repo.store().read_blob(&remote.blob)?;

    if is_binary(&base_bytes) || is_binary(&local_bytes) || is_binary(&remote_bytes) {
        return Ok(PathAction::ConflictBinary {
            path: path.to_string(),
            local_entry: TreeEntry {
                executable,
                ..local.clone()
            },
            remote_bytes,
            sidecar_path: sidecar_path_for(path),
        });
    }

    let base_str = std::str::from_utf8(&base_bytes).expect("checked valid UTF-8");
    let local_str = std::str::from_utf8(&local_bytes).expect("checked valid UTF-8");
    let remote_str = std::str::from_utf8(&remote_bytes).expect("checked valid UTF-8");

    let (merged, has_conflict) = three_way_text_merge(base_str, local_str, remote_str);
    if has_conflict {
        Ok(PathAction::ConflictText {
            path: path.to_string(),
            bytes: merged.into_bytes(),
            local_entry: TreeEntry {
                executable,
                ..local.clone()
            },
            executable,
        })
    } else {
        Ok(PathAction::WriteMergedText {
            path: path.to_string(),
            bytes: merged.into_bytes(),
            executable,
        })
    }
}

fn validate_plan_paths(actions: &[PathAction]) -> SdResult<()> {
    let mut active_paths = Vec::new();
    let mut active_set = HashSet::new();
    for action in actions {
        for p in action.active_paths().into_iter().flatten() {
            validate_platform_path(p)?;
            if !active_set.insert(p) {
                return Err(SdError::Other(format!(
                    "conflict sidecar path '{p}' collides with an existing tracked file"
                )));
            }
            active_paths.push(p.to_string());
        }
    }

    if let Some((a, b)) = detect_case_collisions(&active_paths).into_iter().next() {
        return Err(SdError::PathCollision { paths: vec![a, b] });
    }

    for path in &active_paths {
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' {
                let prefix = &path[..idx];
                if active_set.contains(prefix) {
                    return Err(SdError::Other(format!(
                        "file/directory conflict between '{prefix}' and '{path}'"
                    )));
                }
            }
        }
    }

    Ok(())
}

fn ensure_worktree_clean_for_plan(
    repo: &LocalRepo,
    local_tree: &Tree,
    actions: &[PathAction],
) -> SdResult<()> {
    let index = repo.load_index()?;
    let local_map: HashMap<&str, &TreeEntry> =
        local_tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let deleted_paths: HashSet<&str> = actions
        .iter()
        .filter_map(|a| match a {
            PathAction::DeleteLocal(p) => Some(p.as_str()),
            _ => None,
        })
        .collect();

    let mut dirty = BTreeSet::new();
    for action in actions {
        let targets: [Option<(&str, bool)>; 2] = match action {
            PathAction::KeepLocal(_) | PathAction::KeepDeleted => [None, None],
            PathAction::DeleteLocal(p)
            | PathAction::ConflictModifyDeleteKeepLocal { path: p, .. } => {
                [Some((p.as_str(), false)), None]
            }
            PathAction::WriteExisting(e) => [Some((e.path.as_str(), true)), None],
            PathAction::WriteMergedText { path, .. } | PathAction::ConflictText { path, .. } => {
                [Some((path.as_str(), true)), None]
            }
            PathAction::ConflictBinary {
                path, sidecar_path, ..
            }
            | PathAction::ConflictModifyDeleteRemoteSidecar {
                path, sidecar_path, ..
            } => [
                Some((path.as_str(), false)),
                Some((sidecar_path.as_str(), true)),
            ],
        };
        for (p, will_write) in targets.into_iter().flatten() {
            if repo.is_path_dirty_for_transition(
                p,
                local_map.get(p).copied(),
                index.entries.get(p),
                will_write,
                &deleted_paths,
            )? {
                dirty.insert(p.to_string());
            }
        }
    }

    if !dirty.is_empty() {
        return Err(SdError::DirtyWorktree {
            paths: dirty.into_iter().collect(),
        });
    }
    Ok(())
}

fn finalize_clean_merge(
    repo: &LocalRepo,
    local_oid: &ObjectId,
    target_commit: &ObjectId,
    local_tree: &Tree,
    actions: Vec<PathAction>,
    author_override: Option<Author>,
) -> SdResult<MergeOutcome> {
    let mut entries = Vec::new();
    for action in actions {
        match action {
            PathAction::KeepLocal(e) | PathAction::WriteExisting(e) => entries.push(e),
            PathAction::WriteMergedText {
                path,
                bytes,
                executable,
            } => {
                let meta = repo.store().write_blob(&bytes)?;
                entries.push(TreeEntry {
                    path,
                    blob: meta.oid,
                    md5: meta.md5,
                    size: meta.size,
                    executable,
                });
            }
            PathAction::KeepDeleted | PathAction::DeleteLocal(_) => {}
            _ => unreachable!("clean merge cannot contain conflicts"),
        }
    }

    let merged_tree = Tree::new(entries);
    let tree_oid = repo.store().write_tree(&merged_tree)?;
    repo.materialize_tree(&merged_tree, Some(local_tree))?;

    let author = match author_override {
        Some(a) => a,
        None => {
            let config = repo.load_config()?;
            Author {
                name: config.author_name,
                email: config.author_email,
            }
        }
    };

    let commit = Commit {
        version: 1,
        tree: tree_oid,
        parents: vec![local_oid.clone(), target_commit.clone()],
        author,
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        message: format!("Merge commit {}", &target_commit.as_str()[..8]),
        source: CommitSource::Cli,
    };
    let commit_oid = repo.store().write_commit(&commit)?;
    repo.advance_head(&commit_oid)?;
    Ok(MergeOutcome::Clean(commit_oid))
}

fn apply_conflicted_merge(
    repo: &LocalRepo,
    target_commit: &ObjectId,
    actions: Vec<PathAction>,
) -> SdResult<MergeOutcome> {
    let mut index = repo.load_index()?;
    let mut writes: Vec<(String, Vec<u8>, bool)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    let mut conflicts: Vec<MergeConflict> = Vec::new();

    for action in actions {
        match action {
            PathAction::KeepLocal(_) | PathAction::KeepDeleted => {}
            PathAction::DeleteLocal(path) => {
                deletes.push(path);
            }
            PathAction::WriteExisting(entry) => {
                let bytes = repo.store().read_blob(&entry.blob)?;
                index.entries.insert(
                    entry.path.clone(),
                    IndexEntry {
                        path: entry.path.clone(),
                        blob: entry.blob,
                        md5: entry.md5,
                        size: entry.size,
                        executable: entry.executable,
                    },
                );
                writes.push((entry.path, bytes, entry.executable));
            }
            PathAction::WriteMergedText {
                path,
                bytes,
                executable,
            } => {
                let meta = repo.store().write_blob(&bytes)?;
                index.entries.insert(
                    path.clone(),
                    IndexEntry {
                        path: path.clone(),
                        blob: meta.oid,
                        md5: meta.md5,
                        size: meta.size,
                        executable,
                    },
                );
                writes.push((path, bytes, executable));
            }
            PathAction::ConflictText {
                path,
                bytes,
                local_entry,
                executable,
            } => {
                index.entries.insert(
                    path.clone(),
                    IndexEntry {
                        path: local_entry.path,
                        blob: local_entry.blob,
                        md5: local_entry.md5,
                        size: local_entry.size,
                        executable,
                    },
                );
                writes.push((path.clone(), bytes, executable));
                conflicts.push(MergeConflict {
                    path,
                    kind: ConflictKind::Text,
                    remote_copy_path: None,
                });
            }
            PathAction::ConflictBinary {
                path,
                local_entry,
                remote_bytes,
                sidecar_path,
            } => {
                index.entries.insert(
                    path.clone(),
                    IndexEntry {
                        path: local_entry.path,
                        blob: local_entry.blob,
                        md5: local_entry.md5,
                        size: local_entry.size,
                        executable: local_entry.executable,
                    },
                );
                writes.push((sidecar_path.clone(), remote_bytes, false));
                conflicts.push(MergeConflict {
                    path,
                    kind: ConflictKind::Binary,
                    remote_copy_path: Some(sidecar_path),
                });
            }
            PathAction::ConflictModifyDeleteKeepLocal { path, local_entry } => {
                index.entries.insert(
                    path.clone(),
                    IndexEntry {
                        path: local_entry.path,
                        blob: local_entry.blob,
                        md5: local_entry.md5,
                        size: local_entry.size,
                        executable: local_entry.executable,
                    },
                );
                conflicts.push(MergeConflict {
                    path,
                    kind: ConflictKind::ModifyDelete,
                    remote_copy_path: None,
                });
            }
            PathAction::ConflictModifyDeleteRemoteSidecar {
                path,
                remote_bytes,
                sidecar_path,
            } => {
                index.entries.remove(&path);
                writes.push((sidecar_path.clone(), remote_bytes, false));
                conflicts.push(MergeConflict {
                    path,
                    kind: ConflictKind::ModifyDelete,
                    remote_copy_path: Some(sidecar_path),
                });
            }
        }
    }

    for path in deletes {
        let disk_path = rel_to_os_path(repo.root(), &path);
        if disk_path.is_file() {
            fs::remove_file(&disk_path)?;
            prune_empty_parents(&disk_path, repo.root());
        }
        index.entries.remove(&path);
    }

    for (path, bytes, executable) in writes {
        write_worktree_file(repo.root(), &path, &bytes, executable)?;
    }

    repo.save_index(&index)?;
    let conflicts_json = serde_json::to_vec_pretty(&conflicts)?;
    repo.write_merge_state(target_commit, &conflicts_json)?;
    Ok(MergeOutcome::Conflicted(conflicts))
}

fn write_worktree_file(root: &Path, rel: &str, bytes: &[u8], executable: bool) -> SdResult<()> {
    let disk_path = rel_to_os_path(root, rel);
    if let Some(parent) = disk_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&disk_path, bytes)?;
    set_file_executable(&disk_path, executable)?;
    Ok(())
}

fn sidecar_path_for(path: &str) -> String {
    format!("{path}.remote-conflict")
}

fn entries_equal(a: &TreeEntry, b: &TreeEntry) -> bool {
    a.blob == b.blob && a.executable == b.executable
}

fn resolve_exec_bit(base: bool, local: bool, remote: bool) -> bool {
    if local == remote || remote == base {
        local
    } else {
        remote
    }
}

fn choose_non_colliding_marker_len(inputs: &[&str]) -> usize {
    let mut k = 7usize;
    loop {
        let lt = "<".repeat(k);
        let eq = "=".repeat(k);
        let gt = ">".repeat(k);
        let collides = inputs
            .iter()
            .any(|s| s.contains(&lt) || s.contains(&eq) || s.contains(&gt));
        if !collides {
            return k;
        }
        k += 1;
    }
}

fn reformat_conflict_markers(raw: &str, marker_len: usize) -> String {
    let ours_tag = format!("{} ours\n", "<".repeat(marker_len));
    let eq_tag = format!("{}\n", "=".repeat(marker_len));
    let theirs_tag = format!("{} theirs\n", ">".repeat(marker_len));

    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;

    while cursor < raw.len() {
        let rest = &raw[cursor..];
        let next = [
            rest.find(&ours_tag).map(|p| (p, ours_tag.len(), "<<<<<<< LOCAL\n")),
            rest.find(&eq_tag).map(|p| (p, eq_tag.len(), "=======\n")),
            rest.find(&theirs_tag)
                .map(|p| (p, theirs_tag.len(), ">>>>>>> REMOTE\n")),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(pos, _, _)| *pos);

        let Some((rel_pos, tag_len, replacement)) = next else {
            out.push_str(rest);
            break;
        };

        out.push_str(&rest[..rel_pos]);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(replacement);
        cursor += rel_pos + tag_len;
    }

    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::core::object::Author;
    use crate::error::SdError;

    #[test]
    fn fast_forward_and_clean_three_way_text_merge() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("notes.txt"), "line1\nline2\nline3\nline4\n").unwrap();
        repo.stage_paths(&[Path::new("notes.txt")]).unwrap();
        let c1 = repo.commit("base", None).unwrap();

        // Branch feat advances cleanly (fast-forward target from main)
        repo.checkout("feat", true).unwrap();
        fs::write(root.join("notes.txt"), "line1\nline2\nline3\nline4-remote\n").unwrap();
        repo.stage_paths(&[Path::new("notes.txt")]).unwrap();
        let c_feat = repo.commit("feat edit end", None).unwrap();

        // Fast-forward main -> c_feat
        repo.checkout("main", false).unwrap();
        let ff = merge_commit(&repo, &c_feat, false, None).unwrap();
        assert_eq!(ff, MergeOutcome::FastForward(c_feat.clone()));
        assert_eq!(repo.resolve_head_commit().unwrap(), Some(c_feat.clone()));
        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "line1\nline2\nline3\nline4-remote\n"
        );

        // Now diverge: create branch side from c1 editing line1 while main has line4-remote
        repo.create_branch("side", Some(&c1)).unwrap();
        repo.checkout("side", false).unwrap();
        fs::write(root.join("notes.txt"), "line1-local\nline2\nline3\nline4\n").unwrap();
        fs::write(root.join("side_only.txt"), "side\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c_side = repo.commit("side edit start", None).unwrap();

        let override_author = Author {
            name: "Merge Bot".into(),
            email: "bot@sourcedriver.local".into(),
        };
        let clean = merge_commit(&repo, &c_feat, false, Some(override_author.clone())).unwrap();
        let merge_oid = match clean {
            MergeOutcome::Clean(oid) => oid,
            other => panic!("expected Clean merge, got {other:?}"),
        };

        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "line1-local\nline2\nline3\nline4-remote\n"
        );
        assert_eq!(fs::read_to_string(root.join("side_only.txt")).unwrap(), "side\n");

        let commit = repo.store().read_commit(&merge_oid).unwrap();
        assert_eq!(commit.parents, vec![c_side, c_feat]);
        assert_eq!(commit.author, override_author);
        assert_eq!(repo.resolve_head_commit().unwrap(), Some(merge_oid));
        assert!(!repo.sd_dir().join("MERGE_HEAD").exists());
        assert!(!repo.sd_dir().join("merge_conflicts.json").exists());
    }

    #[test]
    fn text_conflict_writes_standard_markers_and_blocks_commit_until_resolved() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("doc.txt"), "alpha\nbeta\ngamma\n").unwrap();
        repo.stage_paths(&[Path::new("doc.txt")]).unwrap();
        let _c1 = repo.commit("base", None).unwrap();

        repo.checkout("remote-branch", true).unwrap();
        fs::write(root.join("doc.txt"), "alpha\nbeta-remote\ngamma\n").unwrap();
        fs::write(root.join("remote_new.txt"), "added cleanly\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c_remote = repo.commit("remote edit", None).unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("doc.txt"), "alpha\nbeta-local\ngamma\n").unwrap();
        repo.stage_paths(&[Path::new("doc.txt")]).unwrap();
        let c_local = repo.commit("local edit", None).unwrap();

        let outcome = merge_commit(&repo, &c_remote, false, None).unwrap();
        let conflicts = match outcome {
            MergeOutcome::Conflicted(c) => c,
            other => panic!("expected Conflicted, got {other:?}"),
        };
        assert_eq!(
            conflicts,
            vec![MergeConflict {
                path: "doc.txt".into(),
                kind: ConflictKind::Text,
                remote_copy_path: None,
            }]
        );

        let content = fs::read_to_string(root.join("doc.txt")).unwrap();
        assert!(content.contains("<<<<<<< LOCAL\n"));
        assert!(content.contains("=======\n"));
        assert!(content.contains(">>>>>>> REMOTE\n"));
        assert!(!content.contains("||||||| original"));
        assert!(!content.contains("<<<<<<< ours"));
        assert!(!content.contains(">>>>>>> theirs"));
        assert_eq!(
            fs::read_to_string(root.join("remote_new.txt")).unwrap(),
            "added cleanly\n"
        );

        // Commit is blocked while conflicts remain
        let err = repo.commit("attempt premature commit", None).unwrap_err();
        assert!(matches!(err, SdError::MergeConflicts(ref p) if p == &vec!["doc.txt".to_string()]));

        // Resolve conflict and stage
        fs::write(root.join("doc.txt"), "alpha\nbeta-resolved\ngamma\n").unwrap();
        repo.stage_paths(&[Path::new("doc.txt")]).unwrap();
        assert!(repo.status().unwrap().conflicts.is_empty());

        let merge_oid = repo.commit("merge remote-branch", None).unwrap();
        let merge_obj = repo.store().read_commit(&merge_oid).unwrap();
        assert_eq!(merge_obj.parents, vec![c_local, c_remote]);
        assert!(!repo.sd_dir().join("MERGE_HEAD").exists());
        assert!(!repo.sd_dir().join("merge_conflicts.json").exists());
    }

    #[test]
    fn binary_and_modify_delete_conflicts_write_remote_conflict_sidecar() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets").join("img.bin"), b"\x00\x01\x02").unwrap();
        fs::write(root.join("del_local.txt"), "base-1\n").unwrap();
        fs::write(root.join("del_remote.txt"), "base-2\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let _c1 = repo.commit("base", None).unwrap();

        // Remote modifies img.bin, modifies del_local.txt, deletes del_remote.txt
        repo.checkout("remote-branch", true).unwrap();
        fs::write(root.join("assets").join("img.bin"), b"\x00\x09\x09").unwrap();
        fs::write(root.join("del_local.txt"), "remote-modified\n").unwrap();
        repo.remove_paths(&[Path::new("del_remote.txt")], false).unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c_remote = repo.commit("remote changes", None).unwrap();

        // Local modifies img.bin, deletes del_local.txt, modifies del_remote.txt
        repo.checkout("main", false).unwrap();
        fs::write(root.join("assets").join("img.bin"), b"\x00\x05\x05").unwrap();
        repo.remove_paths(&[Path::new("del_local.txt")], false).unwrap();
        fs::write(root.join("del_remote.txt"), "local-modified\n").unwrap();
        repo.stage_paths(&[Path::new("assets/img.bin"), Path::new("del_remote.txt")])
            .unwrap();
        let c_local = repo.commit("local changes", None).unwrap();

        let outcome = merge_commit(&repo, &c_remote, false, None).unwrap();
        let conflicts = match outcome {
            MergeOutcome::Conflicted(c) => c,
            other => panic!("expected Conflicted, got {other:?}"),
        };

        assert_eq!(
            conflicts,
            vec![
                MergeConflict {
                    path: "assets/img.bin".into(),
                    kind: ConflictKind::Binary,
                    remote_copy_path: Some("assets/img.bin.remote-conflict".into()),
                },
                MergeConflict {
                    path: "del_local.txt".into(),
                    kind: ConflictKind::ModifyDelete,
                    remote_copy_path: Some("del_local.txt.remote-conflict".into()),
                },
                MergeConflict {
                    path: "del_remote.txt".into(),
                    kind: ConflictKind::ModifyDelete,
                    remote_copy_path: None,
                },
            ]
        );

        // Local bytes kept & sidecars written
        assert_eq!(fs::read(root.join("assets").join("img.bin")).unwrap(), b"\x00\x05\x05");
        assert_eq!(
            fs::read(root.join("assets").join("img.bin.remote-conflict")).unwrap(),
            b"\x00\x09\x09"
        );
        assert!(!root.join("del_local.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("del_local.txt.remote-conflict")).unwrap(),
            "remote-modified\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("del_remote.txt")).unwrap(),
            "local-modified\n"
        );

        // Verify persisted .sd/merge_conflicts.json and .sd/MERGE_HEAD
        let persisted: Vec<MergeConflict> = serde_json::from_slice(
            &fs::read(repo.sd_dir().join("merge_conflicts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted, conflicts);
        assert_eq!(
            fs::read_to_string(repo.sd_dir().join("MERGE_HEAD"))
                .unwrap()
                .trim(),
            c_remote.as_str()
        );

        // Resolve all 3: keep local img.bin, keep local deletion of del_local.txt via rm, accept remote deletion of del_remote.txt via rm
        fs::remove_file(root.join("assets").join("img.bin.remote-conflict")).unwrap();
        fs::remove_file(root.join("del_local.txt.remote-conflict")).unwrap();
        repo.stage_paths(&[Path::new("assets/img.bin")]).unwrap();
        repo.remove_paths(&[Path::new("del_local.txt")], false).unwrap();
        repo.remove_paths(&[Path::new("del_remote.txt")], false).unwrap();

        assert!(repo.status().unwrap().conflicts.is_empty());
        let merge_oid = repo.commit("resolve binary and modify-delete", None).unwrap();
        let merge_obj = repo.store().read_commit(&merge_oid).unwrap();
        assert_eq!(merge_obj.parents, vec![c_local, c_remote]);
    }

    #[test] // Review Focus #5
    fn dirty_worktree_and_unrelated_histories_guards() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("shared.txt"), "same\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let _c1 = repo.commit("c1", None).unwrap();

        repo.checkout("feat", true).unwrap();
        fs::write(root.join("a.txt"), "v2-remote\n").unwrap();
        repo.stage_paths(&[Path::new("a.txt")]).unwrap();
        let c_feat = repo.commit("feat edits a", None).unwrap();

        repo.checkout("main", false).unwrap();
        fs::write(root.join("b.txt"), "main-only\n").unwrap();
        repo.stage_paths(&[Path::new("b.txt")]).unwrap();
        let c_main = repo.commit("main adds b", None).unwrap();

        // Uncommitted edit on a.txt (touched by incoming 3-way merge) -> abort with DirtyWorktree
        fs::write(root.join("a.txt"), "dirty-local\n").unwrap();
        let err = merge_commit(&repo, &c_feat, false, None).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["a.txt".to_string()]));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "dirty-local\n");
        assert!(!repo.sd_dir().join("MERGE_HEAD").exists());
        assert!(!repo.sd_dir().join("merge_conflicts.json").exists());
        assert_eq!(repo.resolve_head_commit().unwrap(), Some(c_main.clone()));

        // Restore a.txt, dirty unrelated shared.txt -> merge succeeds and preserves shared.txt edit
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("shared.txt"), "dirty-unrelated\n").unwrap();
        let res = merge_commit(&repo, &c_feat, false, None).unwrap();
        assert!(matches!(res, MergeOutcome::Clean(_)));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "v2-remote\n");
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "dirty-unrelated\n"
        );

        // Unrelated root commit requires allow_unrelated = true
        let orphan_blob = repo.store().write_blob(b"orphan\n").unwrap();
        let orphan_tree = Tree::new(vec![TreeEntry {
            path: "orphan.txt".into(),
            blob: orphan_blob.oid,
            md5: orphan_blob.md5,
            size: orphan_blob.size,
            executable: false,
        }]);
        let orphan_tree_oid = repo.store().write_tree(&orphan_tree).unwrap();
        let orphan_commit = Commit {
            version: 1,
            tree: orphan_tree_oid,
            parents: vec![],
            author: Author {
                name: "Other".into(),
                email: "other@example.com".into(),
            },
            timestamp: "2026-12-08T14:00:00Z".into(),
            message: "orphan".into(),
            source: CommitSource::Cli,
        };
        let orphan_oid = repo.store().write_commit(&orphan_commit).unwrap();

        let err = merge_commit(&repo, &orphan_oid, false, None).unwrap_err();
        assert!(matches!(err, SdError::UnrelatedHistories));

        let ok = merge_commit(&repo, &orphan_oid, true, None).unwrap();
        assert!(matches!(ok, MergeOutcome::Clean(_)));
        assert_eq!(fs::read_to_string(root.join("orphan.txt")).unwrap(), "orphan\n");

        // Fast-forward dirty worktree guard + unborn HEAD fast-forward
        let tmp2 = TempDir::new().unwrap();
        let root2 = tmp2.path();
        let unborn_repo = LocalRepo::init(root2, "main").unwrap();
        let b1 = unborn_repo.store().write_blob(b"first\n").unwrap();
        let t1 = Tree::new(vec![TreeEntry {
            path: "init.txt".into(),
            blob: b1.oid,
            md5: b1.md5,
            size: b1.size,
            executable: false,
        }]);
        let t1_oid = unborn_repo.store().write_tree(&t1).unwrap();
        let c_remote_1 = unborn_repo
            .store()
            .write_commit(&Commit {
                version: 1,
                tree: t1_oid,
                parents: vec![],
                author: Author {
                    name: "Alice".into(),
                    email: "alice@example.com".into(),
                },
                timestamp: "2026-12-08T14:05:00Z".into(),
                message: "init".into(),
                source: CommitSource::Cli,
            })
            .unwrap();

        // Untracked init.txt blocks unborn fast-forward without overwriting
        fs::write(root2.join("init.txt"), "untracked-local\n").unwrap();
        let err = merge_commit(&unborn_repo, &c_remote_1, false, None).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["init.txt".to_string()]));
        assert_eq!(
            fs::read_to_string(root2.join("init.txt")).unwrap(),
            "untracked-local\n"
        );
        assert_eq!(unborn_repo.resolve_head_commit().unwrap(), None);

        // Removing untracked file lets unborn fast-forward succeed
        fs::remove_file(root2.join("init.txt")).unwrap();
        let ff = merge_commit(&unborn_repo, &c_remote_1, false, None).unwrap();
        assert_eq!(ff, MergeOutcome::FastForward(c_remote_1.clone()));
        assert_eq!(unborn_repo.resolve_head_commit().unwrap(), Some(c_remote_1.clone()));
        assert_eq!(fs::read_to_string(root2.join("init.txt")).unwrap(), "first\n");

        // Already up-to-date returns FastForward(local_oid) cleanly
        let same = merge_commit(&unborn_repo, &c_remote_1, false, None).unwrap();
        assert_eq!(same, MergeOutcome::FastForward(c_remote_1));

        // Fast-forward on existing branch aborts on dirty worktree without advancing HEAD
        unborn_repo.checkout("topic", true).unwrap();
        fs::write(root2.join("init.txt"), "second\n").unwrap();
        unborn_repo.stage_paths(&[Path::new("init.txt")]).unwrap();
        let c_topic = unborn_repo.commit("topic", None).unwrap();
        unborn_repo.checkout("main", false).unwrap();
        fs::write(root2.join("init.txt"), "dirty-ff\n").unwrap();
        let err = merge_commit(&unborn_repo, &c_topic, false, None).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["init.txt".to_string()]));
        assert_eq!(fs::read_to_string(root2.join("init.txt")).unwrap(), "dirty-ff\n");
        assert_ne!(unborn_repo.resolve_head_commit().unwrap(), Some(c_topic));
    }

    #[test]
    fn is_binary_and_three_way_text_merge_edge_cases() {
        assert!(!is_binary(b""));
        assert!(!is_binary(b"hello utf-8: \xc3\xa9\n"));
        assert!(is_binary(b"abc\x00def"));
        assert!(is_binary(b"\xff\xfe"));

        // Clean merge without trailing newline preserved
        let (merged, conflict) = three_way_text_merge("a\nb\nc", "a1\nb\nc", "a\nb\nc2");
        assert!(!conflict);
        assert_eq!(merged, "a1\nb\nc2");

        // Conflict without trailing newline still puts markers on separate lines
        let (merged, conflict) = three_way_text_merge("a\nb", "a\nb-local", "a\nb-remote");
        assert!(conflict);
        assert_eq!(
            merged,
            "a\n<<<<<<< LOCAL\nb-local\n=======\nb-remote\n>>>>>>> REMOTE\n"
        );

        // Input containing literal `<<<<<<< ours` does not corrupt conflict markers
        let (merged, conflict) = three_way_text_merge(
            "head\nbody\n",
            "head\n<<<<<<< ours\n",
            "head\nremote\n",
        );
        assert!(conflict);
        assert!(merged.contains("<<<<<<< LOCAL\n<<<<<<< ours\n=======\nremote\n>>>>>>> REMOTE\n"));
    }

    #[test]
    fn stage_paths_dot_and_dir_clear_locally_deleted_modify_delete_conflicts() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("keep.txt"), "stay\n").unwrap();
        fs::write(root.join("sub").join("del_in_dir.txt"), "v1\n").unwrap();
        fs::write(root.join("del_root.txt"), "v1\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        repo.commit("base", None).unwrap();

        repo.checkout("remote", true).unwrap();
        fs::write(root.join("sub").join("del_in_dir.txt"), "remote-edit\n").unwrap();
        fs::write(root.join("del_root.txt"), "remote-edit\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        let c_remote = repo.commit("remote", None).unwrap();

        repo.checkout("main", false).unwrap();
        repo.remove_paths(
            &[Path::new("sub/del_in_dir.txt"), Path::new("del_root.txt")],
            false,
        )
        .unwrap();
        let c_local = repo.commit("local deletes", None).unwrap();

        let outcome = merge_commit(&repo, &c_remote, false, None).unwrap();
        assert!(matches!(outcome, MergeOutcome::Conflicted(ref c) if c.len() == 2));

        // Remove sidecar in `sub/` and stage directory `sub` -> clears ONLY `sub/del_in_dir.txt`
        fs::remove_file(root.join("sub").join("del_in_dir.txt.remote-conflict")).unwrap();
        repo.stage_paths(&[Path::new("sub")]).unwrap();
        assert_eq!(repo.status().unwrap().conflicts, vec!["del_root.txt"]);

        // Remove root sidecar and stage `.` -> clears remaining `del_root.txt`
        fs::remove_file(root.join("del_root.txt.remote-conflict")).unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        assert!(repo.status().unwrap().conflicts.is_empty());

        let merged = repo.commit("resolved via dir and dot", None).unwrap();
        assert_eq!(
            repo.store().read_commit(&merged).unwrap().parents,
            vec![c_local, c_remote]
        );
    }

    #[test]
    fn no_false_dirty_worktree_for_untracked_at_deleted_path_or_deleted_sidecar() {
        // Case A: untracked file at locally-deleted ModifyDelete path + remote deletes old sidecar
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::write(root.join("gone.txt"), "base\n").unwrap();
        fs::write(root.join("gone.txt.remote-conflict"), "old-sidecar\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x01").unwrap();
        fs::write(root.join("bin.dat.remote-conflict"), b"\x00\x02").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        repo.commit("base", None).unwrap();

        // Remote modifies gone.txt, modifies bin.dat, and deletes both old *.remote-conflict tracked files
        repo.checkout("remote", true).unwrap();
        fs::write(root.join("gone.txt"), "remote-edit\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x09").unwrap();
        repo.remove_paths(
            &[
                Path::new("gone.txt.remote-conflict"),
                Path::new("bin.dat.remote-conflict"),
            ],
            false,
        )
        .unwrap();
        repo.stage_paths(&[Path::new("gone.txt"), Path::new("bin.dat")])
            .unwrap();
        let c_remote = repo.commit("remote", None).unwrap();

        // Local deletes gone.txt and modifies bin.dat (keeping both old *.remote-conflict tracked)
        repo.checkout("main", false).unwrap();
        repo.remove_paths(&[Path::new("gone.txt")], false).unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x05").unwrap();
        repo.stage_paths(&[Path::new("bin.dat")]).unwrap();
        repo.commit("local", None).unwrap();

        // User has an untracked file at gone.txt (merge won't write gone.txt, only sidecar)
        fs::write(root.join("gone.txt"), "untracked-new\n").unwrap();

        let outcome = merge_commit(&repo, &c_remote, false, None).unwrap();
        let conflicts = match outcome {
            MergeOutcome::Conflicted(c) => c,
            other => panic!("expected Conflicted, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 2);
        // Untracked file at gone.txt preserved, and both sidecars written cleanly
        assert_eq!(
            fs::read_to_string(root.join("gone.txt")).unwrap(),
            "untracked-new\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("gone.txt.remote-conflict")).unwrap(),
            "remote-edit\n"
        );
        assert_eq!(
            fs::read(root.join("bin.dat.remote-conflict")).unwrap(),
            b"\x00\x09"
        );
    }

    #[test]
    fn replacing_clean_tracked_subtree_with_file_and_vice_versa_succeeds() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let repo = LocalRepo::init(root, "main").unwrap();

        fs::create_dir_all(root.join("a").join("nested")).unwrap();
        fs::write(root.join("a").join("nested").join("b.txt"), "dir-content\n").unwrap();
        fs::write(root.join("other.txt"), "base\n").unwrap();
        repo.stage_paths(&[Path::new(".")]).unwrap();
        repo.commit("base has dir a/nested/b.txt", None).unwrap();

        // Branch feat replaces subtree a/nested/b.txt with file `a`
        repo.checkout("feat", true).unwrap();
        repo.remove_paths(&[Path::new("a/nested/b.txt")], false).unwrap();
        fs::write(root.join("a"), "file-a\n").unwrap();
        repo.stage_paths(&[Path::new("a")]).unwrap();
        let c_feat = repo.commit("replace dir a with file a", None).unwrap();

        // Branch main makes unrelated edit to other.txt -> 3-way merge replaces cleanly tracked a/nested/b.txt with file a
        repo.checkout("main", false).unwrap();
        fs::write(root.join("other.txt"), "main-edit\n").unwrap();
        repo.stage_paths(&[Path::new("other.txt")]).unwrap();
        let c_main = repo.commit("main edit", None).unwrap();

        // First verify untracked file inside a/ still aborts with DirtyWorktree
        fs::write(root.join("a").join("untracked.txt"), "keep-me\n").unwrap();
        let err = merge_commit(&repo, &c_feat, false, None).unwrap_err();
        assert!(matches!(err, SdError::DirtyWorktree { ref paths } if paths == &vec!["a".to_string()]));
        fs::remove_file(root.join("a").join("untracked.txt")).unwrap();

        // Now clean subtree `a/` is replaced cleanly by file `a`
        let res = merge_commit(&repo, &c_feat, false, None).unwrap();
        assert!(matches!(res, MergeOutcome::Clean(_)));
        assert!(root.join("a").is_file());
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "file-a\n");
        assert_eq!(fs::read_to_string(root.join("other.txt")).unwrap(), "main-edit\n");

        // Checkout back to c_main replaces file `a` cleanly with `a/nested/b.txt`
        repo.checkout(c_main.as_str(), false).unwrap();
        assert!(root.join("a").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("a").join("nested").join("b.txt")).unwrap(),
            "dir-content\n"
        );
    }
}
