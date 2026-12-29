//! `rtrash kits --trash` on Windows.
#![cfg(windows)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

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
