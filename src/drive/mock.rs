use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};

use crate::core::object::md5_hex;
use crate::drive::client::DriveClient;
use crate::drive::types::{DriveFile, DriveRole, DriveUser, RemoteLock, FOLDER_MIME};
use crate::error::{SdError, SdResult};
use crate::sync::gdoc::is_native_google_workspace;

#[derive(Debug, Clone)]
struct MockEntry {
    meta: DriveFile,
    content: Vec<u8>,
}

#[derive(Debug, Default)]
struct MockState {
    files: BTreeMap<String, MockEntry>,
    user_default_roles: HashMap<String, DriveRole>,
    folder_roles: HashMap<(String, String), DriveRole>,
    shared_with: HashMap<String, HashSet<String>>,
    next_id: u64,
    last_ts_ms: i64,
    write_count: usize,
    fail_after_n_writes: Option<usize>,
    subtree_list_count: usize,
}

/// In-memory multi-user mock implementation of `DriveClient` for sync and CLI tests.
#[derive(Debug, Clone)]
pub struct MockDriveClient {
    state: Arc<Mutex<MockState>>,
    user: DriveUser,
}

impl MockDriveClient {
    /// Creates a new mock Drive instance owned by `user` with `DriveRole::Editor`.
    pub fn new(user: DriveUser) -> Self {
        let mut state = MockState::default();
        state
            .user_default_roles
            .insert(user.email.clone(), DriveRole::Editor);
        Self {
            state: Arc::new(Mutex::new(state)),
            user,
        }
    }

    /// Creates another user handle sharing the exact same remote Drive state.
    pub fn clone_as(&self, user: DriveUser, role: DriveRole) -> Self {
        let mut state = self.lock_state();
        state.user_default_roles.insert(user.email.clone(), role);
        Self {
            state: Arc::clone(&self.state),
            user,
        }
    }

    /// Sets this client user's role on `folder_id` (inherited by its descendants).
    pub fn set_role(&self, folder_id: &str, role: DriveRole) {
        let mut state = self.lock_state();
        state
            .folder_roles
            .insert((self.user.email.clone(), folder_id.to_string()), role);
    }

    /// Sets this client user's fallback default role across the Drive.
    pub fn set_default_role(&self, role: DriveRole) {
        let mut state = self.lock_state();
        state
            .user_default_roles
            .insert(self.user.email.clone(), role);
    }

    /// Marks `folder_id` as explicitly shared (`sharedWithMe = true`) with `user_email`.
    pub fn share_folder_with(&self, folder_id: &str, user_email: &str) -> SdResult<()> {
        let mut state = self.lock_state();
        if folder_id != "root" && !state.files.contains_key(folder_id) {
            return Err(not_found_err(folder_id));
        }
        state
            .shared_with
            .entry(user_email.to_string())
            .or_default()
            .insert(folder_id.to_string());
        Ok(())
    }

    /// Simulates a user uploading or creating a file/doc directly in the Drive web UI.
    pub fn simulate_web_upload(
        &self,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        content: &[u8],
        actor: DriveUser,
    ) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        insert_entry(&mut state, parent_id, name, mime_type, content, actor)
    }

    /// Simulates a user editing a file or native Google Workspace doc in the Drive web UI.
    pub fn simulate_web_edit(
        &self,
        file_id: &str,
        new_content: &[u8],
        actor: DriveUser,
    ) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        if !state.files.contains_key(file_id) {
            return Err(not_found_err(file_id));
        }
        let ts = next_timestamp(&mut state);
        let entry = state.files.get_mut(file_id).expect("checked existence");
        if entry.meta.mime_type == FOLDER_MIME {
            return Err(SdError::DriveApi {
                status: 400,
                message: format!("cannot edit content of folder '{file_id}'"),
            });
        }
        if is_native_google_workspace(&entry.meta.mime_type) {
            entry.meta.md5_checksum = None;
            entry.meta.size = 0;
        } else {
            entry.content = new_content.to_vec();
            entry.meta.md5_checksum = Some(md5_hex(new_content));
            entry.meta.size = new_content.len() as u64;
        }
        entry.meta.modified_time = ts;
        entry.meta.last_modifying_user = Some(actor);
        Ok(entry.meta.clone())
    }

    /// Simulates a user trashing a file in the Drive web UI.
    pub fn simulate_web_delete(&self, file_id: &str, actor: DriveUser) -> SdResult<()> {
        let mut state = self.lock_state();
        if !state.files.contains_key(file_id) {
            return Err(not_found_err(file_id));
        }
        let ts = next_timestamp(&mut state);
        let entry = state.files.get_mut(file_id).expect("checked existence");
        entry.meta.trashed = true;
        entry.meta.modified_time = ts;
        entry.meta.last_modifying_user = Some(actor);
        Ok(())
    }

    /// Simulates a duplicate Drive filename in `parent_id` without overwriting existing entries.
    pub fn simulate_duplicate_file(
        &self,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        content: &[u8],
        actor: DriveUser,
    ) -> SdResult<DriveFile> {
        self.simulate_web_upload(parent_id, name, mime_type, content, actor)
    }

    /// Directly injects a `.sd/lock.json` file into `sd_folder_id` for lock-contention tests.
    pub fn simulate_raw_create_lock(
        &self,
        sd_folder_id: &str,
        lock: &RemoteLock,
    ) -> SdResult<DriveFile> {
        let bytes = serde_json::to_vec_pretty(lock)?;
        let actor = DriveUser {
            display_name: lock.owner.clone(),
            email: lock.owner.clone(),
        };
        let mut state = self.lock_state();
        insert_entry(
            &mut state,
            sd_folder_id,
            "lock.json",
            "application/json",
            &bytes,
            actor,
        )
    }

    /// Configures simulated failure on all `DriveClient` write calls once `write_count >= limit`.
    pub fn fail_after_n_writes(&self, limit: Option<usize>) {
        let mut state = self.lock_state();
        state.fail_after_n_writes = limit;
    }

    /// Returns the number of successful `DriveClient` write calls recorded so far.
    pub fn write_count(&self) -> usize {
        self.lock_state().write_count
    }

    /// Returns the number of `list_subtree` calls recorded so far.
    pub fn subtree_list_count(&self) -> usize {
        self.lock_state().subtree_list_count
    }

    fn lock_state(&self) -> MutexGuard<'_, MockState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resolve_role(&self, state: &MockState, target_id: &str) -> SdResult<DriveRole> {
        if target_id != "root" && !state.files.contains_key(target_id) {
            return Err(not_found_err(target_id));
        }

        let mut queue = VecDeque::from([target_id.to_string()]);
        let mut visited = HashSet::new();
        while let Some(current_id) = queue.pop_front() {
            if !visited.insert(current_id.clone()) {
                continue;
            }
            if let Some(role) = state
                .folder_roles
                .get(&(self.user.email.clone(), current_id.clone()))
            {
                return Ok(*role);
            }
            if let Some(entry) = state.files.get(&current_id) {
                for parent in &entry.meta.parents {
                    queue.push_back(parent.clone());
                }
            }
        }

        Ok(state
            .user_default_roles
            .get(&self.user.email)
            .copied()
            .unwrap_or(DriveRole::Editor))
    }

    fn require_editor(&self, state: &MockState, target_id: &str) -> SdResult<()> {
        match self.resolve_role(state, target_id)? {
            DriveRole::Editor => Ok(()),
            DriveRole::Viewer => Err(SdError::PermissionDenied(format!(
                "user '{}' has viewer-only access to '{target_id}'",
                self.user.email
            ))),
        }
    }
}

#[async_trait]
impl DriveClient for MockDriveClient {
    async fn current_user(&self) -> SdResult<DriveUser> {
        Ok(self.user.clone())
    }

    async fn get_role(&self, folder_id: &str) -> SdResult<DriveRole> {
        let state = self.lock_state();
        self.resolve_role(&state, folder_id)
    }

    async fn list_root_and_shared_folders(&self) -> SdResult<Vec<DriveFile>> {
        let state = self.lock_state();
        let shared = state.shared_with.get(&self.user.email);
        let mut folders: Vec<DriveFile> = state
            .files
            .values()
            .filter(|entry| !entry.meta.trashed && entry.meta.mime_type == FOLDER_MIME)
            .filter(|entry| {
                entry.meta.parents.iter().any(|p| p == "root")
                    || shared.is_some_and(|set| set.contains(&entry.meta.id))
            })
            .map(|entry| entry.meta.clone())
            .collect();
        folders.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(folders)
    }

    async fn find_children(
        &self,
        parent_id: &str,
        name_filter: Option<&str>,
    ) -> SdResult<Vec<DriveFile>> {
        let state = self.lock_state();
        if parent_id != "root" && !state.files.contains_key(parent_id) {
            return Err(not_found_err(parent_id));
        }
        let mut children: Vec<DriveFile> = state
            .files
            .values()
            .filter(|entry| !entry.meta.trashed)
            .filter(|entry| entry.meta.parents.iter().any(|p| p == parent_id))
            .filter(|entry| name_filter.is_none_or(|name| entry.meta.name == name))
            .map(|entry| entry.meta.clone())
            .collect();
        children.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(children)
    }

    async fn list_subtree(&self, root_folder_id: &str) -> SdResult<Vec<DriveFile>> {
        let mut state = self.lock_state();
        state.subtree_list_count += 1;
        let state = &*state;
        if root_folder_id != "root" {
            let root = state
                .files
                .get(root_folder_id)
                .ok_or_else(|| not_found_err(root_folder_id))?;
            if root.meta.trashed {
                return Ok(Vec::new());
            }
        }

        let mut result = Vec::new();
        let mut queue = VecDeque::from([root_folder_id.to_string()]);
        let mut visited_folders = HashSet::from([root_folder_id.to_string()]);
        let mut seen_items = HashSet::new();

        while let Some(folder_id) = queue.pop_front() {
            let at_root = folder_id == root_folder_id;
            let mut level: Vec<DriveFile> = state
                .files
                .values()
                .filter(|entry| !entry.meta.trashed)
                .filter(|entry| entry.meta.parents.iter().any(|p| p == &folder_id))
                .map(|entry| entry.meta.clone())
                .collect();
            level.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

            for item in level {
                if at_root && item.mime_type == FOLDER_MIME && item.name == ".sd" {
                    continue;
                }
                if seen_items.insert(item.id.clone()) {
                    if item.mime_type == FOLDER_MIME && visited_folders.insert(item.id.clone()) {
                        queue.push_back(item.id.clone());
                    }
                    result.push(item);
                }
            }
        }

        Ok(result)
    }

    async fn get_file_meta(&self, file_id: &str) -> SdResult<DriveFile> {
        if file_id == "root" {
            return Ok(DriveFile {
                id: "root".to_string(),
                name: "My Drive".to_string(),
                parents: Vec::new(),
                mime_type: FOLDER_MIME.to_string(),
                md5_checksum: None,
                modified_time: "1970-01-01T00:00:00.000Z".to_string(),
                created_time: "1970-01-01T00:00:00.000Z".to_string(),
                size: 0,
                trashed: false,
                web_view_link: None,
                last_modifying_user: None,
            });
        }
        let state = self.lock_state();
        state
            .files
            .get(file_id)
            .map(|entry| entry.meta.clone())
            .ok_or_else(|| not_found_err(file_id))
    }

    async fn download_bytes(&self, file_id: &str) -> SdResult<Vec<u8>> {
        let state = self.lock_state();
        let entry = state
            .files
            .get(file_id)
            .ok_or_else(|| not_found_err(file_id))?;
        if entry.meta.mime_type == FOLDER_MIME || is_native_google_workspace(&entry.meta.mime_type)
        {
            return Err(SdError::DriveApi {
                status: 400,
                message: format!(
                    "file '{file_id}' with mime '{}' is not directly downloadable",
                    entry.meta.mime_type
                ),
            });
        }
        Ok(entry.content.clone())
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        self.require_editor(&state, parent_id)?;
        begin_write(&mut state)?;
        insert_entry(&mut state, parent_id, name, FOLDER_MIME, &[], self.user.clone())
    }

    async fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        content: &[u8],
    ) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        self.require_editor(&state, parent_id)?;
        begin_write(&mut state)?;
        insert_entry(
            &mut state,
            parent_id,
            name,
            mime_type,
            content,
            self.user.clone(),
        )
    }

    async fn update_file_content(
        &self,
        file_id: &str,
        content: &[u8],
        mime_type: &str,
    ) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        self.require_editor(&state, file_id)?;
        let existing_mime = state
            .files
            .get(file_id)
            .ok_or_else(|| not_found_err(file_id))?
            .meta
            .mime_type
            .clone();
        if existing_mime == FOLDER_MIME || is_native_google_workspace(&existing_mime) {
            return Err(SdError::DriveApi {
                status: 400,
                message: format!(
                    "cannot overwrite content of '{file_id}' with mime '{existing_mime}'"
                ),
            });
        }
        begin_write(&mut state)?;
        let ts = next_timestamp(&mut state);
        let entry = state.files.get_mut(file_id).expect("checked existence");
        entry.content = content.to_vec();
        entry.meta.mime_type = mime_type.to_string();
        entry.meta.md5_checksum = Some(md5_hex(content));
        entry.meta.size = content.len() as u64;
        entry.meta.modified_time = ts;
        entry.meta.last_modifying_user = Some(self.user.clone());
        Ok(entry.meta.clone())
    }

    async fn move_or_rename(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> SdResult<DriveFile> {
        let mut state = self.lock_state();
        self.require_editor(&state, file_id)?;
        if let Some(target_parent) = add_parent {
            self.require_editor(&state, target_parent)?;
        }
        begin_write(&mut state)?;
        let ts = next_timestamp(&mut state);
        let entry = state
            .files
            .get_mut(file_id)
            .ok_or_else(|| not_found_err(file_id))?;
        if let Some(name) = new_name {
            entry.meta.name = name.to_string();
        }
        if let Some(rem) = remove_parent {
            entry.meta.parents.retain(|p| p != rem);
        }
        if let Some(add) = add_parent {
            if !entry.meta.parents.iter().any(|p| p == add) {
                entry.meta.parents.push(add.to_string());
            }
        }
        entry.meta.modified_time = ts;
        entry.meta.last_modifying_user = Some(self.user.clone());
        Ok(entry.meta.clone())
    }

    async fn trash_file(&self, file_id: &str) -> SdResult<()> {
        let mut state = self.lock_state();
        self.require_editor(&state, file_id)?;
        begin_write(&mut state)?;
        let ts = next_timestamp(&mut state);
        let entry = state
            .files
            .get_mut(file_id)
            .ok_or_else(|| not_found_err(file_id))?;
        entry.meta.trashed = true;
        entry.meta.modified_time = ts;
        entry.meta.last_modifying_user = Some(self.user.clone());
        Ok(())
    }

    async fn delete_file_permanent(&self, file_id: &str) -> SdResult<()> {
        let mut state = self.lock_state();
        self.require_editor(&state, file_id)?;
        begin_write(&mut state)?;
        state.files.remove(file_id);
        Ok(())
    }
}

fn not_found_err(id: &str) -> SdError {
    SdError::DriveApi {
        status: 404,
        message: format!("file not found: {id}"),
    }
}

fn begin_write(state: &mut MockState) -> SdResult<()> {
    if let Some(limit) = state.fail_after_n_writes {
        if state.write_count >= limit {
            return Err(SdError::DriveApi {
                status: 500,
                message: format!("simulated write failure after {limit} writes"),
            });
        }
    }
    state.write_count += 1;
    Ok(())
}

fn next_timestamp(state: &mut MockState) -> String {
    let now_ms = Utc::now().timestamp_millis();
    let ts_ms = now_ms.max(state.last_ts_ms + 1);
    state.last_ts_ms = ts_ms;
    DateTime::<Utc>::from_timestamp_millis(ts_ms)
        .expect("valid millisecond timestamp")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn insert_entry(
    state: &mut MockState,
    parent_id: &str,
    name: &str,
    mime_type: &str,
    content: &[u8],
    actor: DriveUser,
) -> SdResult<DriveFile> {
    if parent_id != "root" && !state.files.contains_key(parent_id) {
        return Err(not_found_err(parent_id));
    }
    state.next_id += 1;
    let id = format!("mock-{}", state.next_id);
    let ts = next_timestamp(state);
    let is_folder = mime_type == FOLDER_MIME;
    let is_gdoc = is_native_google_workspace(mime_type);
    let (md5_checksum, size, stored_content) = if is_folder || is_gdoc {
        (None, 0, Vec::new())
    } else {
        (Some(md5_hex(content)), content.len() as u64, content.to_vec())
    };
    let web_view_link = if is_folder {
        Some(format!("https://drive.google.com/drive/folders/{id}"))
    } else if is_gdoc {
        Some(format!("https://docs.google.com/document/d/{id}/edit"))
    } else {
        Some(format!("https://drive.google.com/file/d/{id}/view"))
    };

    let meta = DriveFile {
        id: id.clone(),
        name: name.to_string(),
        parents: vec![parent_id.to_string()],
        mime_type: mime_type.to_string(),
        md5_checksum,
        modified_time: ts.clone(),
        created_time: ts,
        size,
        trashed: false,
        web_view_link,
        last_modifying_user: Some(actor),
    };
    state.files.insert(
        id,
        MockEntry {
            meta: meta.clone(),
            content: stored_content,
        },
    );
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::types::GdocMode;

    fn alice_user() -> DriveUser {
        DriveUser {
            display_name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
        }
    }

    fn bob_user() -> DriveUser {
        DriveUser {
            display_name: "Bob".to_string(),
            email: "bob@example.com".to_string(),
        }
    }

    #[tokio::test]
    async fn mock_drive_preserves_file_id_on_update_tracks_duplicates_and_enforces_viewer_role() {
        let alice = MockDriveClient::new(alice_user());
        let repo_folder = alice.create_folder("root", "Repo").await.unwrap();

        let created = alice
            .create_file(&repo_folder.id, "notes.txt", "text/plain", b"hello")
            .await
            .unwrap();
        assert_eq!(
            created.md5_checksum.as_deref(),
            Some(md5_hex(b"hello").as_str())
        );

        let updated = alice
            .update_file_content(&created.id, b"hello world", "text/plain")
            .await
            .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(
            updated.md5_checksum.as_deref(),
            Some(md5_hex(b"hello world").as_str())
        );
        assert_eq!(
            alice.download_bytes(&created.id).await.unwrap(),
            b"hello world"
        );

        let dup = alice
            .simulate_duplicate_file(
                &repo_folder.id,
                "notes.txt",
                "text/plain",
                b"dup",
                alice_user(),
            )
            .unwrap();
        assert_ne!(dup.id, created.id);

        let matches = alice
            .find_children(&repo_folder.id, Some("notes.txt"))
            .await
            .unwrap();
        assert_eq!(matches.len(), 2);

        alice.trash_file(&dup.id).await.unwrap();
        let after_trash = alice
            .find_children(&repo_folder.id, Some("notes.txt"))
            .await
            .unwrap();
        assert_eq!(after_trash.len(), 1);
        assert_eq!(after_trash[0].id, created.id);
        assert!(alice
            .list_subtree(&repo_folder.id)
            .await
            .unwrap()
            .iter()
            .all(|f| f.id != dup.id));

        let bob = alice.clone_as(bob_user(), DriveRole::Viewer);
        assert_eq!(
            bob.get_role(&repo_folder.id).await.unwrap(),
            DriveRole::Viewer
        );
        assert!(matches!(
            bob.create_file(&repo_folder.id, "x.txt", "text/plain", b"1")
                .await,
            Err(SdError::PermissionDenied(_))
        ));
        assert!(matches!(
            bob.update_file_content(&created.id, b"hack", "text/plain")
                .await,
            Err(SdError::PermissionDenied(_))
        ));
        assert!(matches!(
            bob.trash_file(&created.id).await,
            Err(SdError::PermissionDenied(_))
        ));
    }

    #[tokio::test]
    async fn mock_drive_crash_simulation_and_web_helpers_work() {
        let alice = MockDriveClient::new(alice_user());
        let root_folder = alice.create_folder("root", "Project").await.unwrap();
        assert_eq!(alice.write_count(), 1);

        let gdoc = alice
            .simulate_web_upload(
                &root_folder.id,
                "DesignDoc",
                "application/vnd.google-apps.document",
                &[],
                bob_user(),
            )
            .unwrap();
        // Web simulations must not affect write_count
        assert_eq!(alice.write_count(), 1);
        assert!(gdoc.md5_checksum.is_none());
        assert_eq!(
            gdoc.last_modifying_user.as_ref().map(|u| u.email.as_str()),
            Some("bob@example.com")
        );

        let edited_gdoc = alice
            .simulate_web_edit(&gdoc.id, b"ignored", alice_user())
            .unwrap();
        assert_ne!(edited_gdoc.modified_time, gdoc.modified_time);
        assert!(edited_gdoc.md5_checksum.is_none());

        // Never overwrite native Google Workspace file content via DriveClient
        assert!(matches!(
            alice
                .update_file_content(&gdoc.id, b"bad", "text/plain")
                .await,
            Err(SdError::DriveApi { status: 400, .. })
        ));

        // Fail after N writes
        alice.fail_after_n_writes(Some(2));
        let sub = alice.create_folder(&root_folder.id, ".sd").await.unwrap();
        assert_eq!(alice.write_count(), 2);
        assert!(matches!(
            alice
                .create_file(&sub.id, "refs.json", "application/json", b"{}")
                .await,
            Err(SdError::DriveApi { status: 500, .. })
        ));
        assert_eq!(alice.write_count(), 2);

        // Lock injection and permanent deletion
        alice.fail_after_n_writes(None);
        let lock = RemoteLock {
            lock_id: "lock-1".to_string(),
            owner: "bob@example.com".to_string(),
            acquired_at: "2026-12-08T15:00:00Z".to_string(),
            expires_at: "2026-12-08T15:05:00Z".to_string(),
            operation: "push".to_string(),
            in_progress_target_commit: None,
        };
        let lock_file = alice.simulate_raw_create_lock(&sub.id, &lock).unwrap();
        let raw = alice.download_bytes(&lock_file.id).await.unwrap();
        let parsed_lock: RemoteLock = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed_lock, lock);
        alice.delete_file_permanent(&lock_file.id).await.unwrap();
        assert!(matches!(
            alice.get_file_meta(&lock_file.id).await,
            Err(SdError::DriveApi { status: 404, .. })
        ));
    }

    #[test]
    fn gdoc_mode_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&GdocMode::Pointer).unwrap(),
            "\"pointer\""
        );
        assert_eq!(
            serde_json::to_string(&GdocMode::Ignore).unwrap(),
            "\"ignore\""
        );
        assert_eq!(GdocMode::default(), GdocMode::Pointer);
    }

    #[tokio::test]
    async fn mock_drive_shared_folders_role_inheritance_and_move_or_rename() {
        let alice = MockDriveClient::new(alice_user());
        let shared_parent = alice.create_folder("root", "TeamRepo").await.unwrap();
        let sub = alice.create_folder(&shared_parent.id, "src").await.unwrap();
        let file = alice
            .create_file(&sub.id, "main.rs", "text/plain", b"fn main() {}")
            .await
            .unwrap();

        let bob = alice.clone_as(bob_user(), DriveRole::Viewer);
        assert_eq!(bob.current_user().await.unwrap(), bob_user());
        assert_eq!(bob.get_role(&file.id).await.unwrap(), DriveRole::Viewer);

        // Promote Bob on TeamRepo -> inherited by sub and file
        bob.set_role(&shared_parent.id, DriveRole::Editor);
        assert_eq!(bob.get_role(&sub.id).await.unwrap(), DriveRole::Editor);
        assert_eq!(bob.get_role(&file.id).await.unwrap(), DriveRole::Editor);

        // Move and rename file back to TeamRepo root
        let moved = bob
            .move_or_rename(
                &file.id,
                Some("lib.rs"),
                Some(&shared_parent.id),
                Some(&sub.id),
            )
            .await
            .unwrap();
        assert_eq!(moved.name, "lib.rs");
        assert_eq!(moved.parents, vec![shared_parent.id.clone()]);

        // Share explicitly and verify list_root_and_shared_folders
        bob.share_folder_with(&shared_parent.id, &bob_user().email)
            .unwrap();
        let visible = bob.list_root_and_shared_folders().await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, shared_parent.id);

        // Simulate web delete hides from subtree
        alice.simulate_web_delete(&file.id, alice_user()).unwrap();
        let subtree = alice.list_subtree(&shared_parent.id).await.unwrap();
        assert_eq!(subtree.len(), 1);
        assert_eq!(subtree[0].id, sub.id);
    }

    #[tokio::test]
    async fn mock_list_subtree_skips_sd_folder() {
        let alice = MockDriveClient::new(alice_user());
        let repo = alice.create_folder("root", "repo").await.unwrap();
        let sd = alice.create_folder(&repo.id, ".sd").await.unwrap();
        alice.create_file(&sd.id, "repo.json", "application/json", b"{}").await.unwrap();
        let docs = alice.create_folder(&repo.id, "docs").await.unwrap();
        alice.create_file(&docs.id, "a.md", "text/plain", b"hi").await.unwrap();

        let subtree = alice.list_subtree(&repo.id).await.unwrap();
        let names: Vec<&str> = subtree.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "a.md"]);
    }
}
