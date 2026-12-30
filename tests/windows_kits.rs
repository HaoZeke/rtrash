//! `rtrash kits --trash` on Windows.
#![cfg(windows)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;

fn git(dir: &Path, args: &[&str]) {
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    for who in ["AUTHOR", "COMMITTER"] {
        c.env(format!("GIT_{who}_NAME"), "Kit Test")
            .env(format!("GIT_{who}_EMAIL"), "kit@test.invalid");
    }
    let out = c
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
}

/// The retention budget of put must not delete what an earlier put moved.
#[test]
fn a_moved_kit_trims_no_other_bin_entry() {
    if !common::have_git() {
        return;
    }
    let home = common::scratch_dir("wkits", "budget");
    let (remotes, dir) = (home.join("remotes"), home.join("staged"));
    let (hub, kit) = (remotes.join("hub.git"), dir.join("kit"));
    for path in [&hub, &kit] {
        fs::create_dir_all(path).unwrap();
    }
    git(&hub, &["init", "-q", "--bare", "-b", "main"]);
    git(&hub, &["config", "uploadpack.allowFilter", "true"]);
    git(&kit, &["init", "-q", "-b", "main"]);
    fs::write(kit.join("a.txt"), "one\n").unwrap();
    git(&kit, &["add", "a.txt"]);
    git(&kit, &["commit", "-q", "-m", "Change a.txt"]);
    git(&kit, &["remote", "add", "origin", hub.to_str().unwrap()]);
    git(&kit, &["push", "-q", "origin", "main"]);
    let older = home.join("older.txt");
    fs::write(&older, "old\n").unwrap();
    let run = |args: &[&str]| {
        let out = common::rtrash(&home)
            .env("RTRASH_TEST_KITS_REMOTES", &remotes)
            .env("RTRASH_TEST_STORES", home.join("stores"))
            .env("RTRASH_MAX_SIZE", if args[0] == "kits" { "1" } else { "" })
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{args:?}: {text}{err}");
        text
    };
    run(&["put", "--in-use=ignore", older.to_str().unwrap()]);
    let state = format!("--state-dir={}", home.join("state").display());
    let dir = dir.to_str().unwrap();
    run(&["kits", "--older-than=0s", "--trash", &state, dir]);
    assert!(!kit.exists());
    let left = run(&["list"]);
    assert!(left.contains("older.txt"), "{left}");
    let _ = fs::remove_dir_all(&home);
}

/// A DIR to stage in, a state directory and a live remote with one commit.
struct Stage {
    home: PathBuf,
    hub: PathBuf,
    dir: PathBuf,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// Write `text` to `path` with a last write time of an hour ago, so that the
/// index of git is newer.
fn write_old(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    file.set_modified(hour_ago).unwrap();
}

/// Write `text`, as long as what `path` has, and put the last write time back.
fn rewrite(path: &Path, text: &str) {
    std::thread::sleep(Duration::from_millis(50));
    let before = fs::metadata(path).unwrap();
    fs::write(path, text).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(before.modified().unwrap()).unwrap();
    drop(file);
    let after = fs::metadata(path).unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

impl Stage {
    fn new(tag: &str) -> Stage {
        let home = common::scratch_dir("wkits", tag);
        let (hub, dir) = (home.join("remotes").join("hub.git"), home.join("staged"));
        for path in [&hub, &dir] {
            fs::create_dir_all(path).unwrap();
        }
        git(&hub, &["init", "-q", "--bare", "-b", "main"]);
        git(&hub, &["config", "uploadpack.allowFilter", "true"]);
        let seed = home.join("seed");
        fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        fs::write(seed.join("a.txt"), "one\n").unwrap();
        git(&seed, &["add", "a.txt"]);
        git(&seed, &["commit", "-q", "-m", "one"]);
        git(&seed, &["push", "-q", hub.to_str().unwrap(), "main"]);
        Stage { home, hub, dir }
    }

    /// A clone below DIR.
    fn kit(&self, name: &str) -> PathBuf {
        let kit = self.dir.join(name);
        // git doubles a backslash in a config, and such a URL keeps no verdict.
        let hub = self.hub.to_str().unwrap().replace('\\', "/");
        git(&self.home, &["clone", "-q", &hub, kit.to_str().unwrap()]);
        write_old(&kit.join("a.txt"), "one\n");
        git(&kit, &["update-index", "--refresh"]);
        kit
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = common::rtrash(&self.home);
        c.env("RTRASH_TEST_KITS_REMOTES", self.home.join("remotes"))
            .env("RTRASH_TEST_STORES", self.home.join("stores"))
            .env("RTRASH_MAX_SIZE", "")
            .args(["kits", "--json", "--older-than=0s"])
            .arg(format!("--state-dir={}", self.home.join("state").display()))
            .args(args)
            .arg(&self.dir);
        c
    }

    fn run(&self, args: &[&str]) -> Report {
        Report::of(&self.command(args).output().unwrap())
    }
}

struct Report(Value);

impl Report {
    fn of(out: &Output) -> Report {
        let err = common::stderr_text(out);
        Report(serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {err}")))
    }

    /// Whether the kit `name` is safe, whether its verdict is of an earlier
    /// run, and the codes of its reasons.
    fn kit(&self, name: &str) -> (bool, bool, Vec<&str>) {
        let kits = self.0["kits"].as_array().unwrap();
        let path = |k: &Value| PathBuf::from(k["path"].as_str().unwrap());
        let kit = kits.iter().find(|k| path(k).ends_with(name)).unwrap();
        let reasons = kit["reasons"].as_array().unwrap().iter();
        let codes = reasons.map(|r| r["code"].as_str().unwrap()).collect();
        (kit["verdict"] == "safe", kit["cached"] == true, codes)
    }
}

#[test]
fn an_edit_that_puts_the_write_time_back_is_seen() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("edit");
    let (edited, same) = (stage.kit("edited"), stage.kit("same"));
    // A linked work tree has an index of its own.
    let linked = stage.dir.join("linked");
    fs::create_dir(&linked).unwrap();
    stage.kit("linked/repo");
    let tree = linked.join("tree");
    let add = ["worktree", "add", "-q", "--detach", tree.to_str().unwrap()];
    git(&linked.join("repo"), &add);
    write_old(&tree.join("a.txt"), "one\n");
    git(&tree, &["update-index", "--refresh"]);

    for kept in [false, true] {
        let all = stage.run(&[]);
        for name in ["edited", "same", "linked"] {
            assert_eq!(all.kit(name), (true, kept, vec![]), "{name}: {:#}", all.0);
        }
    }
    let index = fs::read(edited.join(".git").join("index")).unwrap();
    rewrite(&edited.join("a.txt"), "two\n");
    rewrite(&tree.join("a.txt"), "two\n");
    for args in [&[][..], &["--trash"]] {
        let all = stage.run(args);
        for name in ["edited", "linked"] {
            let (safe, _, codes) = all.kit(name);
            assert_eq!((safe, codes), (false, vec!["uncommitted"]), "{name}");
        }
        assert_eq!(all.kit("same"), (true, true, vec![]), "{:#}", all.0);
    }
    assert!(edited.exists() && linked.exists() && !same.exists());
    let after = fs::read(edited.join(".git").join("index")).unwrap();
    assert_eq!(after, index);
}

#[test]
fn an_edit_right_before_the_move_keeps_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("late");
    let (edited, same) = (stage.kit("edited"), stage.kit("same"));
    let mark = stage.home.join("mark");
    let run = stage
        .command(&["--trash"])
        .env("RTRASH_TEST_KITS_PAUSE", format!("move={}", mark.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..3000 {
        if mark.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(mark.exists(), "the run never came to its pause");
    rewrite(&edited.join("a.txt"), "two\n");
    fs::remove_file(&mark).unwrap();
    let all = Report::of(&run.wait_with_output().unwrap());
    let (safe, _, codes) = all.kit("edited");
    assert_eq!((safe, codes), (false, vec!["changed"]), "{:#}", all.0);
    assert!(edited.exists() && !same.exists(), "{:#}", all.0);
}

/// The fingerprint has the change time of the junction and not of its target.
#[test]
fn a_change_behind_a_junction_leaves_the_verdict() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("junction");
    let kit = stage.kit("kit");
    let target = stage.home.join("target");
    fs::create_dir(&target).unwrap();
    if let Err(e) = common::mklink_junction(&kit.join("link"), &target) {
        common::skip(&format!("mklink made no junction: {e}"));
        return;
    }
    assert!(!stage.run(&[]).kit("kit").1);
    std::thread::sleep(Duration::from_millis(50));
    fs::write(target.join("new"), "").unwrap();
    assert!(stage.run(&[]).kit("kit").1);
}

/// Git for Windows sets `core.autocrlf` in the system config.
#[test]
fn line_endings_of_the_system_config_are_no_edit() {
    if !common::have_git() {
        return;
    }
    let mut c = Command::new("git");
    c.args(["config", "--system", "--get", "core.autocrlf"]);
    if c.output().unwrap().stdout.trim_ascii() != b"true" {
        common::skip("the system config of git has no core.autocrlf=true; skipping");
        return;
    }
    let stage = Stage::new("endings");
    let kit = stage.kit("kit");
    write_old(&kit.join("a.txt"), "one\r\n");
    git(&kit, &["-c", "core.autocrlf=true", "add", "a.txt"]);
    let all = stage.run(&[]);
    assert_eq!(all.kit("kit"), (true, false, vec![]), "{:#}", all.0);
}
