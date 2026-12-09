//! Sapling-style draft stack: no staging area, mutable local drafts, and one squashed
//! publish commit per `sd publish`. A commit is "published" once it is reachable from any
//! `refs/remotes/drive/*` ref.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;

use chrono::{SecondsFormat, Utc};

use crate::core::diff::{diff_trees, format_unified_diff};
use crate::core::object::{sha256_id, Author, Commit, CommitSource, ObjectId, Tree, TreeEntry};
use crate::core::repo::{collect_branch_refs, rel_to_os_path, HeadState, LocalRepo};
use crate::error::{SdError, SdResult};

/// Working-tree changes relative to `HEAD` (what the next `sd commit` would record).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeChanges {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl WorktreeChanges {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

fn err(msg: &str) -> SdError {
    SdError::Other(msg.into())
}

impl LocalRepo {
    /// All `refs/remotes/drive/*` heads as `(branch, oid)`, sorted by branch name.
    pub fn remote_tracking_heads(&self) -> SdResult<Vec<(String, ObjectId)>> {
        let dir = self.sd_dir().join("refs").join("remotes").join("drive");
        let mut out = Vec::new();
        if dir.is_dir() {
            collect_branch_refs(&dir, &dir, &None, &mut out)?;
        }
        let mut heads: Vec<_> = out.into_iter().map(|(n, o, _)| (n, o)).collect();
        heads.sort();
        Ok(heads)
    }

    /// Commits reachable from any remote-tracking head that is present in the local store.
    pub fn published_commits(&self) -> SdResult<HashSet<ObjectId>> {
        let mut seen = HashSet::new();
        let mut queue: VecDeque<ObjectId> = self.remote_tracking_heads()?.into_iter().map(|(_, o)| o).collect();
        while let Some(oid) = queue.pop_front() {
            if !self.store().has_object(&oid) || !seen.insert(oid.clone()) {
                continue;
            }
            queue.extend(self.store().read_commit(&oid)?.parents);
        }
        Ok(seen)
    }

    /// Unpublished commits reachable from `HEAD`, children before parents (newest first).
    pub fn drafts(&self) -> SdResult<Vec<(ObjectId, Commit)>> {
        let published = self.published_commits()?;
        self.drafts_with(&published)
    }

    fn drafts_with(&self, published: &HashSet<ObjectId>) -> SdResult<Vec<(ObjectId, Commit)>> {
        let Some(head) = self.resolve_head_commit()? else {
            return Ok(Vec::new());
        };
        // Iterative DFS post-order yields parents before children; reverse it.
        let mut seen = HashSet::new();
        let mut post = Vec::new();
        let mut stack = vec![(head, false)];
        while let Some((oid, expanded)) = stack.pop() {
            if expanded {
                let c = self.store().read_commit(&oid)?;
                post.push((oid, c));
                continue;
            }
            if published.contains(&oid) || !seen.insert(oid.clone()) {
                continue;
            }
            let parents = self.store().read_commit(&oid)?.parents;
            stack.push((oid, true));
            for p in parents.into_iter().rev() {
                stack.push((p, false));
            }
        }
        post.reverse();
        Ok(post)
    }

    /// Nearest published ancestors of the draft stack (the publish commit's parents).
    pub fn public_frontier(&self) -> SdResult<Vec<ObjectId>> {
        let published = self.published_commits()?;
        self.frontier_with(&published)
    }

    fn frontier_with(&self, published: &HashSet<ObjectId>) -> SdResult<Vec<ObjectId>> {
        let Some(head) = self.resolve_head_commit()? else {
            return Ok(Vec::new());
        };
        let drafts = self.drafts_with(published)?;
        if drafts.is_empty() {
            return Ok(if published.contains(&head) { vec![head] } else { Vec::new() });
        }
        let cands: BTreeSet<ObjectId> = drafts
            .iter()
            .flat_map(|(_, c)| c.parents.iter())
            .filter(|p| published.contains(*p))
            .cloned()
            .collect();
        let mut out = Vec::new();
        for c in &cands {
            let mut dominated = false;
            for other in &cands {
                if other != c && self.find_lca(c, other)?.as_ref() == Some(c) {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                out.push(c.clone());
            }
        }
        Ok(out)
    }

    /// Working-tree changes relative to `HEAD`.
    pub fn worktree_changes(&self) -> SdResult<WorktreeChanges> {
        Ok(self.status()?.changes)
    }

    /// Unified diff of the working tree against `base_tree`.
    pub fn diff_tree_worktree(&self, base_tree: &Tree) -> SdResult<String> {
        let ignore = self.ignore_matcher()?;
        let mut paths = self.scan_worktree_files(&ignore)?;
        let mut base_entries: BTreeMap<&str, &TreeEntry> = BTreeMap::new();
        for entry in &base_tree.entries {
            base_entries.insert(entry.path.as_str(), entry);
            paths.insert(entry.path.clone());
        }

        let mut out = String::new();
        for path in paths {
            let disk = rel_to_os_path(self.root(), &path);
            let new = if disk.is_file() {
                fs::read(&disk)?
            } else {
                Vec::new()
            };
            let old = match base_entries.get(path.as_str()) {
                Some(entry) => {
                    if disk.is_file()
                        && new.len() as u64 == entry.size
                        && sha256_id(&new) == entry.blob
                    {
                        continue;
                    }
                    self.store().read_blob(&entry.blob)?
                }
                None => Vec::new(),
            };
            out.push_str(&format_unified_diff(&path, &old, &new));
        }
        Ok(out)
    }

    /// Unified diff of the working tree against `HEAD`.
    pub fn diff_head_worktree(&self) -> SdResult<String> {
        let head_tree = self.load_tree_for_commit(self.resolve_head_commit()?.as_ref())?;
        self.diff_tree_worktree(&head_tree)
    }

    /// Unified diff of `oid` against its first parent (or empty tree for a root commit).
    pub fn diff_commit_first_parent(&self, oid: &ObjectId) -> SdResult<String> {
        let commit = self.store().read_commit(oid)?;
        let parent_tree = self.load_tree_for_commit(commit.parents.first())?;
        let commit_tree = self.store().read_tree(&commit.tree)?;
        let diff = diff_trees(&parent_tree, &commit_tree);

        let mut changes: BTreeMap<&str, (Option<&ObjectId>, Option<&ObjectId>)> = BTreeMap::new();
        for entry in &diff.added {
            changes.insert(entry.path.as_str(), (None, Some(&entry.blob)));
        }
        for (old_entry, new_entry) in &diff.modified {
            changes.insert(
                new_entry.path.as_str(),
                (Some(&old_entry.blob), Some(&new_entry.blob)),
            );
        }
        for entry in &diff.deleted {
            changes.insert(entry.path.as_str(), (Some(&entry.blob), None));
        }

        let mut out = String::new();
        for (path, (old_oid, new_oid)) in changes {
            if old_oid == new_oid {
                continue;
            }
            let old = match old_oid {
                Some(id) => self.store().read_blob(id)?,
                None => Vec::new(),
            };
            let new = match new_oid {
                Some(id) => self.store().read_blob(id)?,
                None => Vec::new(),
            };
            out.push_str(&format_unified_diff(path, &old, &new));
        }
        Ok(out)
    }

    fn head_tree_oid(&self) -> SdResult<ObjectId> {
        let tree = self.load_tree_for_commit(self.resolve_head_commit()?.as_ref())?;
        self.store().write_tree(&tree)
    }

    /// Records every working-tree change as a new draft (no staging area).
    pub fn commit_all(&self, message: &str) -> SdResult<ObjectId> {
        let conflicts = self.read_conflict_paths()?;
        if !conflicts.is_empty() {
            return Err(SdError::MergeConflicts(conflicts));
        }
        let tree_oid = self.store().write_tree(&self.snapshot_worktree()?)?;
        if self.read_merge_head()?.is_none() && tree_oid == self.head_tree_oid()? {
            return Err(err("nothing to commit, working tree clean"));
        }
        self.commit_with_tree(message, tree_oid, None)
    }

    /// Returns the `HEAD` commit if it is a draft that may be rewritten.
    fn rewritable_head(&self, verb: &str) -> SdResult<(ObjectId, Commit)> {
        if !self.read_conflict_paths()?.is_empty() || self.read_merge_head()?.is_some() {
            return Err(err("a merge is in progress; finish it with `sd commit` first"));
        }
        let head = self.resolve_head_commit()?.ok_or_else(|| err("no commits yet"))?;
        if self.published_commits()?.contains(&head) {
            return Err(SdError::Other(format!("cannot {verb} a published commit")));
        }
        let c = self.store().read_commit(&head)?;
        Ok((head, c))
    }

    /// Folds working-tree changes (and optionally a new message) into the top draft.
    pub fn amend(&self, message: Option<&str>) -> SdResult<ObjectId> {
        let (_, old) = self.rewritable_head("amend")?;
        let tree = self.store().write_tree(&self.snapshot_worktree()?)?;
        if tree == old.tree && message.is_none() {
            return Err(err("nothing to amend"));
        }
        if let Some(m) = message {
            if m.trim().is_empty() {
                return Err(err("commit message must not be empty"));
            }
        }
        let config = self.load_config()?;
        let commit = Commit {
            version: 1,
            tree,
            parents: old.parents,
            author: Author { name: config.author_name, email: config.author_email },
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            message: message.map(str::to_string).unwrap_or(old.message),
            source: CommitSource::Cli,
        };
        let oid = self.store().write_commit(&commit)?;
        self.advance_head(&oid)?;
        Ok(oid)
    }

    /// Drops the top draft; its changes stay in the working tree as uncommitted edits.
    pub fn uncommit(&self) -> SdResult<ObjectId> {
        let (_, old) = self.rewritable_head("uncommit")?;
        let parent = old.parents.first().cloned().ok_or_else(|| err("cannot uncommit the root commit"))?;
        self.advance_head(&parent)?;
        Ok(parent)
    }

    /// Writes (without moving any ref) the commit that squashes all drafts of the current
    /// branch onto their public frontier. Returns it and the number of drafts folded.
    pub fn build_publish_commit(&self, title: &str, description: Option<&str>) -> SdResult<(ObjectId, usize)> {
        if let HeadState::Detached(_) = self.head()? {
            return Err(err("cannot publish a detached HEAD; check out a branch first"));
        }
        if !self.read_conflict_paths()?.is_empty() || self.read_merge_head()?.is_some() {
            return Err(err("a merge is in progress; finish it with `sd commit` first"));
        }
        if !self.worktree_changes()?.is_empty() {
            return Err(err("uncommitted changes; run `sd commit`, `sd amend`, or `sd publish -a -m <title>`"));
        }
        if title.trim().is_empty() {
            return Err(err("publish title must not be empty"));
        }
        let published = self.published_commits()?;
        let drafts = self.drafts_with(&published)?;
        let (_, top) = drafts.first().ok_or_else(|| err("nothing to publish"))?;
        let description = match description {
            Some(d) => d.to_string(),
            None => drafts
                .iter()
                .rev()
                .map(|(_, c)| format!("- {}", c.message.lines().next().unwrap_or("")))
                .collect::<Vec<_>>()
                .join("\n"),
        };
        let message = if description.trim().is_empty() {
            title.to_string()
        } else {
            format!("{title}\n\n{description}")
        };
        let config = self.load_config()?;
        let commit = Commit {
            version: 1,
            tree: top.tree.clone(),
            parents: self.frontier_with(&published)?,
            author: Author { name: config.author_name, email: config.author_email },
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            message,
            source: CommitSource::Publish,
        };
        Ok((self.store().write_commit(&commit)?, drafts.len()))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use crate::core::merge::{merge_commit, MergeOutcome};
    use crate::core::object::{CommitSource, ObjectId};
    use crate::core::repo::LocalRepo;

    fn repo() -> (LocalRepo, TempDir) {
        let tmp = TempDir::new().unwrap();
        (LocalRepo::init(tmp.path(), "main").unwrap(), tmp)
    }

    fn write(repo: &LocalRepo, path: &str, body: &str) {
        let p = repo.root().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn publish_as(repo: &LocalRepo, branch: &str, oid: &ObjectId) {
        repo.write_ref(&format!("refs/remotes/drive/{branch}"), oid).unwrap();
    }

    fn head(repo: &LocalRepo) -> ObjectId {
        repo.resolve_head_commit().unwrap().unwrap()
    }

    #[test]
    fn commit_all_includes_new_modified_deleted_without_add() {
        let (r, _t) = repo();
        write(&r, "a.txt", "1");
        write(&r, "b.txt", "2");
        r.commit_all("c1").unwrap();
        write(&r, "a.txt", "1b");
        fs::remove_file(r.root().join("b.txt")).unwrap();
        write(&r, "c.txt", "3");
        let ch = r.worktree_changes().unwrap();
        assert_eq!(ch.added, vec!["c.txt"]);
        assert_eq!(ch.modified, vec!["a.txt"]);
        assert_eq!(ch.deleted, vec!["b.txt"]);
        assert!(r.diff_head_worktree().unwrap().contains("+1b"));
        r.commit_all("c2").unwrap();
        assert!(r.worktree_changes().unwrap().is_empty());
        assert!(r.commit_all("c3").is_err());
    }

    #[test]
    fn amend_and_uncommit_only_touch_drafts_and_keep_worktree() {
        let (r, _t) = repo();
        write(&r, "a.txt", "1");
        let c1 = r.commit_all("c1").unwrap();
        publish_as(&r, "main", &c1);
        write(&r, "x.txt", "x");
        r.commit_all("d1").unwrap();
        write(&r, "y.txt", "y");
        let c3 = r.amend(None).unwrap();
        let commit = r.store().read_commit(&c3).unwrap();
        assert_eq!(commit.parents, vec![c1.clone()]);
        assert_eq!(commit.message, "d1");
        let tree = r.store().read_tree(&commit.tree).unwrap();
        let paths: Vec<_> = tree.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt", "x.txt", "y.txt"]);
        let c4 = r.amend(Some("d1b")).unwrap();
        assert_eq!(r.store().read_commit(&c4).unwrap().message, "d1b");

        assert_eq!(r.uncommit().unwrap(), c1);
        assert_eq!(head(&r), c1);
        assert!(r.root().join("x.txt").is_file() && r.root().join("y.txt").is_file());
        assert_eq!(r.worktree_changes().unwrap().added, vec!["x.txt", "y.txt"]);

        let e = r.amend(None).unwrap_err().to_string();
        assert!(e.contains("published"), "{e}");
        let e = r.uncommit().unwrap_err().to_string();
        assert!(e.contains("published"), "{e}");
    }

    #[test]
    fn drafts_exclude_commits_published_on_other_branches() {
        let (r, _t) = repo();
        write(&r, "m.txt", "1");
        r.commit_all("m1").unwrap();
        write(&r, "m.txt", "2");
        let m2 = r.commit_all("m2").unwrap();
        publish_as(&r, "main", &m2);
        r.checkout("feat", true).unwrap();
        write(&r, "f.txt", "1");
        let f1 = r.commit_all("f1").unwrap();
        write(&r, "f.txt", "2");
        let f2 = r.commit_all("f2").unwrap();
        let ids: Vec<_> = r.drafts().unwrap().into_iter().map(|(o, _)| o).collect();
        assert_eq!(ids, vec![f2, f1]);
        assert_eq!(r.public_frontier().unwrap(), vec![m2]);
    }

    #[test]
    fn frontier_drops_ancestor_candidates() {
        let (r, _t) = repo();
        write(&r, "base.txt", "b");
        let base = r.commit_all("base").unwrap();
        publish_as(&r, "main", &base);
        write(&r, "d.txt", "d");
        r.commit_all("d1").unwrap();
        r.create_branch("r", Some(&base)).unwrap();
        r.checkout("r", false).unwrap();
        write(&r, "r.txt", "r");
        let r1 = r.commit_all("r1").unwrap();
        publish_as(&r, "main", &r1);
        r.checkout("main", false).unwrap();
        assert!(matches!(merge_commit(&r, &r1, false, None).unwrap(), MergeOutcome::Clean(_)));
        assert_eq!(r.public_frontier().unwrap(), vec![r1]);
    }

    #[test]
    fn build_publish_commit_squashes_drafts() {
        let (r, _t) = repo();
        write(&r, "a.txt", "0");
        r.commit_all("unpublished root").unwrap();
        let (root_pub, _) = r.build_publish_commit("Root", None).unwrap();
        assert!(r.store().read_commit(&root_pub).unwrap().parents.is_empty());

        r.uncommit().unwrap_err(); // root commit cannot be uncommitted
        let c0 = head(&r);
        publish_as(&r, "main", &c0);
        assert!(r.build_publish_commit("T", None).is_err(), "no drafts");
        write(&r, "a.txt", "1");
        r.commit_all("first\nbody").unwrap();
        write(&r, "a.txt", "2");
        let d2 = r.commit_all("second").unwrap();

        let (oid, n) = r.build_publish_commit("Title", None).unwrap();
        let c = r.store().read_commit(&oid).unwrap();
        assert_eq!(n, 2);
        assert_eq!(c.parents, vec![c0]);
        assert_eq!(c.tree, r.store().read_commit(&d2).unwrap().tree);
        assert_eq!(c.source, CommitSource::Publish);
        assert_eq!(c.message, "Title\n\n- first\n- second");
        assert_eq!(head(&r), d2);

        let (o2, _) = r.build_publish_commit("T", Some("desc")).unwrap();
        assert_eq!(r.store().read_commit(&o2).unwrap().message, "T\n\ndesc");
        assert!(r.build_publish_commit("  ", None).is_err(), "empty title");
        write(&r, "a.txt", "dirty");
        assert!(r.build_publish_commit("T", None).is_err(), "dirty worktree");
    }

    #[test]
    fn diff_tree_worktree_and_diff_commit_first_parent_cover_all_change_kinds() {
        let (r, _t) = repo();
        write(&r, "a.txt", "one\n");
        write(&r, "del.txt", "bye\n");
        let c1 = r.commit_all("root").unwrap();

        let root_diff = r.diff_commit_first_parent(&c1).unwrap();
        assert!(root_diff.contains("--- a/a.txt\n+++ b/a.txt\n"));
        assert!(root_diff.contains("--- a/del.txt\n+++ b/del.txt\n"));
        assert!(root_diff.find("a/a.txt").unwrap() < root_diff.find("a/del.txt").unwrap());

        write(&r, "a.txt", "two\n");
        fs::remove_file(r.root().join("del.txt")).unwrap();
        write(&r, "z.txt", "new\n");
        let c2 = r.commit_all("second").unwrap();

        let c2_diff = r.diff_commit_first_parent(&c2).unwrap();
        assert!(c2_diff.contains("-one\n+two\n"));
        assert!(c2_diff.contains("-bye\n"));
        assert!(c2_diff.contains("+new\n"));

        write(&r, "w.txt", "work\n");
        let c1_tree = r.load_tree_for_commit(Some(&c1)).unwrap();
        let vs_c1 = r.diff_tree_worktree(&c1_tree).unwrap();
        assert!(vs_c1.contains("-one\n+two\n"));
        assert!(vs_c1.contains("-bye\n"));
        assert!(vs_c1.contains("+work\n"));
        assert!(vs_c1.contains("+new\n"));
    }
}
