use std::collections::{HashSet, VecDeque};

use chrono::Utc;

use crate::core::merge::{merge_commit, MergeConflict, MergeOutcome};
use crate::core::object::ObjectId;
use crate::core::repo::{HeadState, LocalRepo};
use crate::drive::client::DriveClient;
use crate::drive::types::{DriveRole, RemoteLock, RemoteRefs, RepoMeta};
use crate::error::{SdError, SdResult};
use crate::sync::lock::{inspect_lock, LockGuard};
use crate::sync::progress;
use crate::sync::remote::{self, ts};
use crate::sync::web_drift::{
    classify_changes, detect_and_build_web_commit, scan_live_tree, tree_map, WebDriftReport,
};

#[derive(Debug, Clone)]
pub struct FetchResult {
    pub refs: RemoteRefs,
    pub fetched_packs: Vec<String>,
    pub web_drift: Option<ObjectId>,
    pub wrote_web_commit_to_drive: bool,
}

#[derive(Debug, Clone)]
pub struct RemoteStatusSummary {
    pub ahead_local: usize,
    pub behind_remote: usize,
    pub web_added: Vec<String>,
    pub web_modified: Vec<String>,
    pub web_deleted: Vec<String>,
    pub active_lock: Option<RemoteLock>,
}

#[derive(Debug, Clone)]
pub enum PullOutcome {
    UpToDate,
    FastForward(ObjectId),
    Merged(ObjectId),
    Conflicted(Vec<MergeConflict>),
}

#[derive(Debug, Clone)]
pub struct PullResult {
    pub fetch: FetchResult,
    pub outcome: PullOutcome,
}

pub(crate) fn repo_folder_id(repo: &LocalRepo) -> SdResult<String> {
    repo.load_config()?
        .repo_folder_id
        .ok_or_else(|| SdError::Other("repository is not linked to Google Drive; run `sd remote link`".into()))
}

fn ancestors(repo: &LocalRepo, start: &ObjectId) -> SdResult<HashSet<ObjectId>> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([start.clone()]);
    while let Some(oid) = queue.pop_front() {
        if !repo.store().has_object(&oid) || !seen.insert(oid.clone()) {
            continue;
        }
        queue.extend(repo.store().read_commit(&oid)?.parents);
    }
    Ok(seen)
}

/// Read-only comparison of local branch, remote refs, lock and live Drive tree (no blob downloads).
pub async fn remote_status(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<RemoteStatusSummary> {
    let folder = repo_folder_id(repo)?;
    progress::report("Scanning Google Drive...");
    let sd = remote::find_sd_folder(client, &folder).await?;
    let meta = remote::read_repo_meta(client, &sd.id).await?;
    let refs = remote::read_refs(client, &sd.id).await?;
    let now = Utc::now();
    let active_lock = inspect_lock(client, &sd.id, now)
        .await?
        .filter(|(_, l, expired)| !expired || l.in_progress_target_commit.is_some())
        .map(|(_, l, _)| l);

    let (mut ahead_local, mut behind_remote) = (0, 0);
    if let HeadState::Branch(branch) = repo.head()? {
        let local = repo.resolve_head_commit()?;
        let remote_head = refs.heads.get(&branch);
        let local_set = match &local {
            Some(l) => ancestors(repo, l)?,
            None => HashSet::new(),
        };
        let remote_set = match remote_head {
            Some(r) => ancestors(repo, r)?,
            None => HashSet::new(),
        };
        ahead_local = local_set.difference(&remote_set).count();
        behind_remote = remote_set.difference(&local_set).count();
        // shortcut: a remote head whose objects are not fetched yet counts as 1 behind; fetch for exact numbers.
        if let Some(r) = remote_head {
            if remote_set.is_empty() && local.as_ref() != Some(r) {
                behind_remote = 1;
            }
        }
    }

    let (mut web_added, mut web_modified, mut web_deleted) = (vec![], vec![], vec![]);
    let live_local = refs
        .live_tree_commit
        .as_ref()
        .is_none_or(|c| repo.store().has_object(c));
    if live_local {
        let base = match &refs.live_tree_commit {
            Some(c) => Some(repo.load_tree_for_commit(Some(c))?),
            None => None,
        };
        let scan = scan_live_tree(client, &folder, &repo.ignore_matcher()?, meta.gdoc_mode).await?;
        (web_added, web_modified, web_deleted) = classify_changes(&scan.entries, &tree_map(base.as_ref()));
    }
    Ok(RemoteStatusSummary {
        ahead_local,
        behind_remote,
        web_added,
        web_modified,
        web_deleted,
        active_lock,
    })
}

/// Checks for an interrupted push lock, downloads missing packs, and updates `refs/remotes/drive/*`.
pub(crate) async fn fetch_packs_and_refs(
    repo: &LocalRepo,
    client: &dyn DriveClient,
) -> SdResult<(String, RepoMeta, RemoteRefs, Vec<String>)> {
    let folder = repo_folder_id(repo)?;
    progress::report("Checking remote history...");
    let sd = remote::find_sd_folder(client, &folder).await?;
    let now = Utc::now();
    if let Some((_, lock, true)) = inspect_lock(client, &sd.id, now).await? {
        if let Some(target) = &lock.in_progress_target_commit {
            return Err(SdError::InterruptedPush {
                owner: lock.owner,
                target_commit: target.to_string(),
                expires_at: lock.expires_at,
            });
        }
    }

    let meta = remote::read_repo_meta(client, &sd.id).await?;
    let refs = remote::read_refs(client, &sd.id).await?;

    let mut fetched_packs = Vec::new();
    let index = remote::read_pack_index(client, &sd.id).await?;
    let missing = index
        .packs
        .iter()
        .filter(|p| !p.commits.iter().all(|c| repo.store().has_object(c)))
        .count();
    if missing > 0 {
        progress::report(&format!("Downloading {missing} pack(s)..."));
    }
    for pack in index.packs {
        if pack.commits.iter().all(|c| repo.store().has_object(c)) {
            continue;
        }
        repo.store().unpack_archive(&client.download_bytes(&pack.file_id).await?)?;
        fetched_packs.push(pack.pack_id);
    }
    for (name, oid) in &refs.heads {
        if repo.store().has_object(oid) {
            repo.write_ref(&format!("refs/remotes/drive/{name}"), oid)?;
        }
    }

    Ok((sd.id, meta, refs, fetched_packs))
}

/// Downloads new packs, updates `refs/remotes/drive/*`, and reconciles Drive Web edits of the
/// default branch into a deterministic `C_web` (written back to Drive when the user is an Editor).
pub async fn fetch(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<FetchResult> {
    let folder = repo_folder_id(repo)?;
    let (sd_id, meta, mut refs, fetched_packs) = fetch_packs_and_refs(repo, client).await?;

    let live = refs.live_tree_commit.clone();
    let base_tree = match &live {
        Some(c) if repo.store().has_object(c) => Some(repo.load_tree_for_commit(Some(c))?),
        Some(c) => return Err(SdError::Other(format!("live_tree_commit {c} is missing from remote packs"))),
        None => None,
    };
    progress::report("Scanning Google Drive...");
    let report = detect_and_build_web_commit(
        client,
        &folder,
        live.as_ref(),
        base_tree.as_ref(),
        &refs.updated_at,
        &repo.ignore_matcher()?,
        meta.gdoc_mode,
    )
    .await?;

    let mut web_drift = None;
    let mut wrote = false;
    if let Some(report) = report {
        let store = repo.store();
        for (oid, bytes) in &report.downloaded_blobs {
            if &store.write_blob(bytes)?.oid != oid {
                return Err(SdError::Other("blob hash mismatch while storing web drift".into()));
            }
        }
        store.write_tree(&report.new_tree)?;
        let id = store.write_commit(&report.web_commit)?;
        repo.write_ref(&format!("refs/remotes/drive/{}", meta.default_branch), &id)?;
        web_drift = Some(id.clone());

        if client.get_role(&folder).await? == DriveRole::Editor {
            wrote = write_back(repo, client, &sd_id, &meta.default_branch, &report, live.as_ref(), &mut refs).await?;
        }
        if !wrote {
            refs.heads.insert(meta.default_branch.clone(), id.clone());
            refs.live_tree_commit = Some(id);
        }
    }
    Ok(FetchResult {
        refs,
        fetched_packs,
        web_drift,
        wrote_web_commit_to_drive: wrote,
    })
}

/// Publishes `C_web` to `.sd/` under the cooperative lock. Returns `false` if skipped (lock busy).
async fn write_back(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    sd: &str,
    default_branch: &str,
    report: &WebDriftReport,
    live: Option<&ObjectId>,
    refs: &mut RemoteRefs,
) -> SdResult<bool> {
    let now = Utc::now();
    let guard = match LockGuard::acquire(client, sd, "pull", now).await {
        Ok(g) => g,
        Err(SdError::LockHeld { .. }) => return Ok(false),
        Err(e) => return Err(e),
    };
    let result = async {
        let current = remote::read_refs(client, sd).await?;
        if current.live_tree_commit.as_ref() == Some(&report.web_commit_id) {
            *refs = current;
            return Ok(false);
        }
        if current.live_tree_commit.as_ref() != live {
            return Err(SdError::Other("remote changed during pull; run `sd pull` again".into()));
        }
        let stop: HashSet<ObjectId> = live.cloned().into_iter().collect();
        let oids = repo.store().collect_reachable(std::slice::from_ref(&report.web_commit_id), &stop)?;
        let pack = repo.store().pack_objects(&oids)?;
        remote::upload_pack(client, sd, &pack, vec![report.web_commit_id.clone()], now).await?;
        let mut next = current;
        next.heads.insert(default_branch.to_string(), report.web_commit_id.clone());
        next.live_tree_commit = Some(report.web_commit_id.clone());
        next.updated_at = ts(now);
        next.updated_by = client.current_user().await?.email;
        remote::write_refs(client, sd, &next).await?;
        *refs = next;
        Ok(true)
    }
    .await;
    let released = guard.release(client).await;
    let wrote = result?;
    released?;
    Ok(wrote)
}

/// `fetch`, then merge `refs/remotes/drive/<current branch>` into the current branch.
pub async fn pull(repo: &LocalRepo, client: &dyn DriveClient, allow_unrelated: bool) -> SdResult<PullResult> {
    let HeadState::Branch(branch) = repo.head()? else {
        return Err(SdError::Other("cannot pull on a detached HEAD; check out a branch first".into()));
    };
    let fetch = fetch(repo, client).await?;
    let before = repo.resolve_head_commit()?;
    let outcome = match repo.read_ref(&format!("refs/remotes/drive/{branch}"))? {
        None => PullOutcome::UpToDate,
        Some(target) => match merge_commit(repo, &target, allow_unrelated, None)? {
            MergeOutcome::FastForward(oid) if Some(&oid) == before.as_ref() => PullOutcome::UpToDate,
            MergeOutcome::FastForward(oid) => PullOutcome::FastForward(oid),
            MergeOutcome::Clean(oid) => PullOutcome::Merged(oid),
            MergeOutcome::Conflicted(c) => PullOutcome::Conflicted(c),
        },
    };
    Ok(PullResult { fetch, outcome })
}
