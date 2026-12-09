//! `sd publish`: squash the current branch's drafts into one commit and push only that.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::core::object::ObjectId;
use crate::core::repo::{atomic_write, HeadState, LocalRepo};
use crate::drive::client::DriveClient;
use crate::error::{SdError, SdResult};
use crate::sync::fetch_pull::{fetch, fetch_packs_and_refs, repo_folder_id};
use crate::sync::lock::inspect_lock;
use crate::sync::push::{push, push_commit, PushResult};
use crate::sync::remote;

const PENDING_FILE: &str = "PUBLISH_PENDING";

/// A publish commit that was built and recorded but not yet confirmed on Drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPublish {
    pub branch: String,
    pub draft_head: ObjectId,
    pub commit: ObjectId,
    pub drafts_folded: usize,
}

#[derive(Debug, Clone)]
pub struct PublishResult {
    pub push: PushResult,
    pub drafts_folded: usize,
    pub branch_updated: bool,
}

pub fn read_pending(repo: &LocalRepo) -> SdResult<Option<PendingPublish>> {
    let path = repo.sd_dir().join(PENDING_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
}

fn write_pending(repo: &LocalRepo, pending: &PendingPublish) -> SdResult<()> {
    atomic_write(&repo.sd_dir().join(PENDING_FILE), &serde_json::to_vec_pretty(pending)?)
}

fn clear_pending(repo: &LocalRepo) -> SdResult<()> {
    let path = repo.sd_dir().join(PENDING_FILE);
    if path.is_file() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Publishes the current branch, optionally auto-committing working-tree changes first.
pub async fn publish_with_all(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    title: &str,
    description: Option<&str>,
    auto_commit: bool,
) -> SdResult<PublishResult> {
    if auto_commit {
        if read_pending(repo)?.is_some() {
            return Err(SdError::Other("an interrupted publish is pending; run `sd publish --resume`".into()));
        }
        if !matches!(repo.head()?, HeadState::Branch(_)) {
            return Err(SdError::Other("cannot publish a detached HEAD; check out a branch first".into()));
        }
        let conflicts = repo.read_conflict_paths()?;
        if !conflicts.is_empty() {
            return Err(SdError::MergeConflicts(conflicts));
        }
        if repo.read_merge_head()?.is_some() {
            return Err(SdError::Other("a merge is in progress; finish it with `sd commit` first".into()));
        }
        if !repo.worktree_changes()?.is_empty() {
            if title.trim().is_empty() {
                return Err(SdError::Other("publish title must not be empty".into()));
            }
            repo.commit_all(title)?;
        }
    }
    publish(repo, client, title, description).await
}

/// Squashes all drafts of the current branch into one publish commit and pushes it.
pub async fn publish(repo: &LocalRepo, client: &dyn DriveClient, title: &str, description: Option<&str>) -> SdResult<PublishResult> {
    if read_pending(repo)?.is_some() {
        return Err(SdError::Other("an interrupted publish is pending; run `sd publish --resume`".into()));
    }
    let HeadState::Branch(branch) = repo.head()? else {
        return Err(SdError::Other("cannot publish a detached HEAD; check out a branch first".into()));
    };
    fetch_packs_and_refs(repo, client).await?;
    if let (Some(remote), Some(head)) = (repo.read_ref(&format!("refs/remotes/drive/{branch}"))?, repo.resolve_head_commit()?) {
        if repo.store().has_object(&remote) && repo.find_lca(&remote, &head)?.as_ref() != Some(&remote) {
            return Err(SdError::DivergedRemote);
        }
    }
    if let Some(r) = publish_published_head(repo, client, &branch).await? {
        return Ok(r);
    }
    let (commit, drafts_folded) = repo.build_publish_commit(title, description)?;
    let draft_head = repo.resolve_head_commit()?.ok_or_else(|| SdError::Other("nothing to publish".into()))?;
    let pending = PendingPublish { branch: branch.clone(), draft_head, commit: commit.clone(), drafts_folded };
    write_pending(repo, &pending)?;
    let result = push_commit(repo, client, &branch, &commit).await;
    finish(repo, &pending, result)
}

/// With no drafts but a `HEAD` that is already published elsewhere (e.g. a fast-forward merge
/// onto a published branch), moves the remote branch to `HEAD` without a new commit.
async fn publish_published_head(repo: &LocalRepo, client: &dyn DriveClient, branch: &str) -> SdResult<Option<PublishResult>> {
    let Some(head) = repo.resolve_head_commit()? else {
        return Ok(None);
    };
    let remote = repo.read_ref(&format!("refs/remotes/drive/{branch}"))?;
    if remote.as_ref() == Some(&head) || !repo.drafts()?.is_empty() || !repo.published_commits()?.contains(&head) {
        return Ok(None);
    }
    if !repo.worktree_changes()?.is_empty() {
        return Err(SdError::Other("uncommitted changes; run `sd commit`, `sd amend`, or `sd publish -a -m <title>`".into()));
    }
    let push = push_commit(repo, client, branch, &head).await?;
    Ok(Some(PublishResult { push, drafts_folded: 0, branch_updated: false }))
}

/// Finishes an interrupted publish recorded in `.sd/PUBLISH_PENDING`, or else an interrupted
/// default-branch push recorded in the remote lock.
pub async fn publish_resume(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<PublishResult> {
    let Some(pending) = read_pending(repo)? else {
        let push = push(repo, client, true).await?;
        return Ok(PublishResult { push, drafts_folded: 0, branch_updated: false });
    };
    let folder = repo_folder_id(repo)?;
    let sd = remote::find_sd_folder(client, &folder).await?;
    let marked = matches!(
        inspect_lock(client, &sd.id, Utc::now()).await?,
        Some((_, lock, _)) if lock.in_progress_target_commit.as_ref() == Some(&pending.commit)
    );
    let mut result = if marked {
        push(repo, client, true).await
    } else {
        push_commit(repo, client, &pending.branch, &pending.commit).await
    };
    if matches!(result, Err(SdError::DivergedRemote)) && already_landed(repo, client, &pending).await? {
        result = Ok(PushResult {
            branch: pending.branch.clone(),
            commit: pending.commit.clone(),
            pack_id: None,
            live_files_updated: 0,
            live_files_created: 0,
            live_files_moved: 0,
            live_files_trashed: 0,
        });
    }
    finish(repo, &pending, result)
}

/// True if an earlier attempt already put `pending.commit` into the remote branch's history
/// (it crashed after Drive was updated but before the local branch moved).
async fn already_landed(repo: &LocalRepo, client: &dyn DriveClient, pending: &PendingPublish) -> SdResult<bool> {
    fetch(repo, client).await?;
    Ok(match repo.read_ref(&format!("refs/remotes/drive/{}", pending.branch))? {
        Some(remote) => repo.find_lca(&pending.commit, &remote)?.as_ref() == Some(&pending.commit),
        None => false,
    })
}

fn finish(repo: &LocalRepo, pending: &PendingPublish, result: SdResult<PushResult>) -> SdResult<PublishResult> {
    match result {
        Ok(push) => {
            let branch_updated = finalize(repo, pending)?;
            clear_pending(repo)?;
            Ok(PublishResult { push, drafts_folded: pending.drafts_folded, branch_updated })
        }
        // Drive refused before anything of ours was written, so the drafts are still the truth:
        // drop the pending record rather than leave the user stuck retrying it.
        Err(e @ (SdError::DivergedRemote | SdError::WebDriftExists | SdError::InterruptedPush { .. })) => {
            clear_pending(repo)?;
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// Moves the local branch onto the published commit, replaying drafts made after the publish
/// started. The publish commit has the same tree as `draft_head`, so nothing on disk changes.
fn finalize(repo: &LocalRepo, pending: &PendingPublish) -> SdResult<bool> {
    let ref_name = format!("refs/heads/{}", pending.branch);
    let Some(mut cur) = repo.read_ref(&ref_name)? else {
        return Ok(false);
    };
    let mut chain = Vec::new();
    while cur != pending.draft_head {
        let c = repo.store().read_commit(&cur)?;
        if c.parents.len() != 1 {
            return Ok(false);
        }
        let parent = c.parents[0].clone();
        chain.push(c);
        cur = parent;
    }
    let mut base = pending.commit.clone();
    for mut c in chain.into_iter().rev() {
        c.parents = vec![base];
        base = repo.store().write_commit(&c)?;
    }
    repo.write_ref(&ref_name, &base)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use crate::core::merge::merge_commit;
    use crate::core::object::{CommitSource, ObjectId};
    use crate::core::repo::LocalRepo;
    use crate::drive::types::DriveRole;
    use crate::error::SdError;
    use crate::sync::fetch_pull::pull;
    use crate::sync::push::{push, PushResult};
    use crate::sync::remote;
    use crate::sync::test_support::*;

    use super::*;

    fn draft(repo: &LocalRepo, path: &str, body: &str, msg: &str) -> ObjectId {
        let p = repo.root().join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        repo.commit_all(msg).unwrap()
    }

    fn head(repo: &LocalRepo) -> ObjectId {
        repo.resolve_head_commit().unwrap().unwrap()
    }

    async fn remote_head(env: &Env, branch: &str) -> ObjectId {
        let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
        remote::read_refs(&env.alice, &sd.id).await.unwrap().heads[branch].clone()
    }

    #[tokio::test]
    async fn publish_squashes_drafts_into_one_drive_commit() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        push(&env.repo, &env.alice, false).await.unwrap();
        let c0 = head(&env.repo);
        let d1 = draft(&env.repo, "a.txt", "1", "d1");
        let d2 = draft(&env.repo, "b.txt", "2", "d2");
        let d3 = draft(&env.repo, "a.txt", "3", "d3");

        let r = publish(&env.repo, &env.alice, "Feature X", None).await.unwrap();
        assert_eq!(r.drafts_folded, 3);
        assert!(r.branch_updated);
        let p = r.push.commit.clone();
        assert_eq!(remote_head(&env, "main").await, p);
        assert_eq!(head(&env.repo), p);
        assert_eq!(env.repo.read_ref("refs/remotes/drive/main").unwrap(), Some(p.clone()));
        let c = env.repo.store().read_commit(&p).unwrap();
        assert_eq!(c.parents, vec![c0]);
        assert_eq!(c.source, CommitSource::Publish);
        assert!(env.repo.drafts().unwrap().is_empty());
        assert!(read_pending(&env.repo).unwrap().is_none());

        let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
        let oids = pack_oids(&env.alice, &sd.id, r.push.pack_id.as_deref().unwrap()).await;
        assert!(oids.contains(&p));
        for d in [&d1, &d2, &d3] {
            assert!(!oids.contains(d), "draft {d} must not be uploaded");
        }
        let a = child_id(&env.alice, &env.folder, "a.txt").await;
        assert_eq!(env.alice.download_bytes(&a).await.unwrap(), b"3");
    }

    #[tokio::test]
    async fn publish_new_branch_parents_on_published_main() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        let m = publish(&env.repo, &env.alice, "Base", None).await.unwrap().push.commit;
        env.repo.checkout("feat", true).unwrap();
        draft(&env.repo, "f.txt", "1", "f1");
        let r = publish(&env.repo, &env.alice, "Feat", None).await.unwrap();
        assert_eq!(r.push.branch, "feat");
        assert_eq!(remote_head(&env, "feat").await, r.push.commit);
        assert_eq!(env.repo.store().read_commit(&r.push.commit).unwrap().parents, vec![m]);
    }

    #[tokio::test]
    async fn publish_after_pull_merge_has_single_parent() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "a0");
        publish(&env.repo, &env.alice, "P1", None).await.unwrap();
        let bob_drive = env.alice.clone_as(user("bob"), DriveRole::Editor);
        let (bob, _bt) = new_local(&env.folder);
        pull(&bob, &bob_drive, false).await.unwrap();

        draft(&env.repo, "a.txt", "1", "a1");
        let p2 = publish(&env.repo, &env.alice, "P2", None).await.unwrap().push.commit;
        draft(&bob, "b.txt", "b", "b1");
        assert!(matches!(publish(&bob, &bob_drive, "B", None).await, Err(SdError::DivergedRemote)));
        assert!(read_pending(&bob).unwrap().is_none());

        pull(&bob, &bob_drive, false).await.unwrap();
        let r = publish(&bob, &bob_drive, "B", None).await.unwrap();
        assert_eq!(bob.store().read_commit(&r.push.commit).unwrap().parents, vec![p2]);
    }

    #[tokio::test]
    async fn publish_merge_of_published_branch_keeps_two_parents_and_small_pack() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        publish(&env.repo, &env.alice, "Base", None).await.unwrap();
        env.repo.checkout("feat", true).unwrap();
        draft(&env.repo, "f.txt", "1", "f1");
        let f = publish(&env.repo, &env.alice, "Feat", None).await.unwrap().push.commit;
        env.repo.checkout("main", false).unwrap();
        draft(&env.repo, "m.txt", "1", "m1");
        let m2 = publish(&env.repo, &env.alice, "Main 2", None).await.unwrap().push.commit;
        merge_commit(&env.repo, &f, false, None).unwrap();

        let r = publish(&env.repo, &env.alice, "Merge feat", None).await.unwrap();
        let mut want = vec![f.clone(), m2.clone()];
        want.sort();
        assert_eq!(env.repo.store().read_commit(&r.push.commit).unwrap().parents, want);
        let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
        let oids = pack_oids(&env.alice, &sd.id, r.push.pack_id.as_deref().unwrap()).await;
        assert!(oids.contains(&r.push.commit));
        assert!(!oids.contains(&f) && !oids.contains(&m2), "published history re-uploaded");
    }

    #[tokio::test]
    async fn interrupted_publish_resumes_same_commit_and_replays_new_drafts() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        push(&env.repo, &env.alice, false).await.unwrap();
        draft(&env.repo, "a.txt", "1", "d1");
        let d2 = draft(&env.repo, "b.txt", "2", "d2");

        env.alice.fail_after_n_writes(Some(env.alice.write_count() + 4));
        assert!(publish(&env.repo, &env.alice, "Interrupted", None).await.is_err());
        env.alice.fail_after_n_writes(None);
        let pending = read_pending(&env.repo).unwrap().expect("pending kept after crash");
        assert_eq!(pending.draft_head, d2);
        assert_eq!(head(&env.repo), d2, "local drafts untouched");

        let e = publish(&env.repo, &env.alice, "Again", None).await.unwrap_err().to_string();
        assert!(e.contains("--resume"), "{e}");

        draft(&env.repo, "c.txt", "3", "d3");
        let r = publish_resume(&env.repo, &env.alice).await.unwrap();
        assert_eq!(r.push.commit, pending.commit);
        assert!(r.branch_updated);
        assert_eq!(remote_head(&env, "main").await, pending.commit);
        let top = env.repo.store().read_commit(&head(&env.repo)).unwrap();
        assert_eq!(top.message, "d3");
        assert_eq!(top.parents, vec![pending.commit.clone()]);
        assert!(env.repo.worktree_changes().unwrap().is_empty());
        assert!(read_pending(&env.repo).unwrap().is_none());
    }

    #[tokio::test]
    async fn publish_rejected_by_remote_clears_pending() {
        let env = env().await;
        draft(&env.repo, "README.md", "a\n", "base");
        publish(&env.repo, &env.alice, "Base", None).await.unwrap();
        let readme = child_id(&env.alice, &env.folder, "README.md").await;
        env.alice.simulate_web_edit(&readme, b"web\n", user("carol")).unwrap();
        draft(&env.repo, "x.txt", "x", "x1");
        let before = env.alice.subtree_list_count();
        assert!(matches!(publish(&env.repo, &env.alice, "X", None).await, Err(SdError::WebDriftExists)));
        assert_eq!(env.alice.subtree_list_count() - before, 1);
        assert!(read_pending(&env.repo).unwrap().is_none());

        let pending = PendingPublish { branch: "main".into(), draft_head: head(&env.repo), commit: head(&env.repo), drafts_folded: 1 };
        write_pending(&env.repo, &pending).unwrap();
        let held: SdResult<PushResult> = Err(SdError::LockHeld { owner: "bob".into(), expires_at: "later".into() });
        assert!(finish(&env.repo, &pending, held).is_err());
        assert!(read_pending(&env.repo).unwrap().is_some(), "transient failure keeps pending");
        assert!(finish(&env.repo, &pending, Err(SdError::WebDriftExists)).is_err());
        assert!(read_pending(&env.repo).unwrap().is_none(), "rejection clears pending");
    }

    #[tokio::test] // Review Focus #4
    async fn publish_scans_live_tree_once_on_default_and_zero_on_feature_branch() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        let before_main = env.alice.subtree_list_count();
        publish(&env.repo, &env.alice, "Base", None).await.unwrap();
        assert_eq!(env.alice.subtree_list_count() - before_main, 1);

        env.repo.checkout("feat", true).unwrap();
        draft(&env.repo, "f.txt", "1", "f1");
        let before_feat = env.alice.subtree_list_count();
        publish(&env.repo, &env.alice, "Feat", None).await.unwrap();
        assert_eq!(env.alice.subtree_list_count() - before_feat, 0);

        env.repo.checkout("main", false).unwrap();
        draft(&env.repo, "a.txt", "2", "m2");
        let before_main2 = env.alice.subtree_list_count();
        publish(&env.repo, &env.alice, "Main 2", None).await.unwrap();
        assert_eq!(env.alice.subtree_list_count() - before_main2, 1);
    }

    #[tokio::test]
    async fn publish_after_fast_forward_merge_moves_remote_branch() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        publish(&env.repo, &env.alice, "Base", None).await.unwrap();
        env.repo.checkout("feat", true).unwrap();
        draft(&env.repo, "f.txt", "1", "f1");
        let f = publish(&env.repo, &env.alice, "Feat", None).await.unwrap().push.commit;
        env.repo.checkout("main", false).unwrap();
        merge_commit(&env.repo, &f, false, None).unwrap(); // fast-forward onto published f
        let r = publish(&env.repo, &env.alice, "ignored", None).await.unwrap();
        assert_eq!(r.push.commit, f);
        assert_eq!(r.drafts_folded, 0);
        assert_eq!(remote_head(&env, "main").await, f);
        assert!(!child_id(&env.alice, &env.folder, "f.txt").await.is_empty());
        let e = publish(&env.repo, &env.alice, "again", None).await.unwrap_err().to_string();
        assert!(e.contains("nothing to publish"), "{e}");
    }

    #[tokio::test]
    async fn interrupted_push_error_clears_pending() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        let h = head(&env.repo);
        let pending = PendingPublish { branch: "main".into(), draft_head: h.clone(), commit: h, drafts_folded: 1 };
        write_pending(&env.repo, &pending).unwrap();
        let interrupted = Err(SdError::InterruptedPush { owner: "bob".into(), target_commit: "x".into(), expires_at: "later".into() });
        assert!(finish(&env.repo, &pending, interrupted).is_err());
        assert!(read_pending(&env.repo).unwrap().is_none());
    }

    #[tokio::test]
    async fn resume_succeeds_when_commit_already_landed_and_remote_moved_on() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0", "base");
        push(&env.repo, &env.alice, false).await.unwrap();
        let d1 = draft(&env.repo, "a.txt", "1", "d1");
        let (commit, n) = env.repo.build_publish_commit("P", None).unwrap();
        let pending = PendingPublish { branch: "main".into(), draft_head: d1.clone(), commit: commit.clone(), drafts_folded: n };
        write_pending(&env.repo, &pending).unwrap();
        // The push landed, but the local finish never ran (simulated crash).
        crate::sync::push::push_commit(&env.repo, &env.alice, "main", &commit).await.unwrap();
        env.repo.write_ref("refs/heads/main", &d1).unwrap();
        // Someone else publishes on top before we resume.
        let bob_drive = env.alice.clone_as(user("bob"), DriveRole::Editor);
        let (bob, _bt) = new_local(&env.folder);
        pull(&bob, &bob_drive, false).await.unwrap();
        draft(&bob, "b.txt", "b", "b1");
        publish(&bob, &bob_drive, "B", None).await.unwrap();

        let r = publish_resume(&env.repo, &env.alice).await.unwrap();
        assert!(r.branch_updated);
        assert_eq!(head(&env.repo), commit);
        assert!(read_pending(&env.repo).unwrap().is_none());
    }

    #[tokio::test] // Review Focus #5
    async fn publish_all_auto_commits_and_preserves_draft_on_rejection_and_blocks_conflicts() {
        let env = env().await;
        draft(&env.repo, "a.txt", "0\n", "base");
        publish(&env.repo, &env.alice, "Base", None).await.unwrap();

        // 1. Dirty worktree + auto_commit = false errors with publish -a hint; auto_commit = true succeeds in 1 step.
        std::fs::write(env.dir.path().join("a.txt"), "1\n").unwrap();
        let hint_err = publish_with_all(&env.repo, &env.alice, "No auto", None, false).await.unwrap_err().to_string();
        assert!(hint_err.contains("sd publish -a -m <title>"), "{hint_err}");
        let r1 = publish_with_all(&env.repo, &env.alice, "One step", None, true).await.unwrap();
        assert_eq!(r1.drafts_folded, 1);
        assert!(env.repo.worktree_changes().unwrap().is_empty());
        assert_eq!(remote_head(&env, "main").await, r1.push.commit);

        // 2. Clean worktree + existing draft + auto_commit = true publishes existing draft without error.
        draft(&env.repo, "b.txt", "b\n", "existing draft");
        let r2 = publish_with_all(&env.repo, &env.alice, "Existing draft", None, true).await.unwrap();
        assert_eq!(r2.drafts_folded, 1);
        assert_eq!(remote_head(&env, "main").await, r2.push.commit);

        // 3. Dirty worktree + Drive Web drift + auto_commit = true returns WebDriftExists AND leaves new draft committed.
        let a_id = child_id(&env.alice, &env.folder, "a.txt").await;
        env.alice.simulate_web_edit(&a_id, b"web edit\n", user("carol")).unwrap();
        std::fs::write(env.dir.path().join("c.txt"), "local dirty\n").unwrap();
        let err = publish_with_all(&env.repo, &env.alice, "Will drift", None, true).await.unwrap_err();
        assert!(matches!(err, SdError::WebDriftExists), "unexpected error: {err:?}");
        assert!(env.repo.worktree_changes().unwrap().is_empty());
        assert_eq!(env.repo.drafts().unwrap().len(), 1);

        // 4. Unresolved merge conflict + auto_commit = true fails with SdError::MergeConflicts without creating a commit.
        let env_c = crate::sync::test_support::env().await;
        draft(&env_c.repo, "f.txt", "a\nb\nc\n", "base");
        env_c.repo.checkout("other", true).unwrap();
        draft(&env_c.repo, "f.txt", "a\nX\nc\n", "other");
        env_c.repo.checkout("main", false).unwrap();
        draft(&env_c.repo, "f.txt", "a\nY\nc\n", "main");
        let before_head = head(&env_c.repo);
        let outcome = merge_commit(&env_c.repo, &env_c.repo.read_ref("refs/heads/other").unwrap().unwrap(), false, None).unwrap();
        assert!(matches!(outcome, crate::core::merge::MergeOutcome::Conflicted(_)));
        let err = publish_with_all(&env_c.repo, &env_c.alice, "Conflict publish", None, true).await.unwrap_err();
        assert!(matches!(err, SdError::MergeConflicts(_)), "unexpected error: {err:?}");
        assert_eq!(head(&env_c.repo), before_head);
    }

    #[tokio::test]
    async fn publish_emits_progress_milestones_without_touching_stdout() {
        use std::sync::{Arc, Mutex};

        let env = env().await;
        draft(&env.repo, "a.txt", "0\n", "d1");
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let cb: crate::sync::progress::ProgressFn = Arc::new(move |msg| {
            seen_cb.lock().unwrap().push(msg.to_string());
        });

        crate::sync::progress::with_progress(cb, publish(&env.repo, &env.alice, "Initial", None))
            .await
            .unwrap();

        let msgs = seen.lock().unwrap();
        assert!(msgs.iter().any(|m| m.contains("Checking remote history")), "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("Scanning Google Drive")), "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("Uploading pack")), "{msgs:?}");
        assert!(
            msgs.iter().any(|m| m.contains("Syncing live tree (1 created, 0 updated, 0 moved, 0 trashed)")),
            "{msgs:?}"
        );
    }
}
