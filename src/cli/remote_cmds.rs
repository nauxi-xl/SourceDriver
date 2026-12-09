use std::io::{BufRead, Write};
use std::path::PathBuf;

use crate::auth::{FileTokenStore, KeyringTokenStore, OAuthFlow, TokenStore};
use crate::core::repo::LocalRepo;
use crate::drive::{DriveClient, GdocMode, HttpDriveClient};
use crate::error::{SdError, SdResult};
use crate::sync::fetch_pull::{self, PullOutcome};
use crate::sync::lifecycle::{self, parse_drive_target, DriveTarget};
use crate::sync::{progress, publish};

pub enum AuthAction {
    Setup { from_json: Option<PathBuf>, client_id: Option<String>, client_secret: Option<String> },
    Login,
    Logout,
    Status,
}

fn store() -> SdResult<KeyringTokenStore> {
    Ok(KeyringTokenStore::new(FileTokenStore::with_default_dir()?))
}

async fn client() -> SdResult<HttpDriveClient> {
    let store = store()?;
    let token = OAuthFlow::from_store(&store)?.valid_access_token(&store).await?;
    Ok(HttpDriveClient::new(token))
}

fn repo() -> SdResult<LocalRepo> {
    LocalRepo::open(&std::env::current_dir()?)
}

fn prompt(label: &str) -> SdResult<String> {
    print!("{label}: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub async fn auth(action: AuthAction) -> SdResult<()> {
    let store = store()?;
    match action {
        AuthAction::Setup { from_json, client_id, client_secret } => {
            let (id, secret) = match (from_json, client_id, client_secret) {
                (Some(p), _, _) => {
                    let c = OAuthFlow::parse_client_json(&std::fs::read(&p)?)?;
                    (c.client_id, c.client_secret)
                }
                (None, Some(i), Some(s)) => (i, s),
                _ => (prompt("OAuth client ID")?, prompt("OAuth client secret")?),
            };
            OAuthFlow::setup_credentials(&store, &id, &secret)?;
            println!("Saved OAuth client credentials.");
        }
        AuthAction::Login => {
            let t = OAuthFlow::from_store(&store)?.login_loopback(&store).await?;
            println!("Signed in as {}", t.account_email.as_deref().unwrap_or("(unknown account)"));
        }
        AuthAction::Logout => {
            OAuthFlow::logout(&store)?;
            println!("Signed out.");
        }
        AuthAction::Status => match store.load_tokens()? {
            Some(t) => println!("Signed in as {} (token expires {})", t.account_email.as_deref().unwrap_or("(unknown account)"), t.expires_at),
            None => println!("Not signed in. Run `sd auth login`."),
        },
    }
    Ok(())
}

pub async fn repos() -> SdResult<()> {
    progress::with_stderr_progress(async {
        for r in lifecycle::list_remote_repos(&client().await?).await? {
            println!("{}\t{}\t{}", r.name, r.folder_id, if r.shared { "shared" } else { "my-drive" });
        }
        Ok(())
    })
    .await
}

pub async fn init_remote(name: Option<String>) -> SdResult<()> {
    let cwd = std::env::current_dir()?;
    let name = name.unwrap_or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into()));
    let id = lifecycle::init_remote(&repo()?, &client().await?, &name).await?;
    println!("Created Drive folder '{name}' ({id})");
    Ok(())
}

pub async fn link(target: &str) -> SdResult<()> {
    let id = lifecycle::link_remote(&repo()?, &client().await?, target).await?;
    println!("Linked to Drive folder {id}");
    Ok(())
}

pub async fn clone(target: &str, dir: Option<PathBuf>) -> SdResult<()> {
    progress::with_stderr_progress(async {
        let client = client().await?;
        let dest = match dir {
            Some(d) => d,
            None => PathBuf::from(match parse_drive_target(target) {
                DriveTarget::Name(n) => n,
                DriveTarget::FolderId(id) => client.get_file_meta(&id).await?.name,
            }),
        };
        lifecycle::clone_repo(&client, target, &dest).await?;
        println!("Cloned into {}", dest.display());
        Ok(())
    })
    .await
}

pub async fn status_remote() -> SdResult<()> {
    progress::with_stderr_progress(async {
        let s = fetch_pull::remote_status(&repo()?, &client().await?).await?;
        println!("\nRemote: {} ahead, {} behind", s.ahead_local, s.behind_remote);
        let drift = [("added", &s.web_added), ("modified", &s.web_modified), ("deleted", &s.web_deleted)];
        if drift.iter().all(|(_, v)| v.is_empty()) {
            println!("No Drive web edits.");
        } else {
            println!("Drive web edits (run `sd pull`):");
            for (k, v) in drift {
                v.iter().for_each(|p| println!("  {k}: {p}"));
            }
        }
        if let Some(l) = s.active_lock {
            println!("Remote lock: held by {} until {} ({})", l.owner, l.expires_at, l.operation);
        }
        Ok(())
    })
    .await
}

pub async fn fetch() -> SdResult<()> {
    progress::with_stderr_progress(async {
        let r = fetch_pull::fetch(&repo()?, &client().await?).await?;
        println!("Fetched {} pack(s).", r.fetched_packs.len());
        if let Some(c) = r.web_drift {
            println!("Drive web edits recorded as {}{}", &c.as_str()[..7], if r.wrote_web_commit_to_drive { " (written to Drive)" } else { "" });
        }
        Ok(())
    })
    .await
}

pub async fn pull(allow_unrelated: bool) -> SdResult<()> {
    progress::with_stderr_progress(async {
        let r = fetch_pull::pull(&repo()?, &client().await?, allow_unrelated).await?;
        if let Some(c) = &r.fetch.web_drift {
            println!("Drive web edits recorded as {}", &c.as_str()[..7]);
        }
        match r.outcome {
            PullOutcome::UpToDate => println!("Already up to date."),
            PullOutcome::FastForward(o) => println!("Fast-forward to {}", &o.as_str()[..7]),
            PullOutcome::Merged(o) => println!("Merged: {}", &o.as_str()[..7]),
            PullOutcome::Conflicted(c) => {
                c.iter().for_each(|x| println!("CONFLICT ({:?}): {}", x.kind, x.path));
                println!("Fix conflicts, run `sd resolve <file>` then `sd commit`.");
                return Err(SdError::MergeConflicts(c.into_iter().map(|x| x.path).collect()));
            }
        }
        Ok(())
    })
    .await
}

pub async fn publish(title: Option<&str>, description: Option<&str>, all: bool, resume: bool) -> SdResult<()> {
    progress::with_stderr_progress(async {
        let repo = repo()?;
        let client = client().await?;
        let r = if resume {
            publish::publish_resume(&repo, &client).await?
        } else {
            publish::publish_with_all(&repo, &client, title.unwrap_or_default(), description, all).await?
        };
        let p = &r.push;
        let what = match r.drafts_folded {
            0 => format!("Published {}", &p.commit.as_str()[..7]),
            n => format!("Published {n} draft(s) as {}", &p.commit.as_str()[..7]),
        };
        println!(
            "{what} to {} (live tree: {} created, {} updated, {} moved, {} trashed)",
            p.branch, p.live_files_created, p.live_files_updated, p.live_files_moved, p.live_files_trashed
        );
        // A lock-only resume (no local pending publish) has no local branch to move.
        if r.drafts_folded > 0 && !r.branch_updated {
            println!("warning: local branch moved during publish; run `sd pull` to sync it");
        }
        Ok(())
    })
    .await
}

pub async fn unlock(force: bool) -> SdResult<()> {
    let n = lifecycle::unlock_remote(&repo()?, &client().await?, force).await?;
    println!("Removed {n} lock file(s).");
    Ok(())
}

pub async fn config_get(key: &str) -> SdResult<()> {
    if key != "gdoc_mode" {
        return super::local_cmds::config_get(key);
    }
    let mode = lifecycle::get_remote_gdoc_mode(&repo()?, &client().await?).await?;
    println!(
        "{}",
        match mode {
            GdocMode::Pointer => "pointer",
            GdocMode::Ignore => "ignore",
        }
    );
    Ok(())
}

pub async fn config_set(key: &str, value: &str) -> SdResult<()> {
    if key != "gdoc_mode" {
        return super::local_cmds::config_set(key, value);
    }
    let mode = match value.trim() {
        "pointer" => GdocMode::Pointer,
        "ignore" => GdocMode::Ignore,
        _ => return Err(SdError::Other(format!("invalid gdoc_mode '{value}'; expected 'pointer' or 'ignore'"))),
    };
    lifecycle::set_remote_gdoc_mode(&repo()?, &client().await?, mode).await
}

pub async fn doctor(recover: bool) -> SdResult<()> {
    progress::with_stderr_progress(async {
        let repo = repo()?;
        let client = client().await.ok();
        let report = lifecycle::run_doctor(&repo, client.as_ref().map(|c| c as &dyn DriveClient), recover).await?;
        report.notes.iter().for_each(|n| println!("note: {n}"));
        report.issues.iter().for_each(|i| println!("problem: {i}"));
        if report.ok {
            println!("No problems found.");
            Ok(())
        } else {
            Err(SdError::Other(format!("{} problem(s) found", report.issues.len())))
        }
    })
    .await
}
