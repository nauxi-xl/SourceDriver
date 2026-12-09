use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;

fn sd(dir: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("sd")
        .unwrap()
        .current_dir(dir)
        .env("SD_AUTHOR_NAME", "Tester")
        .env("SD_AUTHOR_EMAIL", "tester@example.com")
        .args(args)
        .assert()
}

#[test]
fn cli_local_init_add_commit_branch_checkout_merge_log_diff() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["init"]).success().stdout(predicate::str::contains("Initialized"));
    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    sd(p, &["status"]).success().stdout(predicate::str::contains("a.txt"));
    sd(p, &["commit", "-m", "init"]).success();
    sd(p, &["status"]).success().stdout(predicate::str::contains("clean"));

    sd(p, &["branch", "feat"]).success();
    sd(p, &["branch"]).success().stdout(predicate::str::contains("* main").and(predicate::str::contains("feat")));
    sd(p, &["checkout", "feat"]).success();
    std::fs::write(p.join("b.txt"), "feature\n").unwrap();
    sd(p, &["diff"]).success().stdout(predicate::str::contains("+feature"));
    sd(p, &["commit", "-m", "add b"]).success();

    sd(p, &["checkout", "main"]).success();
    assert!(!p.join("b.txt").exists());
    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    sd(p, &["diff"]).success().stdout(predicate::str::contains("+four"));
    sd(p, &["commit", "-m", "edit a"]).success();

    sd(p, &["merge", "feat"]).success();
    assert_eq!(std::fs::read_to_string(p.join("b.txt")).unwrap(), "feature\n");
    let log_out = sd(p, &["log", "--oneline"])
        .success()
        .stdout(
            predicate::str::contains("add b").and(predicate::str::contains("edit a")).and(predicate::str::contains("init")),
        )
        .get_output()
        .stdout
        .clone();
    sd(p, &["log", "-n", "1"]).success().stdout(predicate::str::contains("commit "));

    let log_str = String::from_utf8(log_out).unwrap();
    let init_hash = log_str
        .lines()
        .find(|line| line.ends_with(" init"))
        .and_then(|line| line.split_whitespace().next())
        .unwrap();
    assert_eq!(init_hash.len(), 7);
    sd(p, &["checkout", init_hash]).success();
    sd(p, &["status"]).success().stdout(predicate::str::contains("HEAD detached"));
    assert!(!p.join("b.txt").exists());
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "one\ntwo\nthree\n");
}

#[test]
fn cli_reports_errors_with_exit_code_1_and_merge_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["status"]).failure().code(1).stderr(predicate::str::contains("error:"));
    sd(p, &["init"]).success();
    std::fs::write(p.join("f.txt"), "a\nb\nc\n").unwrap();
    sd(p, &["commit", "-m", "base"]).success();
    sd(p, &["checkout", "-b", "other"]).success();
    std::fs::write(p.join("f.txt"), "a\nX\nc\n").unwrap();
    sd(p, &["commit", "-m", "other"]).success();
    sd(p, &["checkout", "main"]).success();
    std::fs::write(p.join("f.txt"), "a\nY\nc\n").unwrap();
    sd(p, &["commit", "-m", "main"]).success();

    sd(p, &["merge", "other"]).failure().code(1).stdout(predicate::str::contains("CONFLICT"));
    assert!(std::fs::read_to_string(p.join("f.txt")).unwrap().contains("<<<<<<<"));
    sd(p, &["commit", "-m", "blocked"]).failure().code(1);
    sd(p, &["status"]).success().stdout(predicate::str::contains("sd resolve"));
    std::fs::write(p.join("f.txt"), "a\nZ\nc\n").unwrap();
    sd(p, &["resolve", "f.txt"]).success();
    sd(p, &["commit", "-m", "resolved"]).success();
    sd(p, &["--help"]).success().stdout(predicate::str::contains("doctor").and(predicate::str::contains("clone")));
}

#[test]
fn cli_draft_workflow_commit_amend_uncommit_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["init"]).success();
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    sd(p, &["status"]).success().stdout(predicate::str::contains("new file:   a.txt"));
    sd(p, &["commit", "-m", "one"]).success();
    sd(p, &["status"]).success().stdout(predicate::str::contains("clean").and(predicate::str::contains("1 draft")));

    std::fs::write(p.join("b.txt"), "b\n").unwrap();
    sd(p, &["amend"]).success();
    sd(p, &["drafts"]).success().stdout(predicate::str::contains("] one").count(1));
    sd(p, &["amend", "-m", "uno"]).success();
    sd(p, &["log", "--oneline"]).success().stdout(predicate::str::contains("uno").and(predicate::str::contains("[draft]")));

    std::fs::write(p.join("c.txt"), "c\n").unwrap();
    sd(p, &["commit", "-m", "two"]).success();
    sd(p, &["uncommit"]).success();
    sd(p, &["status"]).success().stdout(predicate::str::contains("new file:   c.txt"));
    sd(p, &["drafts"]).success().stdout(predicate::str::contains("uno").and(predicate::str::contains("two").not()));

    sd(p, &["add", "c.txt"]).failure();
    sd(p, &["push"]).failure();
    sd(p, &["publish", "-m", "x"]).failure().code(1);
}

#[test]
fn cli_restore_and_merge_abort() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["init"]).success();
    std::fs::write(p.join("a.txt"), "one\n").unwrap();
    std::fs::create_dir_all(p.join("dir")).unwrap();
    std::fs::write(p.join("dir").join("b.txt"), "two\n").unwrap();
    sd(p, &["commit", "-m", "base"]).success();

    // Mutate a.txt, delete dir/b.txt, add untracked u.txt
    std::fs::write(p.join("a.txt"), "dirty a\n").unwrap();
    std::fs::remove_file(p.join("dir").join("b.txt")).unwrap();
    std::fs::write(p.join("u.txt"), "untracked\n").unwrap();

    // CLI argument validation
    sd(p, &["restore"]).failure();
    sd(p, &["restore", "--all", "a.txt"]).failure();

    // `sd restore <file>` restores only a.txt
    sd(p, &["restore", "a.txt"]).success();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "one\n");
    assert!(!p.join("dir").join("b.txt").exists());
    assert_eq!(std::fs::read_to_string(p.join("u.txt")).unwrap(), "untracked\n");

    // `sd restore --all` restores all tracked files while keeping untracked u.txt
    std::fs::write(p.join("a.txt"), "dirty a2\n").unwrap();
    sd(p, &["restore", "--all"]).success();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "one\n");
    assert_eq!(std::fs::read_to_string(p.join("dir").join("b.txt")).unwrap(), "two\n");
    assert_eq!(std::fs::read_to_string(p.join("u.txt")).unwrap(), "untracked\n");
    std::fs::remove_file(p.join("u.txt")).unwrap();

    // Conflicted merge + `sd merge --abort`
    sd(p, &["checkout", "-b", "other"]).success();
    std::fs::write(p.join("a.txt"), "other\n").unwrap();
    std::fs::write(p.join("remote_only.txt"), "remote\n").unwrap();
    sd(p, &["commit", "-m", "other"]).success();

    sd(p, &["checkout", "main"]).success();
    std::fs::write(p.join("a.txt"), "main\n").unwrap();
    sd(p, &["commit", "-m", "main"]).success();

    // Keep an unrelated dirty edit on dir/b.txt and an untracked file u.txt
    std::fs::write(p.join("dir").join("b.txt"), "keep dirty\n").unwrap();
    std::fs::write(p.join("u.txt"), "untracked\n").unwrap();

    sd(p, &["merge", "other"])
        .failure()
        .code(1)
        .stdout(predicate::str::contains("CONFLICT"));
    assert!(p.join("remote_only.txt").is_file());

    // `sd restore` is blocked during merge
    sd(p, &["restore", "a.txt"])
        .failure()
        .code(1)
        .stderr(predicate::str::contains("sd merge --abort"));

    // `sd merge --abort` restores a.txt, removes remote_only.txt, preserves dir/b.txt & u.txt
    sd(p, &["merge", "--abort"]).success();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "main\n");
    assert!(!p.join("remote_only.txt").exists());
    assert_eq!(std::fs::read_to_string(p.join("dir").join("b.txt")).unwrap(), "keep dirty\n");
    assert_eq!(std::fs::read_to_string(p.join("u.txt")).unwrap(), "untracked\n");
    sd(p, &["status"])
        .success()
        .stdout(predicate::str::contains("modified:   dir/b.txt").and(predicate::str::contains("new file:   u.txt")));

    // `sd merge --abort` errors when no merge is in progress
    sd(p, &["merge", "--abort"])
        .failure()
        .code(1)
        .stderr(predicate::str::contains("no merge in progress"));
}

#[test]
fn cli_show_and_diff_with_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["init"]).success();

    // 1. Root commit (`a.txt`)
    std::fs::write(p.join("a.txt"), "one\ntwo\n").unwrap();
    sd(p, &["commit", "-m", "root"]).success();

    // Branch `feat` from root before advancing `main` so merge creates a 2-parent merge commit
    sd(p, &["branch", "feat"]).success();

    // 2. Second draft on `main` (`a.txt` edit + `b.txt`)
    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(p.join("b.txt"), "beta\n").unwrap();
    sd(p, &["commit", "-m", "second"]).success();

    // 3. Branch commit + merge into `main`
    sd(p, &["checkout", "feat"]).success();
    std::fs::write(p.join("c.txt"), "gamma\n").unwrap();
    sd(p, &["commit", "-m", "feat c"]).success();

    sd(p, &["checkout", "main"]).success();
    sd(p, &["merge", "feat"]).success();

    let log_out = sd(p, &["log", "--oneline"]).success().get_output().stdout.clone();
    let log_str = String::from_utf8(log_out).unwrap();
    let root_hash = log_str
        .lines()
        .find(|line| line.ends_with(" root"))
        .and_then(|line| line.split_whitespace().next())
        .unwrap();
    assert_eq!(root_hash.len(), 7);

    // `sd show` (default HEAD) prints commit, Merge:, Author:, Date:, message, and diff
    sd(p, &["show"]).success().stdout(
        predicate::str::contains("commit ")
            .and(predicate::str::contains("Merge: "))
            .and(predicate::str::contains("Author: Tester <tester@example.com>"))
            .and(predicate::str::contains("Date:   "))
            .and(predicate::str::contains("Merge commit"))
            .and(predicate::str::contains("+++ b/c.txt"))
            .and(predicate::str::contains("+gamma")),
    );

    // `sd show <7-char-root-hash>` prints root commit diff (`+...`)
    sd(p, &["show", root_hash]).success().stdout(
        predicate::str::contains("commit ")
            .and(predicate::str::contains("Merge: ").not())
            .and(predicate::str::contains("    root"))
            .and(predicate::str::contains("+++ b/a.txt"))
            .and(predicate::str::contains("+one")),
    );

    // Uncommitted edit in working tree
    std::fs::write(p.join("d.txt"), "delta\n").unwrap();

    // `sd diff <7-char-root-hash>` shows cumulative diff between root commit and current working tree
    sd(p, &["diff", root_hash]).success().stdout(
        predicate::str::contains("+three")
            .and(predicate::str::contains("+++ b/b.txt"))
            .and(predicate::str::contains("+beta"))
            .and(predicate::str::contains("+++ b/c.txt"))
            .and(predicate::str::contains("+gamma"))
            .and(predicate::str::contains("+++ b/d.txt"))
            .and(predicate::str::contains("+delta")),
    );

    // `sd diff` (no args) preserves existing HEAD-vs-worktree behavior
    sd(p, &["diff"]).success().stdout(
        predicate::str::contains("+++ b/d.txt")
            .and(predicate::str::contains("+delta"))
            .and(predicate::str::contains("+beta").not())
            .and(predicate::str::contains("+gamma").not()),
    );
}

#[test]
fn cli_config_list_get_set_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["init"]).success();

    sd(p, &["config"]).success().stdout(
        predicate::str::contains("author.name=Tester")
            .and(predicate::str::contains("author.email=tester@example.com"))
            .and(predicate::str::contains("default_branch=main")),
    );
    sd(p, &["config", "list"])
        .success()
        .stdout(predicate::str::contains("author.name=Tester"));
    sd(p, &["config", "get", "author.name"])
        .success()
        .stdout(predicate::str::contains("Tester"));

    sd(p, &["config", "set", "author.name", "Bob"]).success();
    sd(p, &["config", "set", "author.email", "bob@example.com"]).success();
    sd(p, &["config", "set", "default_branch", "trunk"]).success();
    sd(p, &["config", "get", "author.name"])
        .success()
        .stdout(predicate::str::contains("Bob"));
    sd(p, &["config", "get", "author.email"])
        .success()
        .stdout(predicate::str::contains("bob@example.com"));
    sd(p, &["config", "get", "default_branch"])
        .success()
        .stdout(predicate::str::contains("trunk"));

    // Reject empty values, invalid branch names, unset/read-only remote.folder_id, and unknown keys.
    sd(p, &["config", "set", "author.name", ""]).failure().code(1);
    sd(p, &["config", "set", "author.email", "   "]).failure().code(1);
    sd(p, &["config", "set", "default_branch", "bad branch"]).failure().code(1);
    sd(p, &["config", "get", "remote.folder_id"]).failure().code(1);
    sd(p, &["config", "set", "remote.folder_id", "abc"]).failure().code(1);
    sd(p, &["config", "get", "unknown.key"]).failure().code(1);
    sd(p, &["config", "set", "unknown.key", "val"]).failure().code(1);

    // `-a` and `--resume` conflict on `sd publish`.
    sd(p, &["publish", "-a", "--resume"]).failure();
}
