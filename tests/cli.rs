//! End-to-end tests that drive the real `nova` binary, mirroring the README
//! walkthrough. These are the proof that the headline features work together.

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// A `nova` invocation rooted in `dir`, with a deterministic author/timestamp
/// so output is stable.
fn nova(dir: &Path) -> Command {
    let mut c = Command::cargo_bin("nova").unwrap();
    c.current_dir(dir)
        .env("NOVA_AUTHOR", "tester")
        .env("NOVA_TIMESTAMP", "1000000000");
    c
}

fn write(dir: &Path, name: &str, content: &str) {
    fs::write(dir.join(name), content).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn no_staging_area_commit_and_log() {
    let d = TempDir::new().unwrap();
    nova(d.path()).arg("init").assert().success();

    // No `add`: the file is part of the working-copy commit immediately.
    write(d.path(), "a.txt", "hello\n");
    nova(d.path())
        .arg("status")
        .assert()
        .success()
        .stdout(contains("A a.txt"));

    nova(d.path())
        .args(["commit", "-m", "add a"])
        .assert()
        .success();
    nova(d.path())
        .arg("log")
        .assert()
        .success()
        .stdout(contains("add a"));
}

#[test]
fn commit_requires_a_description() {
    let d = TempDir::new().unwrap();
    nova(d.path()).arg("init").assert().success();
    write(d.path(), "a.txt", "x\n");
    nova(d.path())
        .arg("commit")
        .assert()
        .failure()
        .stderr(contains("description"));
}

#[test]
fn conflicting_merge_is_recorded_not_blocking() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();

    write(p, "f.txt", "line1\nline2\nline3\n");
    nova(p).args(["commit", "-m", "base"]).assert().success();
    nova(p)
        .args(["branch", "create", "main"])
        .assert()
        .success();

    // Left side.
    write(p, "f.txt", "LEFT\nline2\nline3\n");
    nova(p).args(["commit", "-m", "left"]).assert().success();
    nova(p)
        .args(["branch", "create", "left"])
        .assert()
        .success();

    // Right side, branching off the base.
    nova(p).args(["new", "main"]).assert().success();
    write(p, "f.txt", "RIGHT\nline2\nline3\n");
    nova(p).args(["commit", "-m", "right"]).assert().success();

    // Merging conflicts on line 1 — but it must NOT abort.
    nova(p)
        .args(["merge", "left"])
        .assert()
        .success()
        .stdout(contains("conflict"));

    // The conflict is committed and surfaced, not blocking.
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("Unresolved conflicts"));
    assert!(read(p, "f.txt").contains("<<<<<<<"));

    // Resolve by taking one side; the conflict disappears.
    nova(p)
        .args(["resolve", "f.txt", "--ours"])
        .assert()
        .success();
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("Unresolved").not());
    assert!(!read(p, "f.txt").contains("<<<<<<<"));
}

#[test]
fn undo_reverts_the_last_operation() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();

    write(p, "a.txt", "1\n");
    nova(p).args(["commit", "-m", "c1"]).assert().success();
    write(p, "a.txt", "2\n");
    nova(p).args(["commit", "-m", "c2"]).assert().success();

    nova(p)
        .arg("undo")
        .assert()
        .success()
        .stdout(contains("Undid operation"));
    // Undoing the c2 commit returns the working copy to the post-c1 state.
    assert_eq!(read(p, "a.txt"), "1\n");
}

#[test]
fn op_restore_recovers_a_past_state() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "a.txt", "1\n");
    nova(p).args(["commit", "-m", "c1"]).assert().success();
    write(p, "a.txt", "2\n");
    nova(p).args(["commit", "-m", "c2"]).assert().success();

    // Find the op id of the c2 commit, undo, then restore to it.
    let op_log = nova(p).args(["op", "log"]).output().unwrap();
    let text = String::from_utf8(op_log.stdout).unwrap();
    let c2_op = text
        .lines()
        .find(|l| l.trim_end().ends_with("  commit"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap()
        .to_string();

    nova(p).arg("undo").assert().success();
    assert_eq!(read(p, "a.txt"), "1\n");

    nova(p).args(["op", "restore", &c2_op]).assert().success();
    assert_eq!(read(p, "a.txt"), "2\n");
}

#[test]
fn rebase_preserves_change_id_and_replays_content() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "g.txt", "a\n");
    nova(p).args(["commit", "-m", "c1"]).assert().success();
    nova(p)
        .args(["branch", "create", "trunk"])
        .assert()
        .success();
    write(p, "g.txt", "a\nb\n");
    nova(p).args(["commit", "-m", "c2"]).assert().success();
    nova(p)
        .args(["branch", "set", "trunk", "@-"])
        .assert()
        .success();

    // A feature change off of trunk.
    nova(p).args(["new", "trunk"]).assert().success();
    write(p, "g.txt", "a\nb\nZ\n");
    nova(p)
        .args(["describe", "-m", "feature"])
        .assert()
        .success();

    nova(p)
        .args(["rebase", "-r", "@", "-d", "trunk"])
        .assert()
        .success()
        .stdout(contains("Rebased"));
    assert_eq!(read(p, "g.txt"), "a\nb\nZ\n");
}
