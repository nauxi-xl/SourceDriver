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
    sd(p, &["add", "."]).success();
    sd(p, &["commit", "-m", "init"]).success();
    sd(p, &["status"]).success().stdout(predicate::str::contains("clean"));

    sd(p, &["branch", "feat"]).success();
    sd(p, &["branch"]).success().stdout(predicate::str::contains("* main").and(predicate::str::contains("feat")));
    sd(p, &["checkout", "feat"]).success();
    std::fs::write(p.join("b.txt"), "feature\n").unwrap();
    sd(p, &["add", "b.txt"]).success();
    sd(p, &["diff", "--staged"]).success().stdout(predicate::str::contains("b.txt"));
    sd(p, &["commit", "-m", "add b"]).success();

    sd(p, &["checkout", "main"]).success();
    assert!(!p.join("b.txt").exists());
    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    sd(p, &["diff"]).success().stdout(predicate::str::contains("+four"));
    sd(p, &["add", "a.txt"]).success();
    sd(p, &["commit", "-m", "edit a"]).success();

    sd(p, &["merge", "feat"]).success();
    assert_eq!(std::fs::read_to_string(p.join("b.txt")).unwrap(), "feature\n");
    sd(p, &["log", "--oneline"]).success().stdout(
        predicate::str::contains("add b").and(predicate::str::contains("edit a")).and(predicate::str::contains("init")),
    );
    sd(p, &["log", "-n", "1"]).success().stdout(predicate::str::contains("commit "));
}

#[test]
fn cli_reports_errors_with_exit_code_1_and_merge_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    sd(p, &["status"]).failure().code(1).stderr(predicate::str::contains("error:"));
    sd(p, &["init"]).success();
    std::fs::write(p.join("f.txt"), "a\nb\nc\n").unwrap();
    sd(p, &["add", "."]).success();
    sd(p, &["commit", "-m", "base"]).success();
    sd(p, &["checkout", "-b", "other"]).success();
    std::fs::write(p.join("f.txt"), "a\nX\nc\n").unwrap();
    sd(p, &["add", "f.txt"]).success();
    sd(p, &["commit", "-m", "other"]).success();
    sd(p, &["checkout", "main"]).success();
    std::fs::write(p.join("f.txt"), "a\nY\nc\n").unwrap();
    sd(p, &["add", "f.txt"]).success();
    sd(p, &["commit", "-m", "main"]).success();

    sd(p, &["merge", "other"]).failure().code(1).stdout(predicate::str::contains("CONFLICT"));
    assert!(std::fs::read_to_string(p.join("f.txt")).unwrap().contains("<<<<<<<"));
    sd(p, &["commit", "-m", "blocked"]).failure().code(1);
    std::fs::write(p.join("f.txt"), "a\nZ\nc\n").unwrap();
    sd(p, &["add", "f.txt"]).success();
    sd(p, &["commit", "-m", "resolved"]).success();
    sd(p, &["--help"]).success().stdout(predicate::str::contains("doctor").and(predicate::str::contains("clone")));
}
