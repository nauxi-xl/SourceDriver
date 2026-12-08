use thiserror::Error;

pub type SdResult<T> = Result<T, SdError>;

#[derive(Debug, Error)]
pub enum SdError {
    #[error("not a sourcedriver repository (or any parent up to mount point)")]
    NotARepo,

    #[error("invalid path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("case-insensitive path collision detected: {}", paths.join(", "))]
    PathCollision { paths: Vec<String> },

    #[error("working tree has uncommitted changes: {}", paths.join(", "))]
    DirtyWorktree { paths: Vec<String> },

    #[error("merge conflicts in: {}", .0.join(", "))]
    MergeConflicts(Vec<String>),

    #[error("remote lock held by '{owner}' until {expires_at}")]
    LockHeld { owner: String, expires_at: String },

    #[error("interrupted push by '{owner}' targeting commit {target_commit} (lock expires {expires_at})")]
    InterruptedPush {
        owner: String,
        target_commit: String,
        expires_at: String,
    },

    #[error("duplicate Drive files at '{path}': fileIds [{}]", file_ids.join(", "))]
    DuplicateDriveFiles { path: String, file_ids: Vec<String> },

    #[error("remote history has diverged; pull or merge before pushing")]
    DivergedRemote,

    #[error("uncommitted edits exist on Google Drive web; run `sd pull` first")]
    WebDriftExists,

    #[error("refusing to merge unrelated histories")]
    UnrelatedHistories,

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("authentication required; run `sd auth login`")]
    AuthRequired,

    #[error("Google Drive API error (HTTP {status}): {message}")]
    DriveApi { status: u16, message: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}
