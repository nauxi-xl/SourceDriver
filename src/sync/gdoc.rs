use serde::{Deserialize, Serialize};

use crate::drive::types::{DriveFile, FOLDER_MIME, GOOGLE_APPS_MIME_PREFIX};
use crate::error::{SdError, SdResult};

/// Current schema version for `.gdoc.json` pointer files.
pub const GDOC_POINTER_VERSION: u32 = 1;

/// Canonical local pointer representation for a native Google Workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GdocPointer {
    pub file_id: String,
    pub name: String,
    pub mime_type: String,
    pub web_view_link: Option<String>,
    pub modified_time: String,
    pub version: u32,
}

/// Returns `true` when `mime_type` identifies a native Google Workspace document
/// (excluding Google Drive folders).
pub fn is_native_google_workspace(mime_type: &str) -> bool {
    mime_type.starts_with(GOOGLE_APPS_MIME_PREFIX) && mime_type != FOLDER_MIME
}

/// Returns the canonical local pointer filename (`<drive_name>.gdoc.json`).
pub fn pointer_filename(drive_name: &str) -> String {
    format!("{drive_name}.gdoc.json")
}

/// Serializes a native Google Workspace `DriveFile` into deterministic canonical pointer JSON bytes.
pub fn to_pointer_bytes(file: &DriveFile) -> SdResult<Vec<u8>> {
    if !is_native_google_workspace(&file.mime_type) {
        return Err(SdError::Other(format!(
            "'{}' is not a native Google Workspace file (mime: {})",
            file.name, file.mime_type
        )));
    }
    let pointer = GdocPointer {
        file_id: file.id.clone(),
        name: file.name.clone(),
        mime_type: file.mime_type.clone(),
        web_view_link: file.web_view_link.clone(),
        modified_time: file.modified_time.clone(),
        version: GDOC_POINTER_VERSION,
    };
    Ok(serde_json::to_vec_pretty(&pointer)?)
}

/// Parses and validates canonical pointer JSON bytes into a `GdocPointer`.
pub fn parse_pointer_bytes(bytes: &[u8]) -> SdResult<GdocPointer> {
    let pointer: GdocPointer = serde_json::from_slice(bytes)?;
    if pointer.version != GDOC_POINTER_VERSION {
        return Err(SdError::Other(format!(
            "unsupported gdoc pointer version: {}",
            pointer.version
        )));
    }
    if pointer.file_id.is_empty() {
        return Err(SdError::Other(
            "invalid gdoc pointer: file_id must not be empty".to_string(),
        ));
    }
    if pointer.name.is_empty() {
        return Err(SdError::Other(
            "invalid gdoc pointer: name must not be empty".to_string(),
        ));
    }
    if !is_native_google_workspace(&pointer.mime_type) {
        return Err(SdError::Other(format!(
            "invalid gdoc pointer mime_type: {}",
            pointer.mime_type
        )));
    }
    Ok(pointer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::types::DriveUser;

    fn sample_gdoc_file() -> DriveFile {
        DriveFile {
            id: "gdoc-123".to_string(),
            name: "Spec".to_string(),
            parents: vec!["folder-1".to_string()],
            mime_type: "application/vnd.google-apps.document".to_string(),
            md5_checksum: None,
            modified_time: "2026-12-08T15:00:00.000Z".to_string(),
            created_time: "2026-12-08T14:00:00.000Z".to_string(),
            size: 0,
            trashed: false,
            web_view_link: Some("https://docs.google.com/document/d/gdoc-123/edit".to_string()),
            last_modifying_user: Some(DriveUser {
                display_name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
            }),
        }
    }

    #[test]
    fn gdoc_pointer_canonical_roundtrip_and_mime_detection() {
        assert!(is_native_google_workspace(
            "application/vnd.google-apps.document"
        ));
        assert!(is_native_google_workspace(
            "application/vnd.google-apps.spreadsheet"
        ));
        assert!(!is_native_google_workspace(
            "application/vnd.google-apps.folder"
        ));
        assert!(!is_native_google_workspace("text/plain"));
        assert_eq!(pointer_filename("Spec"), "Spec.gdoc.json");

        let file = sample_gdoc_file();
        let bytes1 = to_pointer_bytes(&file).unwrap();
        let bytes2 = to_pointer_bytes(&file).unwrap();
        assert_eq!(bytes1, bytes2, "pointer serialization must be canonical");

        let parsed = parse_pointer_bytes(&bytes1).unwrap();
        assert_eq!(parsed.file_id, "gdoc-123");
        assert_eq!(parsed.name, "Spec");
        assert_eq!(parsed.mime_type, "application/vnd.google-apps.document");
        assert_eq!(
            parsed.web_view_link.as_deref(),
            Some("https://docs.google.com/document/d/gdoc-123/edit")
        );
        assert_eq!(parsed.modified_time, "2026-12-08T15:00:00.000Z");
        assert_eq!(parsed.version, 1);
    }

    #[test]
    fn gdoc_pointer_rejects_non_workspace_and_invalid_versions() {
        let mut non_workspace = sample_gdoc_file();
        non_workspace.mime_type = "text/plain".to_string();
        assert!(to_pointer_bytes(&non_workspace).is_err());

        let mut folder = sample_gdoc_file();
        folder.mime_type = FOLDER_MIME.to_string();
        assert!(to_pointer_bytes(&folder).is_err());

        let bad_version = br#"{
            "file_id": "gdoc-123",
            "name": "Spec",
            "mime_type": "application/vnd.google-apps.document",
            "web_view_link": null,
            "modified_time": "2026-12-08T15:00:00.000Z",
            "version": 99
        }"#;
        assert!(parse_pointer_bytes(bad_version).is_err());
    }
}
