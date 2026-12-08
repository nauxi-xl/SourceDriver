use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::core::object::ObjectId;

/// MIME type prefix shared by all native Google Workspace files.
pub const GOOGLE_APPS_MIME_PREFIX: &str = "application/vnd.google-apps.";

/// MIME type for a Google Drive folder.
pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// Effective permission role of the authenticated user on a Drive folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveRole {
    Editor,
    Viewer,
}

/// Repository-wide handling mode for native Google Workspace files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GdocMode {
    #[default]
    Pointer,
    Ignore,
}

/// Google Drive user identity metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveUser {
    pub display_name: String,
    pub email: String,
}

/// Metadata for a single file or folder on Google Drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub parents: Vec<String>,
    pub mime_type: String,
    pub md5_checksum: Option<String>,
    pub modified_time: String,
    pub created_time: String,
    pub size: u64,
    pub trashed: bool,
    pub web_view_link: Option<String>,
    pub last_modifying_user: Option<DriveUser>,
}

/// Repository metadata stored remotely in `.sd/repo.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMeta {
    pub repo_id: String,
    pub format_version: u32,
    pub default_branch: String,
    pub gdoc_mode: GdocMode,
    pub created_at: String,
}

/// Remote branch heads and live-tree commit marker stored in `.sd/refs.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRefs {
    pub heads: BTreeMap<String, ObjectId>,
    pub live_tree_commit: Option<ObjectId>,
    pub updated_at: String,
    pub updated_by: String,
}

/// Entry in `.sd/packs/index.json` mapping a pack archive to its Drive file and commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackIndexEntry {
    pub pack_id: String,
    pub file_id: String,
    pub created_at: String,
    pub commits: Vec<ObjectId>,
}

/// Remote pack index stored in `.sd/packs/index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackIndex {
    pub packs: Vec<PackIndexEntry>,
}

/// Remote advisory lock stored in `.sd/lock.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLock {
    pub lock_id: String,
    pub owner: String,
    pub acquired_at: String,
    pub expires_at: String,
    pub operation: String,
    pub in_progress_target_commit: Option<ObjectId>,
}
