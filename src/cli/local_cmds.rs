use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::auth::{FileTokenStore, KeyringTokenStore, TokenStore};
use crate::core::merge::{merge_abort, merge_commit, MergeOutcome};
use crate::core::object::{Commit, CommitSource, ObjectId};
use crate::core::repo::{validate_branch_name, LocalRepo};
use crate::error::{SdError, SdResult};

fn open() -> SdResult<LocalRepo> {
    LocalRepo::open(&std::env::current_dir()?)
}

pub fn init() -> SdResult<()> {
    let cwd = std::env::current_dir()?;
    let author_fallback = FileTokenStore::with_default_dir()
        .ok()
        .and_then(|f| KeyringTokenStore::new(f).load_tokens().ok().flatten())
        .map(|t| (t.account_name, t.account_email));
    LocalRepo::init_with_author(&cwd, "main", author_fallback)?;
    println!("Initialized empty sd repository in {}", cwd.join(".sd").display());
    Ok(())
}

pub fn config_list() -> SdResult<()> {
    let cfg = open()?.load_config()?;
    println!("author.name={}", cfg.author_name);
    println!("author.email={}", cfg.author_email);
    println!("default_branch={}", cfg.default_branch);
    if let Some(id) = &cfg.repo_folder_id {
        println!("remote.folder_id={id}");
    }
    Ok(())
}

pub fn config_get(key: &str) -> SdResult<()> {
    let cfg = open()?.load_config()?;
    let val = match key {
        "author.name" => cfg.author_name,
        "author.email" => cfg.author_email,
        "default_branch" => cfg.default_branch,
        "remote.folder_id" => cfg
            .repo_folder_id
            .ok_or_else(|| SdError::Other("remote.folder_id is not set; run `sd remote link`".into()))?,
        _ => return Err(SdError::Other(format!("unknown config key '{key}'"))),
    };
    println!("{val}");
    Ok(())
}

pub fn config_set(key: &str, value: &str) -> SdResult<()> {
    let repo = open()?;
    let mut cfg = repo.load_config()?;
    let trimmed = value.trim();
    match key {
        "author.name" => {
            if trimmed.is_empty() {
                return Err(SdError::Other("author.name must not be empty".into()));
            }
            cfg.author_name = trimmed.to_string();
        }
        "author.email" => {
            if trimmed.is_empty() {
                return Err(SdError::Other("author.email must not be empty".into()));
            }
            cfg.author_email = trimmed.to_string();
        }
        "default_branch" => {
            validate_branch_name(trimmed)?;
            cfg.default_branch = trimmed.to_string();
        }
        "remote.folder_id" => {
            return Err(SdError::Other("remote.folder_id is read-only; use `sd remote link`".into()));
        }
        _ => return Err(SdError::Other(format!("unknown config key '{key}'"))),
    }
    repo.save_config(&cfg)
}

pub fn status() -> SdResult<()> {
    let repo = open()?;
    let s = repo.status()?;
    match &s.branch {
        Some(b) => println!("On branch {b}"),
        None => println!("HEAD detached"),
    }
    if !s.conflicts.is_empty() {
        println!("\nUnmerged paths (fix, `sd resolve <path>`, then `sd commit`):");
        s.conflicts.iter().for_each(|p| println!("  both modified: {p}"));
    } else if s.in_merge {
        println!("\nAll conflicts fixed; run `sd commit -m <msg>` to finish merge.");
    }
    let ch = &s.changes;
    if ch.is_empty() {
        if !s.in_merge && s.conflicts.is_empty() {
            println!("nothing to commit, working tree clean");
        }
    } else {
        println!("\nChanges (will be included in the next `sd commit`):");
        ch.added.iter().for_each(|p| println!("  new file:   {p}"));
        ch.modified.iter().for_each(|p| println!("  modified:   {p}"));
        ch.deleted.iter().for_each(|p| println!("  deleted:    {p}"));
    }
    let n = repo.drafts()?.len();
    if n > 0 {
        println!("\n{n} draft(s) not published; run `sd publish -m <title>`");
    }
    Ok(())
}

fn as_refs(paths: &[PathBuf]) -> Vec<&Path> {
    paths.iter().map(PathBuf::as_path).collect()
}

pub fn resolve(paths: &[PathBuf]) -> SdResult<()> {
    open()?.resolve_conflicts(&as_refs(paths))
}

pub fn rm(paths: &[PathBuf]) -> SdResult<()> {
    open()?.remove_paths(&as_refs(paths))
}

pub fn restore(paths: &[PathBuf], all: bool) -> SdResult<()> {
    open()?.restore_paths(&as_refs(paths), all)
}

pub fn diff(rev: Option<&str>) -> SdResult<()> {
    let repo = open()?;
    let patch = match rev {
        Some(spec) => {
            let oid = repo.resolve_revision(spec)?;
            let tree = repo.load_tree_for_commit(Some(&oid))?;
            repo.diff_tree_worktree(&tree)?
        }
        None => repo.diff_head_worktree()?,
    };
    print!("{patch}");
    Ok(())
}

pub fn show(rev: Option<&str>) -> SdResult<()> {
    let repo = open()?;
    let oid = repo.resolve_revision(rev.unwrap_or("HEAD"))?;
    let c = repo.store().read_commit(&oid)?;
    let published = repo.published_commits()?;
    let tag = commit_tag(&c, &oid, &published);
    println!("commit {oid}{tag}");
    if c.parents.len() > 1 {
        let parents: Vec<&str> = c.parents.iter().map(|p| &p.as_str()[..7]).collect();
        println!("Merge: {}", parents.join(" "));
    }
    println!(
        "Author: {} <{}>\nDate:   {}\n\n    {}\n",
        c.author.name,
        c.author.email,
        c.timestamp,
        c.message.replace('\n', "\n    ")
    );
    print!("{}", repo.diff_commit_first_parent(&oid)?);
    Ok(())
}

fn print_commit(oid: &ObjectId, message: &str) {
    println!("[{}] {}", &oid.as_str()[..7], message.lines().next().unwrap_or(""));
}

pub fn commit(message: &str) -> SdResult<()> {
    print_commit(&open()?.commit_all(message)?, message);
    Ok(())
}

pub fn amend(message: Option<&str>) -> SdResult<()> {
    let repo = open()?;
    let oid = repo.amend(message)?;
    print_commit(&oid, &repo.store().read_commit(&oid)?.message);
    Ok(())
}

pub fn uncommit() -> SdResult<()> {
    let oid = open()?.uncommit()?;
    println!("HEAD is now {}; the dropped draft's changes are uncommitted", &oid.as_str()[..7]);
    Ok(())
}

pub fn drafts() -> SdResult<()> {
    let repo = open()?;
    let drafts = repo.drafts()?;
    if drafts.is_empty() {
        println!("no drafts");
        return Ok(());
    }
    for (oid, c) in &drafts {
        print_commit(oid, &c.message);
    }
    let base = repo.public_frontier()?;
    if base.is_empty() {
        println!("public base: (none)");
    }
    base.iter().for_each(|o| println!("public base: {}", &o.as_str()[..7]));
    Ok(())
}

fn commit_tag(commit: &Commit, oid: &ObjectId, published: &HashSet<ObjectId>) -> &'static str {
    match commit.source {
        CommitSource::DriveWeb => " [drive-web]",
        CommitSource::Publish => " [publish]",
        CommitSource::Cli if !published.contains(oid) => " [draft]",
        CommitSource::Cli => "",
    }
}

pub fn log(oneline: bool, n: Option<usize>) -> SdResult<()> {
    let repo = open()?;
    let published = repo.published_commits()?;
    for (oid, c) in repo.log(n.unwrap_or(usize::MAX))? {
        let tag = commit_tag(&c, &oid, &published);
        if oneline {
            println!("{}{tag} {}", &oid.as_str()[..7], c.message.lines().next().unwrap_or(""));
        } else {
            println!("commit {oid}{tag}\nAuthor: {} <{}>\nDate:   {}\n\n    {}\n", c.author.name, c.author.email, c.timestamp, c.message.replace('\n', "\n    "));
        }
    }
    Ok(())
}

pub fn branch(name: Option<String>, delete: Option<String>) -> SdResult<()> {
    let repo = open()?;
    match (name, delete) {
        (_, Some(d)) => {
            repo.delete_branch(&d)?;
            println!("Deleted branch {d}");
        }
        (Some(n), None) => {
            repo.create_branch(&n, None)?;
        }
        (None, None) => {
            for (name, _, current) in repo.list_branches()? {
                println!("{} {name}", if current { "*" } else { " " });
            }
        }
    }
    Ok(())
}

pub fn checkout(create: bool, target: &str) -> SdResult<()> {
    let oid = open()?.checkout(target, create)?;
    println!("Switched to {target} ({})", &oid.as_str()[..7]);
    Ok(())
}

pub fn merge(branch: Option<&str>, allow_unrelated: bool, abort: bool) -> SdResult<()> {
    let repo = open()?;
    if abort {
        merge_abort(&repo)?;
        println!("Merge aborted.");
        return Ok(());
    }
    let branch = branch.ok_or_else(|| SdError::Other("missing branch name".into()))?;
    let target = repo
        .read_ref(&format!("refs/heads/{branch}"))?
        .ok_or_else(|| SdError::Other(format!("unknown branch '{branch}'")))?;
    let before = repo.resolve_head_commit()?;
    match merge_commit(&repo, &target, allow_unrelated, None)? {
        MergeOutcome::FastForward(o) if Some(&o) == before.as_ref() => {
            println!("Already up to date.");
            Ok(())
        }
        outcome => print_merge(outcome),
    }
}

/// Prints a merge outcome; conflicts become an error so the exit code is non-zero.
fn print_merge(outcome: MergeOutcome) -> SdResult<()> {
    match outcome {
        MergeOutcome::FastForward(oid) => println!("Fast-forward to {}", &oid.as_str()[..7]),
        MergeOutcome::Clean(oid) => println!("Merge made: {}", &oid.as_str()[..7]),
        MergeOutcome::Conflicted(c) => {
            for x in &c {
                println!("CONFLICT ({:?}): {}", x.kind, x.path);
            }
            println!("Fix conflicts, run `sd resolve <file>` then `sd commit`.");
            return Err(SdError::MergeConflicts(c.into_iter().map(|x| x.path).collect()));
        }
    }
    Ok(())
}
