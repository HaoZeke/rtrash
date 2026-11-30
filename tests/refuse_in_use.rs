//! `--refuse-in-use` on rm and empty, with a live holder.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Hold(Child);

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Hold {
    fn pid(&self) -> u32 {
        self.0.id()
    }
}

fn hold_file(path: &Path) -> Hold {
    let file = File::open(path).unwrap();
    let child = Command::new("sleep").arg("60").stdin(file).spawn().unwrap();
    Hold(child)
}

fn hold_cwd(dir: &Path) -> Hold {
    let child = Command::new("sleep")
        .arg("60")
        .current_dir(dir)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    Hold(child)
}

fn home(tag: &str) -> (PathBuf, PathBuf) {
    let root = fs::canonicalize(common::scratch_dir("inuse", tag)).unwrap();
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    (root, work)
}

fn put(root: &Path, work: &Path, name: &str) {
    let out = common::rtrash(root)
        .current_dir(work)
        .args(["put", "-r", name])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "put: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn payload(root: &Path) -> PathBuf {
    let files = root.join("xdg/Trash/files");
    let mut names: Vec<_> = fs::read_dir(&files)
        .unwrap_or_else(|e| panic!("no trash files ({files:?}): {e}"))
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    names.pop().unwrap()
}

fn run(root: &Path, work: &Path, args: &[&str]) -> std::process::Output {
    common::rtrash(root)
        .current_dir(work)
        .args(args)
        .output()
        .unwrap()
}

fn go(root: &Path, work: &Path, args: &[String]) -> std::process::Output {
    let v: Vec<&str> = args.iter().map(String::as_str).collect();
    run(root, work, &v)
}

fn both(out: &std::process::Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), text(out))
}

fn held_note(tag: &str) -> (PathBuf, PathBuf, PathBuf, Hold) {
    let (root, work) = home(tag);
    fs::write(work.join("note"), b"note").unwrap();
    put(&root, &work, "note");
    let pay = payload(&root);
    let hold = hold_file(&pay);
    (root, work, pay, hold)
}

fn refuse_args(cmd: &str, extra: &[&str], origin: Option<&str>) -> Vec<String> {
    let mut args = vec![cmd.to_string()];
    args.extend(extra.iter().map(|s| (*s).to_string()));
    args.extend(
        ["--plain", "--all", "--home-only", "--refuse-in-use"]
            .into_iter()
            .map(str::to_string),
    );
    if cmd == "rm" {
        args.retain(|a| a != "--plain" && a != "--all");
        args.insert(1, "--yes".into());
    }
    if let Some(o) = origin {
        args.push(o.to_string());
    }
    args
}

#[test]
fn rm_of_a_held_directory_unlinks_nothing_in_it() {
    let (root, work) = home("rmdir");
    let tree = work.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("inside"), b"in").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let hold = hold_cwd(&pay);
    let origin = tree.to_string_lossy().into_owned();
    let args = refuse_args("rm", &[], Some(&origin));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let msg = both(&out);
    assert!(pay.join("inside").exists(), "{msg}");
    assert!(
        msg.contains(&hold.pid().to_string()) && msg.contains("cwd"),
        "{msg}"
    );
    assert_eq!(out.status.code(), Some(1), "{msg}");
}

#[test]
fn empty_of_a_held_directory_unlinks_nothing_in_it() {
    let (root, work) = home("emptydir");
    let tree = work.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("inside"), b"in").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let hold = hold_cwd(&pay);
    let args = refuse_args("empty", &[], None);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let msg = both(&out);
    assert!(pay.join("inside").exists(), "{msg}");
    assert!(
        msg.contains(&hold.pid().to_string()) && msg.contains("cwd"),
        "{msg}"
    );
    assert_eq!(out.status.code(), Some(1), "{msg}");
}

#[test]
fn rm_dry_run_reports_a_held_file_and_removes_nothing() {
    let (root, work, pay, hold) = held_note("dryrm");
    let origin = work.join("note").to_string_lossy().into_owned();
    let args = refuse_args("rm", &["-n"], Some(&origin));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let msg = both(&out);
    assert!(
        pay.exists() && msg.contains(&hold.pid().to_string()),
        "{msg}"
    );
    assert!(!msg.lines().any(|l| l.trim() == origin), "{msg}");
    assert_eq!(out.status.code(), Some(1), "{msg}");
}

#[test]
fn empty_dry_run_reports_a_held_file_and_removes_nothing() {
    let (root, work, pay, hold) = held_note("dryempty");
    let args = refuse_args("empty", &["-n"], None);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let msg = both(&out);
    assert!(
        pay.exists() && msg.contains(&hold.pid().to_string()),
        "{msg}"
    );
    let origin = work.join("note").to_string_lossy().into_owned();
    let held = pay.to_string_lossy().into_owned();
    assert!(
        !msg.lines().any(|l| {
            l.to_ascii_lowercase().contains("would remove")
                && (l.contains(&origin) || l.contains(&held))
        }),
        "{msg}"
    );
    assert_eq!(out.status.code(), Some(1), "{msg}");
}

fn would_sum(msg: &str) -> String {
    msg.lines()
        .find(|l| l.starts_with("Would remove "))
        .unwrap_or_else(|| panic!("{msg}"))
        .to_string()
}

fn json_num(stdout: &str, key: &str) -> u64 {
    let pat = format!("\"{key}\":");
    let rest = stdout
        .split(&pat)
        .nth(1)
        .unwrap_or_else(|| panic!("{stdout}"));
    rest.split([',', '}'])
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|_| panic!("{stdout}"))
}

#[test]
fn empty_dry_run_max_size_does_not_check_open_files() {
    let (root, work, pay, _hold) = held_note("maxsz");
    let out = go(
        &root,
        &work,
        &refuse_args("empty", &["-n", "--max-size=1"], None),
    );
    let msg = both(&out);
    assert!(pay.exists(), "{msg}");
    assert!(msg.contains("does not check open files"), "{msg}");
    assert!(msg.contains("a real run still refuses them"), "{msg}");
    assert!(!msg.to_ascii_lowercase().contains("would remove"), "{msg}");
    assert_eq!(out.status.code(), Some(2), "{msg}");
}

#[test]
fn empty_dry_run_until_free_does_not_check_open_files() {
    let (root, work, pay, _hold) = held_note("ufree");
    let out = go(
        &root,
        &work,
        &refuse_args("empty", &["-n", "--until-free=1T"], None),
    );
    let msg = both(&out);
    assert!(pay.exists(), "{msg}");
    assert!(msg.contains("does not check open files"), "{msg}");
    assert!(msg.contains("a real run still refuses them"), "{msg}");
    assert!(!msg.to_ascii_lowercase().contains("would remove"), "{msg}");
    assert_eq!(out.status.code(), Some(2), "{msg}");
}

#[test]
fn empty_dry_run_totals_skip_a_held_item_and_its_record() {
    let (root, work, pay, _hold) = held_note("tot0");
    let out = go(&root, &work, &refuse_args("empty", &["-n"], None));
    let msg = both(&out);
    assert!(
        msg.contains("Would remove 0 items (0 B, approximately reclaimable)"),
        "{msg}"
    );
    assert!(pay.exists(), "{msg}");
    let jout = go(&root, &work, &refuse_args("empty", &["-n", "--json"], None));
    let js = String::from_utf8_lossy(&jout.stdout);
    assert_eq!(json_num(&js, "removed"), 0, "{js} {}", text(&jout));
    assert_eq!(json_num(&js, "bytes"), 0, "{js}");

    let (root, work) = home("tot1");
    fs::write(work.join("free"), b"free-bytes").unwrap();
    put(&root, &work, "free");
    let mut plain = vec!["empty".into(), "-n".into()];
    plain.extend(["--plain", "--all", "--home-only"].map(str::to_string));
    let alone = go(&root, &work, &plain);
    let alone_text = both(&alone);
    let alone_sum = would_sum(&alone_text);
    plain.insert(2, "--json".into());
    let alone_j = go(&root, &work, &plain);
    let alone_js = String::from_utf8_lossy(&alone_j.stdout).into_owned();
    let free_bytes = json_num(&alone_js, "bytes");
    assert!(free_bytes > 0, "{alone_js}");
    assert_eq!(json_num(&alone_js, "removed"), 1, "{alone_js}");
    let free_pay = payload(&root);
    fs::write(work.join("note"), b"note").unwrap();
    put(&root, &work, "note");
    let files = root.join("xdg/Trash/files");
    let note_pay = fs::read_dir(&files)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p != &free_pay)
        .unwrap();
    let _hold = hold_file(&note_pay);
    let both_out = go(&root, &work, &refuse_args("empty", &["-n"], None));
    let both_msg = both(&both_out);
    let both_sum = would_sum(&both_msg);
    assert_eq!(both_sum, alone_sum, "{both_msg}");
    let both_j = go(&root, &work, &refuse_args("empty", &["-n", "--json"], None));
    let both_js = String::from_utf8_lossy(&both_j.stdout);
    assert_eq!(
        json_num(&both_js, "removed"),
        1,
        "{both_js} {}",
        text(&both_j)
    );
    assert_eq!(json_num(&both_js, "bytes"), free_bytes, "{both_js}");
    assert!(free_pay.exists() && note_pay.exists(), "{both_msg}");
}

#[test]
fn empty_verbose_prints_removed_only_after_the_file_is_gone() {
    let (root, work, held, _hold) = held_note("verb");
    fs::write(work.join("gone"), b"gone").unwrap();
    put(&root, &work, "gone");
    let args = refuse_args("empty", &["-v"], None);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let msg = both(&out);
    let kept = work.join("note").to_string_lossy().into_owned();
    assert!(held.exists(), "{msg}");
    assert!(
        msg.lines()
            .any(|l| l.contains("removed") && l.contains("gone")),
        "{msg}"
    );
    assert!(
        !msg.lines()
            .any(|l| l.contains("removed") && l.contains(&kept)),
        "{msg}"
    );
    assert_eq!(out.status.code(), Some(1), "{msg}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_hard_link_of_the_payload_is_refused() {
    let (root, work) = home("link");
    fs::write(work.join("note"), b"note").unwrap();
    put(&root, &work, "note");
    let pay = payload(&root);
    let link = root.join("other-name");
    fs::hard_link(&pay, &link).unwrap();
    let hold = hold_file(&link);
    let origin = work.join("note").to_string_lossy().into_owned();
    let args = refuse_args("rm", &[], Some(&origin));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&root, &work, &args);
    let err = text(&out);
    assert!(
        pay.exists() && err.contains(&hold.pid().to_string()),
        "{err}"
    );
    assert!(!out.status.success(), "{err}");
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_held_file_refuses_its_directory_and_unlinks_nothing_there() {
    let (root, work) = home("held");
    let tree = work.join("tree");
    fs::create_dir_all(tree.join("busy")).unwrap();
    fs::create_dir_all(tree.join("free")).unwrap();
    fs::write(tree.join("busy/held"), b"held").unwrap();
    fs::write(tree.join("busy/spare"), b"spare").unwrap();
    fs::write(tree.join("free/gone"), b"gone").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let _hold = hold_file(&pay.join("busy/held"));
    let origin = tree.to_string_lossy().into_owned();
    let out = run(
        &root,
        &work,
        &["rm", "--yes", "--home-only", "--refuse-in-use", &origin],
    );
    let err = text(&out);
    assert!(pay.join("busy/held").exists(), "{err}");
    assert!(pay.join("busy/spare").exists(), "{err}");
    assert!(!pay.join("free/gone").exists(), "{err}");
    assert!(err.contains("in use by pid"), "{err}");
    assert!(err.contains(&_hold.pid().to_string()), "{err}");
    assert!(err.contains("held"), "{err}");
    assert!(!out.status.success(), "{err}");
}

#[test]
fn a_process_cwd_refuses_that_subdirectory() {
    let (root, work) = home("cwd");
    let tree = work.join("tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    fs::write(tree.join("sub/inner"), b"inner").unwrap();
    fs::write(tree.join("other"), b"other").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let _hold = hold_cwd(&pay.join("sub"));
    let origin = tree.to_string_lossy().into_owned();
    let out = run(
        &root,
        &work,
        &["rm", "--yes", "--home-only", "--refuse-in-use", &origin],
    );
    let err = text(&out);
    assert!(pay.join("sub").exists(), "{err}");
    assert!(pay.join("sub/inner").exists(), "{err}");
    assert!(pay.join("other").exists(), "{err}");
    assert!(err.contains("in use by pid"), "{err}");
    assert!(err.contains(&_hold.pid().to_string()), "{err}");
    assert!(err.contains("cwd"), "{err}");
}

#[test]
fn empty_refuses_a_held_file_when_asked() {
    let (root, work) = home("empty");
    fs::write(work.join("note"), b"note").unwrap();
    put(&root, &work, "note");
    let pay = payload(&root);
    let _hold = hold_file(&pay);
    let out = run(
        &root,
        &work,
        &[
            "empty",
            "--plain",
            "--all",
            "--home-only",
            "--refuse-in-use",
        ],
    );
    let err = text(&out);
    assert!(pay.exists(), "{err}");
    assert!(err.contains("in use by pid"), "{err}");
    assert!(err.contains(&_hold.pid().to_string()), "{err}");
    assert!(!out.status.success(), "{err}");
}

#[cfg(debug_assertions)]
#[test]
fn a_file_opened_after_the_walk_starts_is_still_refused() {
    let (root, work) = home("late");
    let tree = work.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("a"), b"a").unwrap();
    fs::write(tree.join("late"), b"late").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let late = pay.join("late");
    let ready = root.join("ready");
    let go = root.join("go");
    let origin = tree.to_string_lossy().into_owned();
    let mut child = common::rtrash(&root)
        .current_dir(&work)
        .args(["rm", "--yes", "--home-only", "--refuse-in-use", &origin])
        .env("RTRASH_TEST_UNLINK_GATE", "late")
        .env("RTRASH_TEST_UNLINK_READY", &ready)
        .env("RTRASH_TEST_UNLINK_GO", &go)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !ready.exists() && start.elapsed() < Duration::from_secs(15) {
        if child.try_wait().unwrap().is_some() {
            let out = child.wait_with_output().unwrap();
            panic!("rm exited before late: {}", text(&out));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready.exists(), "the unlink hook never reached late");
    let hold = hold_file(&late);
    fs::write(&go, b"1").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = text(&out);
    assert!(late.exists(), "{err}");
    assert!(err.contains("in use by pid"), "{err}");
    assert!(err.contains(&hold.pid().to_string()), "{err}");
}

#[test]
fn without_the_flag_an_open_file_is_removed() {
    let (root, work) = home("off");
    let tree = work.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("held"), b"held").unwrap();
    put(&root, &work, "tree");
    let pay = payload(&root);
    let _hold = hold_file(&pay.join("held"));
    let origin = tree.to_string_lossy().into_owned();
    let out = run(&root, &work, &["rm", "--yes", "--home-only", &origin]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!pay.exists(), "flag off left {}", pay.display());
}
