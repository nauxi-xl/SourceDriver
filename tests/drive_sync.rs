use std::path::Path;

use sourcedriver::core::repo::LocalRepo;
use sourcedriver::drive::types::{DriveRole, DriveUser};
use sourcedriver::drive::{DriveClient, MockDriveClient};
use sourcedriver::sync::fetch_pull::{pull, PullOutcome};
use sourcedriver::sync::lifecycle::{clone_repo, init_remote};
use sourcedriver::sync::push::push;
use sourcedriver::SdError;

const GDOC: &str = "application/vnd.google-apps.document";

fn user(n: &str) -> DriveUser {
    DriveUser { display_name: n.into(), email: format!("{n}@x.com") }
}

fn commit_file(repo: &LocalRepo, name: &str, body: &str, msg: &str) {
    std::fs::write(repo.root().join(name), body).unwrap();
    repo.stage_paths(&[Path::new(name)]).unwrap();
    repo.commit(msg, None).unwrap();
}

fn read(repo: &LocalRepo, name: &str) -> String {
    std::fs::read_to_string(repo.root().join(name)).unwrap()
}

#[tokio::test]
async fn end_to_end_team_collaboration_with_web_edits_conflicts_and_gdocs() {
    let alice = MockDriveClient::new(user("alice"));
    let bob = alice.clone_as(user("bob"), DriveRole::Editor);
    let carol = alice.clone_as(user("carol"), DriveRole::Editor);

    // Alice creates the remote repo and pushes main.
    let a_dir = tempfile::tempdir().unwrap();
    let a = LocalRepo::init(a_dir.path(), "main").unwrap();
    commit_file(&a, "README.md", "line1\nline2\nline3\n", "init");
    let folder = init_remote(&a, &alice, "team").await.unwrap();
    push(&a, &alice, false).await.unwrap();

    // Bob clones.
    let b_dir = tempfile::tempdir().unwrap();
    let b = clone_repo(&bob, "team", &b_dir.path().join("team")).await.unwrap();
    assert_eq!(read(&b, "README.md"), "line1\nline2\nline3\n");

    // Carol uploads a file and creates a Google Doc on Drive Web.
    carol.simulate_web_upload(&folder, "doc.txt", "text/plain", b"from web\n", user("carol")).unwrap();
    let gdoc = carol.simulate_web_upload(&folder, "Spec", GDOC, b"", user("carol")).unwrap();

    // Alice's pull records C_web and writes it back to Drive; Bob fast-forwards to the same commit.
    let pa = pull(&a, &alice, false).await.unwrap();
    assert!(pa.fetch.wrote_web_commit_to_drive);
    assert!(matches!(pa.outcome, PullOutcome::FastForward(_)));
    assert_eq!(read(&a, "doc.txt"), "from web\n");
    assert!(a.root().join("Spec.gdoc.json").is_file());
    let pb = pull(&b, &bob, false).await.unwrap();
    assert!(pb.fetch.web_drift.is_none() && !pb.fetch.wrote_web_commit_to_drive);
    assert!(matches!(pb.outcome, PullOutcome::FastForward(_)));
    assert_eq!(a.resolve_head_commit().unwrap(), b.resolve_head_commit().unwrap());

    // Both edit the same line; Alice pushes first, Bob must pull and resolve.
    commit_file(&a, "README.md", "ALICE\nline2\nline3\n", "alice edit");
    push(&a, &alice, false).await.unwrap();
    commit_file(&b, "README.md", "BOB\nline2\nline3\n", "bob edit");
    assert!(matches!(push(&b, &bob, false).await, Err(SdError::DivergedRemote)));
    let conflicted = pull(&b, &bob, false).await.unwrap();
    assert!(matches!(conflicted.outcome, PullOutcome::Conflicted(_)));
    assert!(read(&b, "README.md").contains("<<<<<<<"));
    assert!(matches!(b.commit("too early", None), Err(SdError::MergeConflicts(_))));

    std::fs::write(b.root().join("README.md"), "resolved\nline2\nline3\n").unwrap();
    b.stage_paths(&[Path::new("README.md")]).unwrap();
    b.commit("merge", None).unwrap();
    push(&b, &bob, false).await.unwrap();

    let live = alice.find_children(&folder, Some("README.md")).await.unwrap().remove(0);
    assert_eq!(alice.download_bytes(&live.id).await.unwrap(), b"resolved\nline2\nline3\n");
    assert!(matches!(pull(&a, &alice, false).await.unwrap().outcome, PullOutcome::FastForward(_)));
    assert_eq!(read(&a, "README.md"), "resolved\nline2\nline3\n");

    // The native Google Doc was never overwritten or trashed by any push.
    let doc = alice.get_file_meta(&gdoc.id).await.unwrap();
    assert!(!doc.trashed);
    assert_eq!(doc.modified_time, gdoc.modified_time);
}
