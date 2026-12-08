//! Shared fixtures for sync tests: a mock Drive repo folder plus a linked local repo.
use chrono::Utc;
use tempfile::TempDir;

use crate::core::repo::LocalRepo;
use crate::drive::client::DriveClient;
use crate::drive::mock::MockDriveClient;
use crate::drive::types::{DriveUser, GdocMode, RemoteLock};
use crate::sync::remote;

pub struct Env {
    pub dir: TempDir,
    pub repo: LocalRepo,
    pub alice: MockDriveClient,
    pub folder: String,
}

pub fn user(n: &str) -> DriveUser {
    DriveUser { display_name: n.into(), email: format!("{n}@x.com") }
}

pub fn new_local(folder: &str) -> (LocalRepo, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let repo = LocalRepo::init(dir.path(), "main").unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.repo_folder_id = Some(folder.to_string());
    repo.save_config(&cfg).unwrap();
    (repo, dir)
}

pub async fn env() -> Env {
    let alice = MockDriveClient::new(user("alice"));
    let folder = alice.create_folder("root", "proj").await.unwrap().id;
    remote::init_layout(&alice, &folder, "repo-1", "main", GdocMode::Pointer, Utc::now()).await.unwrap();
    let (repo, dir) = new_local(&folder);
    Env { dir, repo, alice, folder }
}

pub fn commit_files(env: &Env, files: &[(&str, &str)], msg: &str) {
    for (p, c) in files {
        let path = env.dir.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    }
    env.repo.stage_paths(&[std::path::Path::new(".")]).unwrap();
    env.repo.commit(msg, None).unwrap();
}

pub async fn child_id(c: &MockDriveClient, parent: &str, name: &str) -> String {
    c.find_children(parent, Some(name)).await.unwrap().remove(0).id
}

/// Pushes `lock.json` expiry into the past, as if the pushing process died 10 minutes ago.
pub async fn expire_lock(env: &Env) {
    let sd = remote::find_sd_folder(&env.alice, &env.folder).await.unwrap();
    let f = env.alice.find_children(&sd.id, Some("lock.json")).await.unwrap().remove(0);
    let mut lock: RemoteLock = serde_json::from_slice(&env.alice.download_bytes(&f.id).await.unwrap()).unwrap();
    lock.expires_at = remote::ts(Utc::now() - chrono::Duration::seconds(600));
    env.alice.update_file_content(&f.id, &serde_json::to_vec(&lock).unwrap(), "application/json").await.unwrap();
}

/// Object ids contained in the uploaded pack `pack_id`.
pub async fn pack_oids(c: &MockDriveClient, sd_folder_id: &str, pack_id: &str) -> Vec<crate::core::object::ObjectId> {
    let index = remote::read_pack_index(c, sd_folder_id).await.unwrap();
    let entry = index.packs.iter().find(|p| p.pack_id == pack_id).expect("pack in index");
    let bytes = c.download_bytes(&entry.file_id).await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let store = crate::core::store::ObjectStore::new(scratch.path());
    store.init_dirs().unwrap();
    store.unpack_archive(&bytes).unwrap()
}
