use std::path::Path;

use chrono::Utc;
use futures_util::{stream, StreamExt};

use crate::core::merge::merge_commit;
use crate::core::repo::LocalRepo;
use crate::drive::client::DriveClient;
use crate::drive::types::{DriveRole, GdocMode};
use crate::error::{SdError, SdResult};
use crate::sync::fetch_pull::{fetch, pull, repo_folder_id};
use crate::sync::lock::{force_unlock, inspect_lock, LockGuard};
use crate::sync::progress;
use crate::sync::push::push;
use crate::sync::remote;
use crate::sync::web_drift::scan_live_tree;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveTarget {
    FolderId(String),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRepoSummary {
    pub name: String,
    pub folder_id: String,
    pub repo_id: String,
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub issues: Vec<String>,
    pub notes: Vec<String>,
}

/// Drive folder URLs and bare Drive-ID-shaped strings become `FolderId`; anything else is a repo name.
pub fn parse_drive_target(input: &str) -> DriveTarget {
    let input = input.trim();
    if input.contains("drive.google.com") {
        let after = input.split_once("/folders/").map(|(_, r)| r).or_else(|| {
            input.split_once("id=").map(|(_, r)| r)
        });
        if let Some(rest) = after {
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !id.is_empty() {
                return DriveTarget::FolderId(id);
            }
        }
    }
    let id_shaped = input.len() >= 25 && input.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if id_shaped {
        DriveTarget::FolderId(input.to_string())
    } else {
        DriveTarget::Name(input.to_string())
    }
}

/// Lists folders in My Drive and Shared with me that contain `.sd/repo.json`.
pub async fn list_remote_repos(client: &dyn DriveClient) -> SdResult<Vec<RemoteRepoSummary>> {
    progress::report("Scanning Drive folders...");
    // Real Drive lists the My Drive root by its own id in `parents`, never the "root" alias.
    let root_id = client.get_file_meta("root").await?.id;
    let folders = client.list_root_and_shared_folders().await?;
    let results: Vec<Option<RemoteRepoSummary>> = stream::iter(folders)
        .map(|f| {
            let root_id = &root_id;
            async move {
                let sd = remote::find_sd_folder(client, &f.id).await.ok()?;
                let meta = remote::read_repo_meta(client, &sd.id).await.ok()?;
                Some(RemoteRepoSummary {
                    shared: !f.parents.iter().any(|p| p == "root" || p == root_id),
                    name: f.name,
                    folder_id: f.id,
                    repo_id: meta.repo_id,
                })
            }
        })
        .buffer_unordered(5)
        .collect()
        .await;
    let mut repos: Vec<RemoteRepoSummary> = results.into_iter().flatten().collect();
    repos.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.folder_id.cmp(&b.folder_id)));
    Ok(repos)
}

/// `any_folder` lets `link` also resolve plain (not yet initialized) folders by name.
async fn resolve_target(client: &dyn DriveClient, target: &str, any_folder: bool) -> SdResult<String> {
    match parse_drive_target(target) {
        DriveTarget::FolderId(id) => Ok(id),
        DriveTarget::Name(name) => {
            let mut hits: Vec<RemoteRepoSummary> = list_remote_repos(client)
                .await?
                .into_iter()
                .filter(|r| r.name == name || r.folder_id == name)
                .collect();
            match hits.len() {
                1 => Ok(hits.remove(0).folder_id),
                0 => {
                    let mut plain: Vec<_> = if any_folder {
                        client.list_root_and_shared_folders().await?.into_iter().filter(|f| f.name == name).collect()
                    } else {
                        Vec::new()
                    };
                    match plain.len() {
                        1 => Ok(plain.remove(0).id),
                        0 => match client.get_file_meta(&name).await {
                            Ok(f) => Ok(f.id),
                            Err(_) => Err(SdError::Other(format!("no SourceDriver repository named '{name}' found"))),
                        },
                        _ => Err(SdError::DuplicateDriveFiles { path: name, file_ids: plain.into_iter().map(|f| f.id).collect() }),
                    }
                }
                _ => Err(SdError::DuplicateDriveFiles {
                    path: name,
                    file_ids: hits.into_iter().map(|r| r.folder_id).collect(),
                }),
            }
        }
    }
}

fn link_config(repo: &LocalRepo, folder: &str, repo_id: &str) -> SdResult<()> {
    let mut cfg = repo.load_config()?;
    cfg.repo_folder_id = Some(folder.to_string());
    cfg.repo_id = Some(repo_id.to_string());
    repo.save_config(&cfg)
}

/// Creates a new Drive folder under My Drive with an initialized `.sd/` and links `repo` to it.
pub async fn init_remote(repo: &LocalRepo, client: &dyn DriveClient, folder_name: &str) -> SdResult<String> {
    if !client.find_children("root", Some(folder_name)).await?.is_empty() {
        return Err(SdError::Other(format!("'{folder_name}' already exists in My Drive; use `sd remote link`")));
    }
    let folder = client.create_folder("root", folder_name).await?;
    let repo_id = uuid::Uuid::new_v4().to_string();
    let branch = repo.load_config()?.default_branch;
    remote::init_layout(client, &folder.id, &repo_id, &branch, GdocMode::Pointer, Utc::now()).await?;
    link_config(repo, &folder.id, &repo_id)?;
    Ok(folder.id)
}

/// Links `repo` to an existing Drive folder. A folder without `.sd/` is initialized and any
/// files already in it are ingested as a baseline `drive-web` commit (nothing is deleted).
pub async fn link_remote(repo: &LocalRepo, client: &dyn DriveClient, target: &str) -> SdResult<String> {
    let folder = resolve_target(client, target, true).await?;
    if let Ok(sd) = remote::find_sd_folder(client, &folder).await {
        let meta = remote::read_repo_meta(client, &sd.id).await?;
        link_config(repo, &folder, &meta.repo_id)?;
        return Ok(folder);
    }
    let repo_id = uuid::Uuid::new_v4().to_string();
    let branch = repo.load_config()?.default_branch;
    remote::init_layout(client, &folder, &repo_id, &branch, GdocMode::Pointer, Utc::now()).await?;
    link_config(repo, &folder, &repo_id)?;
    fetch(repo, client).await?; // ingests existing files as the baseline commit
    if repo.resolve_head_commit()?.is_none() {
        if let Some(base) = repo.read_ref(&format!("refs/remotes/drive/{branch}"))? {
            merge_commit(repo, &base, false, None)?;
        }
    }
    Ok(folder)
}

/// Creates `dest_dir`, initializes a repo there and pulls the remote history and working tree.
pub async fn clone_repo(client: &dyn DriveClient, target: &str, dest_dir: &Path) -> SdResult<LocalRepo> {
    if dest_dir.exists() && std::fs::read_dir(dest_dir)?.next().is_some() {
        return Err(SdError::Other(format!("destination '{}' is not empty", dest_dir.display())));
    }
    progress::report("Resolving repository...");
    let folder = resolve_target(client, target, false).await?;
    let sd = remote::find_sd_folder(client, &folder).await?;
    let meta = remote::read_repo_meta(client, &sd.id).await?;
    std::fs::create_dir_all(dest_dir)?;
    let author_fallback = client
        .current_user()
        .await
        .ok()
        .map(|u| (Some(u.display_name), Some(u.email)));
    let repo = LocalRepo::init_with_author(dest_dir, &meta.default_branch, author_fallback)?;
    link_config(&repo, &folder, &meta.repo_id)?;
    progress::report("Pulling repository...");
    pull(&repo, client, false).await?;
    Ok(repo)
}

/// Reads the remote `gdoc_mode` from `.sd/repo.json`.
pub async fn get_remote_gdoc_mode(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<GdocMode> {
    let folder = repo_folder_id(repo)?;
    let sd = remote::find_sd_folder(client, &folder).await?;
    Ok(remote::read_repo_meta(client, &sd.id).await?.gdoc_mode)
}

/// Updates the remote `gdoc_mode` in `.sd/repo.json` (Editor-only, under the cooperative lock).
pub async fn set_remote_gdoc_mode(
    repo: &LocalRepo,
    client: &dyn DriveClient,
    mode: GdocMode,
) -> SdResult<()> {
    let folder = repo_folder_id(repo)?;
    if client.get_role(&folder).await? != DriveRole::Editor {
        return Err(SdError::PermissionDenied("only Drive editors can change gdoc_mode".into()));
    }
    let sd = remote::find_sd_folder(client, &folder).await?;
    let guard = LockGuard::acquire(client, &sd.id, "config", Utc::now()).await?;
    let res = async {
        let mut meta = remote::read_repo_meta(client, &sd.id).await?;
        meta.gdoc_mode = mode;
        remote::write_repo_meta(client, &sd.id, &meta).await
    }
    .await;
    let rel = guard.release(client).await;
    res?;
    rel
}

/// Removes `lock.json`; without `force` only a plain expired lock may be removed.
pub async fn unlock_remote(repo: &LocalRepo, client: &dyn DriveClient, force: bool) -> SdResult<usize> {
    let sd = remote::find_sd_folder(client, &repo_folder_id(repo)?).await?;
    if !force {
        match inspect_lock(client, &sd.id, Utc::now()).await? {
            None => return Ok(0),
            Some((_, l, false)) => return Err(SdError::LockHeld { owner: l.owner, expires_at: l.expires_at }),
            Some((_, l, true)) => {
                if let Some(t) = l.in_progress_target_commit {
                    return Err(SdError::InterruptedPush {
                        owner: l.owner,
                        target_commit: t.to_string(),
                        expires_at: l.expires_at,
                    });
                }
            }
        }
    }
    force_unlock(client, &sd.id).await
}

fn check_local(repo: &LocalRepo, issues: &mut Vec<String>) -> SdResult<()> {
    let store = repo.store();
    let mut seen = std::collections::HashSet::new();
    let mut queue: Vec<_> = repo.list_branches()?.into_iter().map(|b| b.1).collect();
    while let Some(oid) = queue.pop() {
        if !seen.insert(oid.clone()) {
            continue;
        }
        let commit = match store.read_commit(&oid) {
            Ok(c) => c,
            Err(e) => {
                issues.push(format!("commit {oid} unreadable: {e}"));
                continue;
            }
        };
        queue.extend(commit.parents);
        match store.read_tree(&commit.tree) {
            Ok(t) => {
                for e in t.entries {
                    if let Err(err) = store.read_blob(&e.blob) {
                        issues.push(format!("blob {} for '{}' in commit {oid} unreadable: {err}", e.blob, e.path));
                    }
                }
            }
            Err(e) => issues.push(format!("tree {} of commit {oid} unreadable: {e}", commit.tree)),
        }
    }
    Ok(())
}

/// Checks local object integrity and, when a client is given, Drive duplicates and interrupted pushes.
pub async fn run_doctor(repo: &LocalRepo, client: Option<&dyn DriveClient>, recover: bool) -> SdResult<DoctorReport> {
    let mut issues = Vec::new();
    let mut notes = Vec::new();
    check_local(repo, &mut issues)?;
    for name in ["index.json", "drive_state.json"] {
        let path = repo.sd_dir().join(name);
        if path.is_file() {
            if recover {
                std::fs::remove_file(&path)?;
                notes.push(format!("removed stale .sd/{name}"));
            } else {
                notes.push(format!("stale .sd/{name} present; `sd doctor --recover` removes it"));
            }
        }
    }

    if let Some(client) = client {
        progress::report("Scanning Google Drive...");
        let folder = repo_folder_id(repo)?;
        let sd = remote::find_sd_folder(client, &folder).await?;
        let meta = remote::read_repo_meta(client, &sd.id).await?;
        if let Err(e) = scan_live_tree(client, &folder, &repo.ignore_matcher()?, meta.gdoc_mode).await {
            issues.push(format!("Drive live tree problem: {e}"));
        }
        if let Some(p) = crate::sync::publish::read_pending(repo)? {
            if recover {
                match crate::sync::publish::publish_resume(repo, client).await {
                    Ok(_) => notes.push(format!("recovered interrupted publish of {} on '{}'", p.commit, p.branch)),
                    Err(e) => issues.push(format!("could not resume interrupted publish of {} on '{}': {e}", p.commit, p.branch)),
                }
            } else {
                issues.push(format!("interrupted publish of {} on '{}'; run `sd publish --resume`", p.commit, p.branch));
            }
        }
        if let Some((_, lock, expired)) = inspect_lock(client, &sd.id, Utc::now()).await? {
            match (&lock.in_progress_target_commit, expired) {
                (Some(t), true) if recover => {
                    push(repo, client, true).await?;
                    notes.push(format!("recovered interrupted push of {t} by '{}'", lock.owner));
                }
                (Some(t), true) => issues.push(format!(
                    "interrupted push by '{}' targeting {t}; run `sd doctor --recover` or `sd publish --resume`",
                    lock.owner
                )),
                (_, false) => notes.push(format!("lock held by '{}' until {}", lock.owner, lock.expires_at)),
                (None, true) => notes.push("stale expired lock present; `sd unlock` removes it".into()),
            }
        }
    } else {
        notes.push("remote checks skipped (offline)".into());
    }
    Ok(DoctorReport { ok: issues.is_empty(), issues, notes })
}

#[cfg(test)]
mod tests {
    use crate::drive::types::DriveRole;
    use crate::sync::push::push;
    use crate::sync::test_support::*;

    use super::*;

    fn bare_local() -> (LocalRepo, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (LocalRepo::init(dir.path(), "main").unwrap(), dir)
    }

    #[tokio::test]
    async fn list_repos_finds_root_and_shared_repos_and_clone_works_by_url_id_or_name() {
        assert_eq!(
            parse_drive_target("https://drive.google.com/drive/folders/abc123?usp=sharing"),
            DriveTarget::FolderId("abc123".into())
        );
        assert_eq!(parse_drive_target("proj"), DriveTarget::Name("proj".into()));

        let env = env().await;
        commit_files(&env, &[("a.txt", "1"), ("d/b.txt", "2")], "init");
        crate::sync::push::push(&env.repo, &env.alice, false).await.unwrap();

        let other = env.alice.create_folder("root", "other").await.unwrap();
        env.alice.create_folder("root", "plain").await.unwrap();
        let shared = env.alice.create_folder(&other.id, "shared").await.unwrap();
        remote::init_layout(&env.alice, &shared.id, "repo-2", "main", GdocMode::Pointer, Utc::now()).await.unwrap();
        env.alice.share_folder_with(&shared.id, "bob@x.com").unwrap();
        let bob = env.alice.clone_as(user("bob"), DriveRole::Editor);

        let mut repos = list_remote_repos(&bob).await.unwrap();
        repos.sort_by(|a, b| a.name.cmp(&b.name));
        let view: Vec<_> = repos.iter().map(|r| (r.name.as_str(), r.shared)).collect();
        assert_eq!(view, vec![("proj", false), ("shared", true)]);

        let head = env.repo.resolve_head_commit().unwrap();
        for target in ["proj".to_string(), env.folder.clone(), format!("https://drive.google.com/drive/folders/{}?usp=sharing", env.folder)] {
            let dest = tempfile::tempdir().unwrap();
            let cloned = clone_repo(&bob, &target, &dest.path().join("c")).await.unwrap();
            assert_eq!(std::fs::read_to_string(dest.path().join("c/d/b.txt")).unwrap(), "2");
            assert_eq!(cloned.resolve_head_commit().unwrap(), head);
            assert_eq!(cloned.log(10).unwrap().len(), env.repo.log(10).unwrap().len());
            let cfg = cloned.load_config().unwrap();
            if std::env::var("SD_AUTHOR_NAME").ok().filter(|s| !s.trim().is_empty()).is_none()
                && std::env::var("GIT_AUTHOR_NAME").ok().filter(|s| !s.trim().is_empty()).is_none()
            {
                assert_eq!(cfg.author_name, "bob");
            }
            if std::env::var("SD_AUTHOR_EMAIL").ok().filter(|s| !s.trim().is_empty()).is_none()
                && std::env::var("GIT_AUTHOR_EMAIL").ok().filter(|s| !s.trim().is_empty()).is_none()
            {
                assert_eq!(cfg.author_email, "bob@x.com");
            }
        }
    }

    #[tokio::test]
    async fn link_remote_handles_empty_existing_sd_and_non_empty_drive_folder_safely() {
        let alice = crate::drive::mock::MockDriveClient::new(user("alice"));

        // 1: empty folder gets .sd/repo.json + refs.json
        let e = alice.create_folder("root", "e").await.unwrap();
        let (r1, _d1) = bare_local();
        link_remote(&r1, &alice, "e").await.unwrap();
        let sd = remote::find_sd_folder(&alice, &e.id).await.unwrap();
        assert_eq!(alice.find_children(&sd.id, Some("repo.json")).await.unwrap().len(), 1);
        assert_eq!(alice.find_children(&sd.id, Some("refs.json")).await.unwrap().len(), 1);
        assert!(r1.resolve_head_commit().unwrap().is_none());

        // 2: existing .sd is linked, not overwritten
        let x = alice.create_folder("root", "ex").await.unwrap();
        remote::init_layout(&alice, &x.id, "R9", "main", GdocMode::Pointer, Utc::now()).await.unwrap();
        let sdx = remote::find_sd_folder(&alice, &x.id).await.unwrap();
        let before = remote::read_refs(&alice, &sdx.id).await.unwrap();
        let (r2, _d2) = bare_local();
        link_remote(&r2, &alice, "ex").await.unwrap();
        assert_eq!(r2.load_config().unwrap().repo_id.as_deref(), Some("R9"));
        assert_eq!(remote::read_refs(&alice, &sdx.id).await.unwrap(), before);

        // 3: non-empty folder -> baseline drive-web commit; Drive files untouched
        let n = alice.create_folder("root", "n").await.unwrap();
        let note = alice.create_file(&n.id, "notes.txt", "text/plain", b"hi").await.unwrap();
        let (r3, d3) = bare_local();
        link_remote(&r3, &alice, "n").await.unwrap();
        assert_eq!(std::fs::read_to_string(d3.path().join("notes.txt")).unwrap(), "hi");
        assert!(!alice.get_file_meta(&note.id).await.unwrap().trashed);
        let log = r3.log(5).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].1.source, crate::core::object::CommitSource::DriveWeb);

        // 3b: local repo with its own commits stays unrelated until --allow-unrelated
        let n2 = alice.create_folder("root", "n2").await.unwrap();
        alice.create_file(&n2.id, "web.txt", "text/plain", b"w").await.unwrap();
        let (local, dl) = bare_local();
        std::fs::write(dl.path().join("mine.txt"), "m").unwrap();
        let mine = local.commit_all("mine").unwrap();
        link_remote(&local, &alice, "n2").await.unwrap();
        assert_eq!(local.resolve_head_commit().unwrap(), Some(mine));
        assert!(matches!(pull(&local, &alice, false).await, Err(SdError::UnrelatedHistories)));
        pull(&local, &alice, true).await.unwrap();
        assert!(dl.path().join("web.txt").is_file() && dl.path().join("mine.txt").is_file());
    }

    #[tokio::test]
    async fn unlock_and_doctor_report_interrupted_push_and_recover() {
        let env = env().await;
        commit_files(&env, &[("a.txt", "1"), ("b.txt", "2")], "init");
        env.alice.fail_after_n_writes(Some(env.alice.write_count() + 6));
        assert!(push(&env.repo, &env.alice, false).await.is_err());
        env.alice.fail_after_n_writes(None);
        assert!(matches!(unlock_remote(&env.repo, &env.alice, false).await, Err(SdError::LockHeld { .. })));
        expire_lock(&env).await;
        assert!(matches!(unlock_remote(&env.repo, &env.alice, false).await, Err(SdError::InterruptedPush { .. })));

        let rep = run_doctor(&env.repo, Some(&env.alice), false).await.unwrap();
        assert!(!rep.ok && rep.issues[0].contains("interrupted push"));
        let rep = run_doctor(&env.repo, Some(&env.alice), true).await.unwrap();
        assert!(rep.ok, "{rep:?}");
        assert_eq!(unlock_remote(&env.repo, &env.alice, false).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn doctor_reports_and_recovers_interrupted_publish() {
        let env = env().await;
        commit_files(&env, &[("a.txt", "0")], "base");
        push(&env.repo, &env.alice, false).await.unwrap();
        commit_files(&env, &[("a.txt", "1")], "d1");
        env.alice.fail_after_n_writes(Some(env.alice.write_count() + 4));
        assert!(crate::sync::publish::publish(&env.repo, &env.alice, "P", None).await.is_err());
        env.alice.fail_after_n_writes(None);

        let report = run_doctor(&env.repo, Some(&env.alice), false).await.unwrap();
        assert!(report.issues.iter().any(|i| i.contains("sd publish --resume")), "{report:?}");
        let report = run_doctor(&env.repo, Some(&env.alice), true).await.unwrap();
        assert!(report.notes.iter().any(|n| n.contains("recovered interrupted publish")), "{report:?}");
        assert!(crate::sync::publish::read_pending(&env.repo).unwrap().is_none());
    }

    #[tokio::test]
    async fn doctor_recover_reports_failed_publish_resume_instead_of_aborting() {
        let env = env().await;
        commit_files(&env, &[("a.txt", "0")], "base");
        let h = env.repo.resolve_head_commit().unwrap().unwrap();
        let bogus = crate::core::object::ObjectId::parse(&"0".repeat(64)).unwrap();
        let pending = crate::sync::publish::PendingPublish { branch: "main".into(), draft_head: h, commit: bogus, drafts_folded: 1 };
        std::fs::write(env.repo.sd_dir().join("PUBLISH_PENDING"), serde_json::to_vec(&pending).unwrap()).unwrap();
        let report = run_doctor(&env.repo, Some(&env.alice), true).await.unwrap();
        assert!(!report.ok);
        assert!(report.issues.iter().any(|i| i.contains("publish")), "{report:?}");
    }

    #[tokio::test]
    async fn doctor_notes_and_recovers_stale_local_files() {
        let (repo, _dir) = bare_local();
        let index_path = repo.sd_dir().join("index.json");
        let drive_state_path = repo.sd_dir().join("drive_state.json");
        std::fs::write(&index_path, "{}").unwrap();
        std::fs::write(&drive_state_path, "{}").unwrap();

        let report = run_doctor(&repo, None, false).await.unwrap();
        assert!(report.ok, "{report:?}");
        assert!(report.issues.is_empty(), "{report:?}");
        assert!(report.notes.iter().any(|n| n.contains("index.json")), "{report:?}");
        assert!(report.notes.iter().any(|n| n.contains("drive_state.json")), "{report:?}");
        assert!(index_path.is_file() && drive_state_path.is_file());

        let report = run_doctor(&repo, None, true).await.unwrap();
        assert!(report.ok, "{report:?}");
        assert!(report.notes.iter().any(|n| n.contains("index.json")), "{report:?}");
        assert!(report.notes.iter().any(|n| n.contains("drive_state.json")), "{report:?}");
        assert!(!index_path.exists() && !drive_state_path.exists());
    }

    #[tokio::test]
    async fn set_and_get_remote_gdoc_mode_enforces_editor_role() {
        let env = env().await;
        assert_eq!(get_remote_gdoc_mode(&env.repo, &env.alice).await.unwrap(), GdocMode::Pointer);

        set_remote_gdoc_mode(&env.repo, &env.alice, GdocMode::Ignore).await.unwrap();
        assert_eq!(get_remote_gdoc_mode(&env.repo, &env.alice).await.unwrap(), GdocMode::Ignore);

        let viewer = env.alice.clone_as(user("bob"), DriveRole::Viewer);
        assert!(matches!(
            set_remote_gdoc_mode(&env.repo, &viewer, GdocMode::Pointer).await,
            Err(SdError::PermissionDenied(_))
        ));
        assert_eq!(get_remote_gdoc_mode(&env.repo, &env.alice).await.unwrap(), GdocMode::Ignore);
    }
}
