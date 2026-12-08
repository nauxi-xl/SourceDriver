mod local_cmds;
mod remote_cmds;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::error::SdResult;

#[derive(Parser)]
#[command(name = "sd", version, about = "Git-like team source control backed by Google Drive")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Set the Google OAuth client ID/secret (Desktop app)
    Setup {
        /// Path to the client_secret_*.json downloaded from Google Cloud Console
        #[arg(long, conflicts_with_all = ["client_id", "client_secret"])]
        from_json: Option<PathBuf>,
        #[arg(long, requires = "client_secret")]
        client_id: Option<String>,
        #[arg(long, requires = "client_id")]
        client_secret: Option<String>,
    },
    /// Sign in with Google (opens a loopback + PKCE flow)
    Login,
    /// Forget stored tokens
    Logout,
    /// Show the connected account
    Status,
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Link this repo to a Drive folder (name, folder id, or URL)
    Link { target: String },
}

#[derive(Subcommand)]
enum Cmd {
    /// Authentication
    Auth {
        #[command(subcommand)]
        action: AuthCmd,
    },
    /// List repos on My Drive and Shared with me
    Repos,
    /// Turn the current directory into an sd repo (--remote also creates the Drive folder)
    Init {
        name: Option<String>,
        #[arg(long)]
        remote: bool,
    },
    /// Manage the Drive remote
    Remote {
        #[command(subcommand)]
        action: RemoteCmd,
    },
    /// Download a repo from Drive
    Clone { target: String, dir: Option<PathBuf> },
    /// Show local changes (--remote also checks Drive)
    Status {
        #[arg(long)]
        remote: bool,
    },
    /// Stage changes and mark conflicts resolved
    Add {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Unstage / remove files
    Rm {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        cached: bool,
    },
    /// Show differences
    Diff {
        #[arg(long)]
        staged: bool,
    },
    /// Record staged changes
    Commit {
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Show history
    Log {
        #[arg(long)]
        oneline: bool,
        #[arg(short = 'n')]
        n: Option<usize>,
    },
    /// List, create or delete branches
    Branch {
        name: Option<String>,
        #[arg(short = 'd')]
        delete: Option<String>,
    },
    /// Switch branches or commits
    Checkout {
        #[arg(short = 'b')]
        create: bool,
        target: String,
    },
    /// Merge a branch into the current branch
    Merge {
        branch: String,
        #[arg(long = "allow-unrelated-histories")]
        allow_unrelated: bool,
    },
    /// Download remote history and detect Drive web edits
    Fetch,
    /// Fetch and merge the remote branch
    Pull {
        #[arg(long = "allow-unrelated-histories")]
        allow_unrelated: bool,
    },
    /// Publish commits to Drive
    Push {
        #[arg(long)]
        resume: bool,
    },
    /// Remove an expired remote lock
    Unlock {
        #[arg(long)]
        force: bool,
    },
    /// Check repo integrity and Drive health
    Doctor {
        #[arg(long)]
        recover: bool,
    },
}

pub async fn run() -> SdResult<()> {
    match Cli::parse().command {
        Cmd::Auth { action } => remote_cmds::auth(match action {
            AuthCmd::Setup { from_json, client_id, client_secret } => remote_cmds::AuthAction::Setup { from_json, client_id, client_secret },
            AuthCmd::Login => remote_cmds::AuthAction::Login,
            AuthCmd::Logout => remote_cmds::AuthAction::Logout,
            AuthCmd::Status => remote_cmds::AuthAction::Status,
        })
        .await,
        Cmd::Repos => remote_cmds::repos().await,
        Cmd::Init { name, remote } => {
            local_cmds::init()?;
            if remote {
                remote_cmds::init_remote(name).await?;
            }
            Ok(())
        }
        Cmd::Remote { action: RemoteCmd::Link { target } } => remote_cmds::link(&target).await,
        Cmd::Clone { target, dir } => remote_cmds::clone(&target, dir).await,
        Cmd::Status { remote } => {
            local_cmds::status()?;
            if remote {
                remote_cmds::status_remote().await?;
            }
            Ok(())
        }
        Cmd::Add { paths } => local_cmds::add(&paths),
        Cmd::Rm { paths, cached } => local_cmds::rm(&paths, cached),
        Cmd::Diff { staged } => local_cmds::diff(staged),
        Cmd::Commit { message } => local_cmds::commit(&message),
        Cmd::Log { oneline, n } => local_cmds::log(oneline, n),
        Cmd::Branch { name, delete } => local_cmds::branch(name, delete),
        Cmd::Checkout { create, target } => local_cmds::checkout(create, &target),
        Cmd::Merge { branch, allow_unrelated } => local_cmds::merge(&branch, allow_unrelated),
        Cmd::Fetch => remote_cmds::fetch().await,
        Cmd::Pull { allow_unrelated } => remote_cmds::pull(allow_unrelated).await,
        Cmd::Push { resume } => remote_cmds::push(resume).await,
        Cmd::Unlock { force } => remote_cmds::unlock(force).await,
        Cmd::Doctor { recover } => remote_cmds::doctor(recover).await,
    }
}
