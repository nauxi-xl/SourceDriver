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
enum ConfigCmd {
    /// List configuration values
    List,
    /// Get a configuration value
    Get { key: String },
    /// Set a configuration value
    Set { key: String, value: String },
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
    /// Mark conflicted paths as resolved after a merge
    Resolve {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Delete files from the working tree
    Rm {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Restore working tree files from HEAD
    Restore {
        #[arg(long, conflicts_with = "paths")]
        all: bool,
        #[arg(required_unless_present = "all")]
        paths: Vec<PathBuf>,
    },
    /// Show commit metadata and diff
    Show { rev: Option<String> },
    /// Show changes against the working tree (defaults to HEAD)
    Diff { rev: Option<String> },
    /// Record every change in the working tree as a new draft
    Commit {
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Fold uncommitted changes (and optionally a new message) into the top draft
    Amend {
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    /// Drop the top draft, keeping its changes in the working tree
    Uncommit,
    /// List unpublished drafts on the current branch
    Drafts,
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
        #[arg(required_unless_present = "abort")]
        branch: Option<String>,
        #[arg(long = "allow-unrelated-histories", conflicts_with = "abort")]
        allow_unrelated: bool,
        #[arg(long, conflicts_with = "branch")]
        abort: bool,
    },
    /// Download remote history and detect Drive web edits
    Fetch,
    /// Fetch and merge the remote branch
    Pull {
        #[arg(long = "allow-unrelated-histories")]
        allow_unrelated: bool,
    },
    /// Get or set repository configuration
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// Squash all drafts into one commit and publish it to Drive
    Publish {
        /// Title of the published change
        #[arg(short = 'm', long, required_unless_present = "resume")]
        message: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Auto-commit uncommitted working-tree changes before publishing
        #[arg(short = 'a', long, conflicts_with = "resume")]
        all: bool,
        /// Finish an interrupted publish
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
        Cmd::Resolve { paths } => local_cmds::resolve(&paths),
        Cmd::Rm { paths } => local_cmds::rm(&paths),
        Cmd::Restore { all, paths } => local_cmds::restore(&paths, all),
        Cmd::Show { rev } => local_cmds::show(rev.as_deref()),
        Cmd::Diff { rev } => local_cmds::diff(rev.as_deref()),
        Cmd::Commit { message } => local_cmds::commit(&message),
        Cmd::Amend { message } => local_cmds::amend(message.as_deref()),
        Cmd::Uncommit => local_cmds::uncommit(),
        Cmd::Drafts => local_cmds::drafts(),
        Cmd::Log { oneline, n } => local_cmds::log(oneline, n),
        Cmd::Branch { name, delete } => local_cmds::branch(name, delete),
        Cmd::Checkout { create, target } => local_cmds::checkout(create, &target),
        Cmd::Merge { branch, allow_unrelated, abort } => {
            local_cmds::merge(branch.as_deref(), allow_unrelated, abort)
        }
        Cmd::Fetch => remote_cmds::fetch().await,
        Cmd::Pull { allow_unrelated } => remote_cmds::pull(allow_unrelated).await,
        Cmd::Config { action } => match action.unwrap_or(ConfigCmd::List) {
            ConfigCmd::List => local_cmds::config_list(),
            ConfigCmd::Get { key } => remote_cmds::config_get(&key).await,
            ConfigCmd::Set { key, value } => remote_cmds::config_set(&key, &value).await,
        },
        Cmd::Publish { message, description, all, resume } => {
            remote_cmds::publish(message.as_deref(), description.as_deref(), all, resume).await
        }
        Cmd::Unlock { force } => remote_cmds::unlock(force).await,
        Cmd::Doctor { recover } => remote_cmds::doctor(recover).await,
    }
}
