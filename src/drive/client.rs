use async_trait::async_trait;

use crate::drive::types::{DriveFile, DriveRole, DriveUser};
use crate::error::SdResult;

/// Abstraction over Google Drive operations required by SourceDriver sync engines.
#[async_trait]
pub trait DriveClient: Send + Sync {
    async fn current_user(&self) -> SdResult<DriveUser>;
    async fn get_role(&self, folder_id: &str) -> SdResult<DriveRole>;
    async fn list_root_and_shared_folders(&self) -> SdResult<Vec<DriveFile>>;
    async fn find_children(
        &self,
        parent_id: &str,
        name_filter: Option<&str>,
    ) -> SdResult<Vec<DriveFile>>;
    async fn list_subtree(&self, root_folder_id: &str) -> SdResult<Vec<DriveFile>>;
    async fn get_file_meta(&self, file_id: &str) -> SdResult<DriveFile>;
    async fn download_bytes(&self, file_id: &str) -> SdResult<Vec<u8>>;
    async fn create_folder(&self, parent_id: &str, name: &str) -> SdResult<DriveFile>;
    async fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        content: &[u8],
    ) -> SdResult<DriveFile>;
    async fn update_file_content(
        &self,
        file_id: &str,
        content: &[u8],
        mime_type: &str,
    ) -> SdResult<DriveFile>;
    async fn move_or_rename(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> SdResult<DriveFile>;
    async fn trash_file(&self, file_id: &str) -> SdResult<()>;
    /// Permanently deletes a file on Drive. Reserved strictly for `.sd/lock.json` cleanup.
    async fn delete_file_permanent(&self, file_id: &str) -> SdResult<()>;
}
