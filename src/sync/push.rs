use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::Utc;
use futures_util::{stream, StreamExt};

use crate::core::merge::is_binary;
use crate::core::object::{ObjectId, Tree};
use crate::core::repo::{DriveEntryState, DriveState, HeadState, LocalRepo};
use crate::drive::client::DriveClient;
use crate::drive::types::{GdocMode, RepoMeta};
use crate::error::{SdError, SdResult};
use crate::sync::fetch_pull::repo_folder_id;
use crate::sync::gdoc::parse_pointer_bytes;
use crate::sync::lock::{force_unlock, inspect_lock, LockGuard};
use crate::sync::remote::{self, ts};
use crate::sync::web_drift::{classify_changes, scan_live_tree, tree_map, ScannedEntry};

const SYNC_CONCURRENCY: usize = 4;
const POINTER_SUFFIX: &str = ".gdoc.json";

#[derive(Debug, Clone)]
pub struct PushResult {
    pub branch: String,
    pub commit: ObjectId,
    pub pack_id: Option<String>,
    pub live_files_updated: usize,
    pub live_files_created: usize,
    pub live_files_moved: usize,
    pub live_files_trashed: usize,
}

enum Op {
    Update { id: String, bytes: Vec<u8>, mime: String },
    Create { parent: String, name: String, bytes: Vec<u8> },
    Move { id: String, new_name: Option<String>, add_parent: Option<String>, remove_parent: String },
    Trash { id: String },
}

async fn run_op(client: &dyn DriveClient, op: Op) -> SdResult<()> {
    match op {
        Op::Update { id, bytes, mime } => client.update_file_content(&id, &bytes, &mime).await.map(drop),
        Op::Create { parent, name, bytes } => {
            let mime = if is_binary(&bytes) { "application/octet-stream" } else { "text/plain" };
            client.create_file(&parent, &name, mime, &bytes).await.map(drop)
        }
        Op::Move { id, new_name, add_parent, remove_parent } => {
            let remove = add_parent.as_ref().map(|_| remove_parent.as_str());
            client
                .move_or_rename(&id, new_name.as_deref(), add_parent.as_deref(), remove)
                .await
                .map(drop)
        }
        Op::Trash { id } => client.trash_file(&id).await,
    }
}

/// Pushes the current branch. `resume` finishes an interrupted `main` push recorded in `lock.json`.
pub async fn push(repo: &LocalRepo, client: &dyn DriveClient, resume: bool) -> SdResult<PushResult> {
    if !resume {
        let HeadState::Branch(branch) = repo.head()? else {
            return Err(SdError::Other("cannot push a detached HEAD".into()));
        };
        let commit = repo
            .resolve_head_commit()?
            .ok_or_else(|| SdError::Other("nothing to push: branch has no commits".into()))?;
        return push_commit(repo, client, &branch, &commit).await;
    }
    let folder = repo_folder_id(repo)?;
    let sd = remote::find_sd_folder(client, &folder).await?;
    let meta = remote::read_repo_meta(client, &sd.id).await?;
    let now = Utc::now();
    let me = client.current_user().await?.email;
    let target = match inspect_lock(client, &sd.id, now).await? {
        Some((_, l, expired)) if !(!expired && l.owner != me) => l.in_progress_target_commit,
        _ => None,
    };
    let target = target.ok_or_else(|| SdError::Other("no interrupted push to resume".into()))?;
    force_unlock(client, &sd.id).await?;
    push_with_lock(repo, client, &folder, &sd.id, &meta, &meta.default_branch.clone(), &target, true).await
}

/// Pushes `commit` to remote `branch` (no resume): takes the lock, uploads the pack, updates refs.
pub async fn push_commit(repo: &LocalRepo, client: &dyn DriveClient, branch: &str, commit: &ObjectId) -> SdResult<PushResult> {
    let folder = repo_folder_id(repo)?;
    let sd = remote::find_sd_folder(client, &folder).await?;
    let meta = remote::read_repo_meta(client, &sd.id).await?;
    push_with_lock(repo, client, &folder, &sd.id, &meta, branch, commit, false).await
}

#[allow(clippy::too_many_arguments)]
async fn push_with_lock(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    folder: &str,
    sd: &str,
    meta: &RepoMeta,
    branch: &str,
    commit: &ObjectId,
    resume: bool,
) -> SdResult<PushResult> {
    if !repo.store().has_object(commit) {
        return Err(SdError::Other(format!("commit {commit} to push is not in the local store")));
    }
    let now = Utc::now();
    let mut guard = LockGuard::acquire(client, sd, "push", now).await?;
    let mut marker = false;
    let result = push_locked(repo, client, folder, sd, &meta.default_branch, meta.gdoc_mode, branch, commit, resume, &mut guard, &mut marker).await;
    match result {
        Ok(r) => {
            guard.release(client).await?;
            Ok(r)
        }
        Err(e) => {
            // Once the crash marker is written the lock must stay so `--resume` can find it.
            if !marker {
                let _ = guard.release(client).await;
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn push_locked(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    folder: &str,
    sd: &str,
    default_branch: &str,
    gdoc_mode: GdocMode,
    branch: &str,
    commit: &ObjectId,
    resuming: bool,
    guard: &mut LockGuard,
    marker: &mut bool,
) -> SdResult<PushResult> {
    let now = Utc::now();
    let mut refs = remote::read_refs(client, sd).await?;
    let is_default = branch == default_branch;

    let remote_head = refs.heads.get(branch).cloned();
    let remote_head_local = remote_head.as_ref().filter(|r| repo.store().has_object(r));
    if let Some(r) = &remote_head {
        if r != commit && (remote_head_local.is_none() || repo.find_lca(r, commit)?.as_ref() != Some(r)) {
            return Err(SdError::DivergedRemote);
        }
    }

    if is_default && !resuming {
        // Drive edits not yet pulled would be silently overwritten by the live-tree sync.
        let base = match &refs.live_tree_commit {
            Some(l) if repo.store().has_object(l) => Some(repo.load_tree_for_commit(Some(l))?),
            Some(_) => return Err(SdError::DivergedRemote),
            None => None,
        };
        let scan = scan_live_tree(client, folder, &repo.ignore_matcher()?, gdoc_mode).await?;
        let (a, m, d) = classify_changes(&scan.entries, &tree_map(base.as_ref()));
        if !(a.is_empty() && m.is_empty() && d.is_empty()) {
            return Err(SdError::WebDriftExists);
        }
    }

    let mut pack_id = None;
    let index = remote::read_pack_index(client, sd).await?;
    if !index.packs.iter().any(|p| p.commits.contains(commit)) {
        // Everything reachable from a remote-tracking head is already on Drive.
        let mut stop: HashSet<ObjectId> = remote_head_local.cloned().into_iter().collect();
        for (_, oid) in repo.remote_tracking_heads()? {
            if repo.store().has_object(&oid) {
                stop.insert(oid);
            }
        }
        let oids = repo.store().collect_reachable(std::slice::from_ref(commit), &stop)?;
        let bytes = repo.store().pack_objects(&oids)?;
        pack_id = Some(remote::upload_pack(client, sd, &bytes, vec![commit.clone()], now).await?);
    }

    let mut counts = (0, 0, 0, 0);
    if is_default {
        guard.set_in_progress_target(client, commit, now).await?;
        *marker = true;
        let tree = repo.load_tree_for_commit(Some(commit))?;
        counts = sync_live_tree(repo, client, folder, gdoc_mode, &tree).await?;
    }

    refs.heads.insert(branch.to_string(), commit.clone());
    if is_default {
        refs.live_tree_commit = Some(commit.clone());
    }
    refs.updated_at = ts(now);
    refs.updated_by = client.current_user().await?.email;
    remote::write_refs(client, sd, &refs).await?;
    repo.write_ref(&format!("refs/remotes/drive/{branch}"), commit)?;
    if is_default {
        save_drive_state(repo, client, folder, gdoc_mode, commit).await?;
    }

    Ok(PushResult {
        branch: branch.to_string(),
        commit: commit.clone(),
        pack_id,
        live_files_created: counts.0,
        live_files_updated: counts.1,
        live_files_moved: counts.2,
        live_files_trashed: counts.3,
    })
}

/// Makes the Drive live tree match `target`: in-place updates by fileId, moves/renames for
/// identical content, trash (never delete) for removals, and never writes bytes over native docs.
/// Idempotent, so it is also the body of `--resume`.
async fn sync_live_tree(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    folder: &str,
    gdoc_mode: GdocMode,
    target: &Tree,
) -> SdResult<(usize, usize, usize, usize)> {
    let scan = scan_live_tree(client, folder, &repo.ignore_matcher()?, gdoc_mode).await?;
    let pointer_mode = gdoc_mode == GdocMode::Pointer;
    let tmap = tree_map(Some(target));

    let mut deletes: Vec<&ScannedEntry> = scan.entries.values().filter(|e| !tmap.contains_key(e.path.as_str())).collect();
    let mut ops: Vec<Op> = Vec::new();
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut staged: Vec<(Op, Option<String>)> = Vec::new(); // (op, dir needing ensure)
    let (mut created, mut updated, mut moved) = (0, 0, 0);

    for (path, entry) in &tmap {
        let split = |p: &str| match p.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), p.to_string()),
        };
        match scan.entries.get(*path) {
            Some(cur) if cur.is_gdoc_pointer => {}
            Some(cur) => {
                if cur.expected_md5.as_ref() != Some(&entry.md5) {
                    let bytes = repo.store().read_blob(&entry.blob)?;
                    ops.push(Op::Update { id: cur.drive_file.id.clone(), bytes, mime: cur.drive_file.mime_type.clone() });
                    updated += 1;
                }
            }
            None => {
                let (dir, name) = split(path);
                let is_pointer = pointer_mode && path.ends_with(POINTER_SUFFIX);
                let src = if is_pointer {
                    let ptr = parse_pointer_bytes(&repo.store().read_blob(&entry.blob)?)?;
                    deletes.iter().position(|d| d.is_gdoc_pointer && d.drive_file.id == ptr.file_id)
                } else {
                    deletes.iter().position(|d| !d.is_gdoc_pointer && d.expected_md5.as_ref() == Some(&entry.md5))
                };
                match src {
                    Some(i) => {
                        let d = deletes.remove(i);
                        let new_name = if is_pointer { name.trim_end_matches(POINTER_SUFFIX).to_string() } else { name };
                        let old_parent = d.drive_file.parents.first().cloned().unwrap_or_default();
                        let op = Op::Move {
                            id: d.drive_file.id.clone(),
                            new_name: (new_name != d.drive_file.name).then_some(new_name),
                            add_parent: None,
                            remove_parent: old_parent,
                        };
                        dirs.insert(dir.clone());
                        staged.push((op, Some(dir)));
                        moved += 1;
                    }
                    // A pointer with no matching native doc cannot be created from JSON.
                    None if is_pointer => {}
                    None => {
                        let bytes = repo.store().read_blob(&entry.blob)?;
                        dirs.insert(dir.clone());
                        staged.push((Op::Create { parent: String::new(), name, bytes }, Some(dir)));
                        created += 1;
                    }
                }
            }
        }
    }

    let mut dir_ids = BTreeMap::new();
    for d in &dirs {
        dir_ids.insert(d.clone(), remote::ensure_dir(client, folder, d).await?);
    }
    for (op, dir) in staged {
        let pid = dir_ids[&dir.expect("staged ops carry a dir")].clone();
        ops.push(match op {
            Op::Create { name, bytes, .. } => Op::Create { parent: pid, name, bytes },
            Op::Move { id, new_name, remove_parent, .. } => {
                let add_parent = (pid != remove_parent).then_some(pid);
                Op::Move { id, new_name, add_parent, remove_parent }
            }
            other => other,
        });
    }
    let trashed = deletes.len();
    ops.extend(deletes.iter().map(|d| Op::Trash { id: d.drive_file.id.clone() }));

    // shortcut: no mid-sync heartbeat; the 5 min TTL covers typical pushes, add one for huge trees.
    let results: Vec<SdResult<()>> = stream::iter(ops)
        .map(|op| run_op(client, op))
        .buffer_unordered(SYNC_CONCURRENCY)
        .collect()
        .await;
    results.into_iter().collect::<SdResult<()>>()?;
    Ok((created, updated, moved, trashed))
}

async fn save_drive_state(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    folder: &str,
    gdoc_mode: GdocMode,
    commit: &ObjectId,
) -> SdResult<()> {
    let scan = scan_live_tree(client, folder, &repo.ignore_matcher()?, gdoc_mode).await?;
    let entries = scan
        .entries
        .into_iter()
        .map(|(path, e)| {
            let f = e.drive_file;
            let state = DriveEntryState {
                file_id: f.id,
                parent_id: f.parents.into_iter().next().unwrap_or_default(),
                md5: e.expected_md5,
                modified_time: f.modified_time,
                size: f.size,
                mime_type: f.mime_type,
                is_folder: false,
            };
            (path, state)
        })
        .collect();
    repo.save_drive_state(&DriveState { last_synced_commit: Some(commit.clone()), entries })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::drive::mock::MockDriveClient;
    use crate::drive::types::{DriveRole, RemoteLock};
    use crate::sync::fetch_pull::{fetch, pull, PullOutcome};
    use crate::sync::test_support::*;

    use super::*;

    const GDOC: &str = "application/vnd.google-apps.document";

    fn read(env: &Env, p: &str) -> String {
        std::fs::read_to_string(env.dir.path().join(p)).unwrap()
    }

    #[tokio::test] // Review Focus #3 & #5
    async fn push_main_updates_in_place_trashes_deletes_and_never_overwrites_native_gdocs() {
        let env = env().await;
        let doc = env.alice.simulate_web_upload(&env.folder, "Spec", GDOC, b"", user("bob")).unwrap();
        assert!(matches!(pull(&env.repo, &env.alice, false).await.unwrap().outcome, PullOutcome::FastForward(_)));
        assert!(env.dir.path().join("Spec.gdoc.json").is_file());

        commit_files(&env, &[("a.txt", "1"), ("b.txt", "2")], "add");
        let r1 = push(&env.repo, &env.alice, false).await.unwrap();
        assert_eq!(r1.live_files_created, 2);
        let a_id = child_id(&env.alice, &env.folder, "a.txt").await;
        let b_id = child_id(&env.alice, &env.folder, "b.txt").await;
        let doc_before = env.alice.get_file_meta(&doc.id).await.unwrap();

        commit_files(&env, &[("a.txt", "11")], "edit");
        env.repo.remove_paths(&[Path::new("b.txt")], false).unwrap();
        env.repo.commit("rm b", None).unwrap();
        let r2 = push(&env.repo, &env.alice, false).await.unwrap();
        assert_eq!((r2.live_files_updated, r2.live_files_trashed, r2.live_files_created), (1, 1, 0));
        assert_eq!(child_id(&env.alice, &env.folder, "a.txt").await, a_id, "fileId must be preserved");
        assert_eq!(env.alice.download_bytes(&a_id).await.unwrap(), b"11");
        assert!(env.alice.get_file_meta(&b_id).await.unwrap().trashed);
        assert_eq!(env.alice.get_file_meta(&doc.id).await.unwrap(), doc_before, "native doc untouched");

        env.repo.remove_paths(&[Path::new("Spec.gdoc.json")], false).unwrap();
        env.repo.commit("rm doc pointer", None).unwrap();
        assert_eq!(push(&env.repo, &env.alice, false).await.unwrap().live_files_trashed, 1);
        assert!(env.alice.get_file_meta(&doc.id).await.unwrap().trashed);
    }

    #[tokio::test]
    async fn pack_stops_at_every_remote_tracking_head() {
        let env = env().await;
        commit_files(&env, &[("a.txt", "1")], "a");
        push(&env.repo, &env.alice, false).await.unwrap();
        env.repo.checkout("side", true).unwrap();
        commit_files(&env, &[("s.txt", "1")], "s1");
        let s1 = env.repo.resolve_head_commit().unwrap().unwrap();
        commit_files(&env, &[("s.txt", "2")], "s2");
        let s2 = env.repo.resolve_head_commit().unwrap().unwrap();
        push(&env.repo, &env.alice, false).await.unwrap();
        env.repo.checkout("main", false).unwrap();
        crate::core::merge::merge_commit(&env.repo, &s2, false, None).unwrap();
        commit_files(&env, &[("m.txt", "1")], "m");
        let head = env.repo.resolve_head_commit().unwrap().unwrap();

        let r = push_commit(&env.repo, &env.alice, "main", &head).await.unwrap();
        let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
        let oids = pack_oids(&env.alice, &sd.id, r.pack_id.as_deref().unwrap()).await;
        assert!(oids.contains(&head));
        assert!(!oids.contains(&s1) && !oids.contains(&s2), "side history already on Drive");
    }

    #[tokio::test]
    async fn interrupted_push_recovery_via_resume() {
        let env = env().await;
        commit_files(&env, &[("a.txt", "1"), ("d/b.txt", "2"), ("c.txt", "3")], "add");
        env.alice.fail_after_n_writes(Some(env.alice.write_count() + 7));
        assert!(push(&env.repo, &env.alice, false).await.is_err());
        env.alice.fail_after_n_writes(None);

        expire_lock(&env).await;
        assert!(matches!(fetch(&env.repo, &env.alice).await, Err(SdError::InterruptedPush { .. })));
        assert!(matches!(push(&env.repo, &env.alice, false).await, Err(SdError::InterruptedPush { .. })));

        let head = env.repo.resolve_head_commit().unwrap().unwrap();
        let r = push(&env.repo, &env.alice, true).await.unwrap();
        assert_eq!(r.commit, head);
        let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
        assert!(inspect_lock(&env.alice, &sd.id, Utc::now()).await.unwrap().is_none());
        assert_eq!(remote::read_refs(&env.alice, &sd.id).await.unwrap().live_tree_commit, Some(head));
        let scan = scan_live_tree(&env.alice, &env.folder, &env.repo.ignore_matcher().unwrap(), GdocMode::Pointer).await.unwrap();
        assert_eq!(scan.entries.keys().cloned().collect::<Vec<_>>(), vec!["a.txt", "c.txt", "d/b.txt"]);
    }

    #[tokio::test]
    async fn pull_on_feature_branch_reconciles_remote_main_without_merging_main_into_feature() {
        let env = env().await;
        commit_files(&env, &[("README.md", "a\n")], "base");
        push(&env.repo, &env.alice, false).await.unwrap();
        let main_head = env.repo.read_ref("refs/heads/main").unwrap().unwrap();
        env.repo.checkout("feat/auth", true).unwrap();
        commit_files(&env, &[("auth.rs", "x")], "feat");
        push(&env.repo, &env.alice, false).await.unwrap();

        let readme = child_id(&env.alice, &env.folder, "README.md").await;
        env.alice.simulate_web_edit(&readme, b"web\n", user("carol")).unwrap();
        let res = pull(&env.repo, &env.alice, false).await.unwrap();

        let c_web = res.fetch.web_drift.clone().expect("web drift detected");
        assert_eq!(env.repo.read_ref("refs/remotes/drive/main").unwrap(), Some(c_web));
        assert_eq!(env.repo.read_ref("refs/heads/main").unwrap(), Some(main_head));
        assert!(matches!(res.outcome, PullOutcome::UpToDate));
        assert_eq!(read(&env, "README.md"), "a\n");
    }

    #[tokio::test]
    async fn viewer_pull_synthesizes_identical_web_commit_locally_without_drive_writes() {
        let env = env().await;
        commit_files(&env, &[("README.md", "a\n")], "base");
        push(&env.repo, &env.alice, false).await.unwrap();

        let bob_drive = env.alice.clone_as(user("bob"), DriveRole::Viewer);
        let bob = new_local(&env.folder);
        pull(&bob.0, &bob_drive, false).await.unwrap();

        let readme = child_id(&env.alice, &env.folder, "README.md").await;
        env.alice.simulate_web_edit(&readme, b"web\n", user("carol")).unwrap();

        let writes = env.alice.write_count();
        let vb = pull(&bob.0, &bob_drive, false).await.unwrap();
        assert_eq!(env.alice.write_count(), writes, "viewer must not write to Drive");
        assert!(!vb.fetch.wrote_web_commit_to_drive);
        assert!(matches!(vb.outcome, PullOutcome::FastForward(_)));
        assert_eq!(std::fs::read_to_string(bob.1.path().join("README.md")).unwrap(), "web\n");

        let ea = pull(&env.repo, &env.alice, false).await.unwrap();
        assert!(ea.fetch.wrote_web_commit_to_drive);
        assert_eq!(ea.fetch.web_drift, vb.fetch.web_drift);
    }

    #[allow(dead_code)]
    fn _types(_: MockDriveClient, _: RemoteLock) {}
}
