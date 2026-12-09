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
