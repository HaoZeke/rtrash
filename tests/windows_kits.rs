//! `rtrash kits` is not available on Windows. Each call must refuse before
//! it reads or writes anything.
#![cfg(windows)]

mod common;

use std::fs;

const REFUSAL: &str = "rtrash kits: not available on Windows";

#[test]
fn kits_refuses_every_call_and_changes_nothing() {
    let home = common::scratch_dir("wkits", "refuse");
    let staged = home.join("staged");
    let git_dir = staged.join("kit").join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(staged.join("kit").join("a.txt"), "one\n").unwrap();
    fs::write(staged.join("work.bundle"), "# v2 git bundle\n").unwrap();

    let dir = staged.to_str().unwrap();
    let state_dir = format!("--state-dir={}", home.join("state").display());
    let calls: [&[&str]; 11] = [
        &[],
        &[dir],
        &["--dry-run", dir],
        &["--trash", dir],
        &["--trash", "--purge", dir],
        &["--json", dir],
        &["--older-than=0s", &state_dir, "--trash", dir],
        &["--help"],
        &["--version"],
        &["--no-such-flag"],
        &["--no-such-flag", dir],
    ];
    for args in calls {
        // The home directory holds LOCALAPPDATA, the default place of the
        // state, and the scratch Recycle Bin.
        let out = common::assert_refused_unchanged(&args, &[&home], 1, &[(REFUSAL, 1)], || {
            common::rtrash(&home)
                .current_dir(&staged)
                .arg("kits")
                .args(args)
                .output()
                .unwrap()
        });
        assert_eq!(common::stderr_text(&out).trim_end(), REFUSAL, "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?} wrote to stdout");
    }
    assert!(!common::local_app_data(&home).exists());
    let _ = fs::remove_dir_all(&home);
}
