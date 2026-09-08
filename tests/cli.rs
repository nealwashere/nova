//! End-to-end tests that drive the real `nova` binary, mirroring the README
//! walkthrough. These are the proof that the headline features work together.

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use std::fs;
use std::path::Path;
use std::process::Stdio;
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

fn stdout_of(dir: &Path, args: &[&str]) -> String {
    let out = nova(dir).args(args).output().unwrap();
    assert!(out.status.success(), "nova {args:?} failed");
    String::from_utf8(out.stdout).unwrap()
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

#[test]
fn commit_always_can_be_enabled() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();

    nova(p)
        .args(["commit-always", "true"])
        .assert()
        .success()
        .stdout(contains("Commit-always mode is on"));
    assert!(stdout_of(p, &["op", "log"]).contains("enable commit-always"));
}

#[test]
fn commit_always_finalizes_described_snapshots() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    nova(p).args(["commit-always", "true"]).assert().success();

    // An undescribed change keeps being amended in place.
    write(p, "a.txt", "1\n");
    nova(p).arg("status").assert().success();
    write(p, "a.txt", "2\n");
    nova(p).arg("status").assert().success();
    assert_eq!(count(&stdout_of(p, &["log"]), "(no description set)"), 1);

    // Once described, the next snapshot finalizes the change and forks a
    // fresh empty working copy on top of it.
    nova(p).args(["describe", "-m", "first"]).assert().success();
    write(p, "b.txt", "b\n");
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("The working copy is clean."));
    assert!(stdout_of(p, &["op", "log"]).contains("auto-commit"));

    // And again for a second change, giving two immutable commits.
    nova(p)
        .args(["describe", "-m", "second"])
        .assert()
        .success();
    write(p, "c.txt", "c\n");
    nova(p).arg("status").assert().success();

    let log = stdout_of(p, &["log"]);
    assert_eq!(count(&log, "first"), 1);
    assert_eq!(count(&log, "second"), 1);
    // Both descriptions are history; the working copy is a new empty change.
    assert_eq!(count(&log, "(no description set)"), 1);
}

#[test]
fn commit_always_disabled_amends_in_place() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    nova(p).args(["commit-always", "true"]).assert().success();
    nova(p).args(["commit-always", "false"]).assert().success();

    write(p, "a.txt", "1\n");
    nova(p).args(["describe", "-m", "only"]).assert().success();
    write(p, "b.txt", "b\n");
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("A b.txt"));

    let log = stdout_of(p, &["log"]);
    assert_eq!(count(&log, "only"), 1);
    assert_eq!(count(&log, "(no description set)"), 0);
}

#[test]
fn toggling_commit_always_is_undoable() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    nova(p).args(["commit-always", "true"]).assert().success();

    nova(p)
        .arg("undo")
        .assert()
        .success()
        .stdout(contains("enable commit-always"));

    // With the toggle undone we are back to amending the working copy.
    write(p, "a.txt", "1\n");
    nova(p).args(["describe", "-m", "kept"]).assert().success();
    write(p, "b.txt", "b\n");
    nova(p).arg("status").assert().success();
    let log = stdout_of(p, &["log"]);
    assert_eq!(count(&log, "kept"), 1);
    assert_eq!(count(&log, "(no description set)"), 0);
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

#[test]
fn dirty_state_survives_switch_and_undo() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "f", "base\n");
    nova(p).args(["commit", "-m", "base"]).assert().success();
    write(p, "f", "dirty\n");
    nova(p).args(["new", "root"]).assert().success();
    assert!(!p.join("f").exists());
    nova(p).arg("undo").assert().success();
    assert_eq!(read(p, "f"), "dirty\n");
}

#[test]
fn dirty_state_before_undo_is_recoverable() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "f", "committed\n");
    nova(p).args(["commit", "-m", "base"]).assert().success();
    write(p, "f", "dirty\n");
    nova(p).arg("undo").assert().success();
    assert_eq!(read(p, "f"), "committed\n");

    let output = nova(p).args(["op", "log"]).output().unwrap();
    let log = String::from_utf8(output.stdout).unwrap();
    let snapshot = log
        .lines()
        .find(|line| line.split_whitespace().nth(2) == Some("snapshot"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap();
    nova(p).args(["op", "restore", snapshot]).assert().success();
    assert_eq!(read(p, "f"), "dirty\n");
}

#[cfg(unix)]
#[test]
fn checkout_does_not_follow_working_copy_symlinks() {
    use std::os::unix::fs::symlink;

    let d = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "f", "one\n");
    nova(p).args(["commit", "-m", "one"]).assert().success();
    write(p, "f", "two\n");
    nova(p).args(["commit", "-m", "two"]).assert().success();
    write(outside.path(), "victim", "outside\n");
    fs::remove_file(p.join("f")).unwrap();
    symlink(outside.path().join("victim"), p.join("f")).unwrap();

    nova(p).arg("undo").assert().success();
    assert_eq!(read(outside.path(), "victim"), "outside\n");
    assert!(
        !fs::symlink_metadata(p.join("f"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn checkout_refuses_untracked_symlink_parent() {
    use std::os::unix::fs::symlink;

    let d = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    fs::create_dir(p.join("dir")).unwrap();
    write(&p.join("dir"), "file", "tracked\n");
    nova(p).args(["commit", "-m", "nested"]).assert().success();
    nova(p)
        .args(["branch", "create", "nested", "@-"])
        .assert()
        .success();
    nova(p).args(["new", "root"]).assert().success();
    write(p, ".novaignore", "dir\n");
    write(outside.path(), "victim", "outside\n");
    symlink(outside.path(), p.join("dir")).unwrap();

    nova(p)
        .args(["new", "nested"])
        .assert()
        .failure()
        .stderr(contains("untracked parent"));
    assert!(
        fs::symlink_metadata(p.join("dir"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(read(outside.path(), "victim"), "outside\n");
}

#[cfg(unix)]
#[test]
fn executable_symlink_and_non_utf8_paths_roundtrip() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "run", "#!/bin/sh\n");
    let mut permissions = fs::metadata(p.join("run")).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(p.join("run"), permissions).unwrap();
    symlink("run", p.join("link")).unwrap();
    let odd = OsString::from_vec(b"odd-\xff".to_vec());
    fs::write(p.join(&odd), b"odd\n").unwrap();
    nova(p)
        .args(["commit", "-m", "special files"])
        .assert()
        .success();
    nova(p)
        .args(["branch", "create", "saved", "@-"])
        .assert()
        .success();
    nova(p).args(["new", "root"]).assert().success();
    nova(p).args(["new", "saved"]).assert().success();

    assert_ne!(
        fs::metadata(p.join("run")).unwrap().permissions().mode() & 0o111,
        0
    );
    assert_eq!(fs::read_link(p.join("link")).unwrap(), Path::new("run"));
    assert_eq!(fs::read(p.join(odd)).unwrap(), b"odd\n");
}

#[test]
fn checkout_handles_file_directory_transitions() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "a", "flat\n");
    nova(p).args(["commit", "-m", "flat"]).assert().success();
    nova(p)
        .args(["branch", "create", "flat", "@-"])
        .assert()
        .success();
    nova(p).args(["new", "root"]).assert().success();
    fs::create_dir(p.join("a")).unwrap();
    write(&p.join("a"), "b", "nested\n");
    nova(p).args(["commit", "-m", "nested"]).assert().success();
    nova(p)
        .args(["branch", "create", "nested", "@-"])
        .assert()
        .success();

    nova(p).args(["new", "flat"]).assert().success();
    assert_eq!(read(p, "a"), "flat\n");
    nova(p).args(["new", "nested"]).assert().success();
    assert_eq!(read(&p.join("a"), "b"), "nested\n");
}

#[test]
fn ignored_tracked_files_remain_tracked_and_untracked_collisions_are_refused() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "tracked", "one\n");
    nova(p).args(["commit", "-m", "tracked"]).assert().success();
    nova(p)
        .args(["branch", "create", "has-file", "@-"])
        .assert()
        .success();
    write(p, ".novaignore", "tracked\n");
    write(p, "tracked", "two\n");
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("M tracked"));

    nova(p).args(["new", "root"]).assert().success();
    write(p, ".novaignore", "tracked\n");
    write(p, "tracked", "untracked\n");
    nova(p)
        .args(["new", "has-file"])
        .assert()
        .failure()
        .stderr(contains("untracked"));
    assert_eq!(read(p, "tracked"), "untracked\n");
}

#[test]
fn rebase_rejects_descendant_destination() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "f", "one\n");
    nova(p).args(["commit", "-m", "one"]).assert().success();
    nova(p)
        .args(["branch", "create", "one", "@-"])
        .assert()
        .success();
    write(p, "f", "two\n");
    nova(p).args(["commit", "-m", "two"]).assert().success();
    nova(p)
        .args(["rebase", "-r", "one", "-d", "@-"])
        .assert()
        .failure()
        .stderr(contains("descendant"));
}

#[test]
fn concurrent_commands_are_serialized() {
    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    write(p, "f", "content\n");

    let mut children = Vec::new();
    for _ in 0..8 {
        children.push(
            std::process::Command::new(env!("CARGO_BIN_EXE_nova"))
                .arg("status")
                .current_dir(p)
                .env("NOVA_AUTHOR", "tester")
                .env("NOVA_TIMESTAMP", "1000000000")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    nova(p)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("A f"));
}

#[test]
fn ambiguous_operation_prefix_is_rejected() {
    use std::collections::HashMap;

    let d = TempDir::new().unwrap();
    let p = d.path();
    nova(p).arg("init").assert().success();
    for index in 0..20 {
        nova(p)
            .args(["describe", "-m", &format!("message {index}")])
            .assert()
            .success();
    }
    let output = nova(p).args(["op", "log"]).output().unwrap();
    let log = String::from_utf8(output.stdout).unwrap();
    let mut counts = HashMap::new();
    for line in log.lines() {
        let mut fields = line.split_whitespace();
        if matches!(fields.next(), Some("@" | "o"))
            && let Some(id) = fields.next()
        {
            *counts.entry(&id[..1]).or_insert(0) += 1;
        }
    }
    let prefix = counts.into_iter().find(|(_, count)| *count > 1).unwrap().0;
    nova(p)
        .args(["op", "restore", prefix])
        .assert()
        .failure()
        .stderr(contains("ambiguous"));
}
