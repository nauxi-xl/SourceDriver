//! Opt-in smoke test against real Google Drive.
//! Run: SOURCEDRIVER_E2E_FOLDER_ID=<folder id> SOURCEDRIVER_CLIENT_ID=.. SOURCEDRIVER_CLIENT_SECRET=.. \
//!      cargo test --test live_drive_e2e -- --ignored
//! Requires a prior `sd auth login`. Creates and trashes one scratch folder inside the given folder.
use sourcedriver::auth::{FileTokenStore, OAuthFlow};
use sourcedriver::drive::{DriveClient, HttpDriveClient};

#[tokio::test]
#[ignore = "needs real Google credentials and SOURCEDRIVER_E2E_FOLDER_ID"]
async fn live_drive_roundtrip() {
    let Ok(parent) = std::env::var("SOURCEDRIVER_E2E_FOLDER_ID") else {
        eprintln!("SOURCEDRIVER_E2E_FOLDER_ID not set; skipping");
        return;
    };
    let store = FileTokenStore::with_default_dir().unwrap();
    let token = OAuthFlow::from_store(&store).unwrap().valid_access_token(&store).await.unwrap();
    let client = HttpDriveClient::new(token);

    let dir = client.create_folder(&parent, &format!("sd-e2e-{}", std::process::id())).await.unwrap();
    let file = client.create_file(&dir.id, "a.txt", "text/plain", b"hello").await.unwrap();
    assert_eq!(client.download_bytes(&file.id).await.unwrap(), b"hello");
    let updated = client.update_file_content(&file.id, b"world", "text/plain").await.unwrap();
    assert_eq!(updated.id, file.id, "in-place update keeps the fileId");
    assert_eq!(client.find_children(&dir.id, Some("a.txt")).await.unwrap().len(), 1);
    client.trash_file(&file.id).await.unwrap();
    assert!(client.find_children(&dir.id, None).await.unwrap().is_empty());
    client.trash_file(&dir.id).await.unwrap();
}
