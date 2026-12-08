//! `sd publish`: squash the current branch's drafts into one commit and push only that.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::core::object::ObjectId;
use crate::core::repo::{atomic_write, HeadState, LocalRepo};
use crate::drive::client::DriveClient;
use crate::error::{SdError, SdResult};
use crate::sync::fetch_pull::{fetch, repo_folder_id};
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

/// Squashes all drafts of the current branch into one publish commit and pushes it.
pub async fn publish(repo: &LocalRepo, client: &dyn DriveClient, title: &str, description: Option<&str>) -> SdResult<PublishResult> {
    if read_pending(repo)?.is_some() {
        return Err(SdError::Other("an interrupted publish is pending; run `sd publish --resume`".into()));
    }
    let HeadState::Branch(branch) = repo.head()? else {
        return Err(SdError::Other("cannot publish a detached HEAD; check out a branch first".into()));
    };
    fetch(repo, client).await?;
    if let (Some(remote), Some(head)) = (repo.read_ref(&format!("refs/remotes/drive/{branch}"))?, repo.resolve_head_commit()?) {
        if repo.store().has_object(&remote) && repo.find_lca(&remote, &head)?.as_ref() != Some(&remote) {
            return Err(SdError::DivergedRemote);
        }
    }
    let (commit, drafts_folded) = repo.build_publish_commit(title, description)?;
    let draft_head = repo.resolve_head_commit()?.ok_or_else(|| SdError::Other("nothing to publish".into()))?;
    let pending = PendingPublish { branch: branch.clone(), draft_head, commit: commit.clone(), drafts_folded };
    write_pending(repo, &pending)?;
    let result = push_commit(repo, client, &branch, &commit).await;
    finish(repo, &pending, result)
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
    let result = if marked {
        push(repo, client, true).await
    } else {
        push_commit(repo, client, &pending.branch, &pending.commit).await
    };
    finish(repo, &pending, result)
}

fn finish(repo: &LocalRepo, pending: &PendingPublish, result: SdResult<PushResult>) -> SdResult<PublishResult> {
    match result {
        Ok(push) => {
            let branch_updated = finalize(repo, pending)?;
            clear_pending(repo)?;
            Ok(PublishResult { push, drafts_folded: pending.drafts_folded, branch_updated })
        }
        // Drive refused before writing anything: retrying the same commit can never succeed.
        Err(e @ (SdError::DivergedRemote | SdError::WebDriftExists)) => {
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
        assert!(matches!(publish(&env.repo, &env.alice, "X", None).await, Err(SdError::DivergedRemote)));
        assert!(read_pending(&env.repo).unwrap().is_none());

        let pending = PendingPublish { branch: "main".into(), draft_head: head(&env.repo), commit: head(&env.repo), drafts_folded: 1 };
        write_pending(&env.repo, &pending).unwrap();
        let held: SdResult<PushResult> = Err(SdError::LockHeld { owner: "bob".into(), expires_at: "later".into() });
        assert!(finish(&env.repo, &pending, held).is_err());
        assert!(read_pending(&env.repo).unwrap().is_some(), "transient failure keeps pending");
        assert!(finish(&env.repo, &pending, Err(SdError::WebDriftExists)).is_err());
        assert!(read_pending(&env.repo).unwrap().is_none(), "rejection clears pending");
    }
}
