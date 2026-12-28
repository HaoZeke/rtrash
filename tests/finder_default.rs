//! Plain put, list, restore and empty on the Finder Trash, the macOS
//! default. `RTRASH_MACOS_TRASH=finder` picks it on any Unix, and a stand-in
//! for osascript moves each file into `~/.Trash` as Finder would; the test
//! then writes the Put Back record Finder keeps in `.DS_Store`.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rtrash::ds_store::{self, Record, Value};

struct Box_ {
    root: PathBuf,
}

impl Box_ {
    fn new(tag: &str) -> Self {
        let root = common::scratch_dir("fd", tag);
        fs::create_dir_all(root.join("work")).unwrap();
        let fake = root.join("osascript");
        fs::write(
            &fake,
            "#!/bin/sh\nshift 2\nmkdir -p \"$HOME/.Trash\"\nfor p in \"$@\"; do mv \"$p\" \"$HOME/.Trash/\" || exit 1; done\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        Box_ { root }
    }

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn finder(&self) -> PathBuf {
        self.root.join(".Trash")
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        self.run_as(Path::new(env!("CARGO_BIN_EXE_rtrash")), args, stdin)
    }

    /// `run` with another program, such as a link named trash-restore.
    fn run_as(&self, exe: &Path, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut child = Command::new(exe)
            .args(args)
            .current_dir(self.work())
            .env("HOME", &self.root)
            .env("XDG_DATA_HOME", self.root.join("xdg"))
            .env("XDG_CACHE_HOME", self.root.join(".cache"))
            .env("XDG_CONFIG_HOME", self.root.join(".config"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_OSASCRIPT", self.root.join("osascript"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env_remove("RTRASH_DRM")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// `run` with `envs` set on top, stdin closed.
    fn run_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        common::rtrash_real(common::Real::Finder)
            .args(args)
            .current_dir(self.work())
            .env("HOME", &self.root)
            .env("XDG_DATA_HOME", self.root.join("xdg"))
            .env("XDG_CACHE_HOME", self.root.join(".cache"))
            .env("XDG_CONFIG_HOME", self.root.join(".config"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_OSASCRIPT", self.root.join("osascript"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env_remove("RTRASH_DRM")
            .env_remove("RTRASH_MAX_PERMANENT")
            .env_remove("RTRASH_ALLOW_ROOTS")
            .envs(envs.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// `run` with `RTRASH_NO_PERMANENT=1` (and `RTRASH_MAX_SIZE` when
    /// `budget` names one), stdin closed.
    fn run_guarded(&self, args: &[&str], budget: Option<&str>) -> Output {
        let mut c = common::rtrash_real(common::Real::Finder);
        c.args(args)
            .current_dir(self.work())
            .env("HOME", &self.root)
            .env("XDG_DATA_HOME", self.root.join("xdg"))
            .env("XDG_CACHE_HOME", self.root.join(".cache"))
            .env("XDG_CONFIG_HOME", self.root.join(".config"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_OSASCRIPT", self.root.join("osascript"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env_remove("RTRASH_DRM")
            .env("RTRASH_NO_PERMANENT", "1")
            .env_remove("RTRASH_PRUNE")
            .stdin(Stdio::null());
        match budget {
            Some(v) => c.env("RTRASH_MAX_SIZE", v),
            None => c.env_remove("RTRASH_MAX_SIZE"),
        };
        c.output().unwrap()
    }

    /// Record Put Back for `name` in the Finder Trash, as Finder does.
    fn put_back(&self, name: &str, original: &Path) {
        let folder = original.parent().unwrap().to_string_lossy();
        let rec = Record {
            name: name.into(),
            code: *b"ptbL",
            value: Value::Ustr(format!("{}/", folder.trim_start_matches('/'))),
        };
        fs::write(self.finder().join(".DS_Store"), ds_store::write(&[rec])).unwrap();
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn list_depth_shows_a_tree_in_the_finder_trash() {
    let b = Box_::new("listdepth");
    let dir = b.work().join("proj");
    fs::create_dir_all(dir.join("sub").join("deeper")).unwrap();
    fs::write(dir.join("a.txt"), b"a").unwrap();
    fs::write(dir.join("sub/c.txt"), b"c").unwrap();
    fs::write(dir.join("sub/deeper/x.txt"), b"x").unwrap();
    let o = b.run(&["put", "-r", "proj"], "");
    assert!(o.status.success(), "{}", err(&o));
    b.put_back("proj", &dir);

    let o = b.run(&["list", "--depth=2"], "");
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    let lines: Vec<&str> = text.lines().collect();
    let row = lines.iter().position(|l| l.ends_with("proj"));
    let row = row.unwrap_or_else(|| panic!("{text}"));
    let want = ["    a.txt", "    sub/", "      c.txt", "      deeper/"];
    assert_eq!(lines[row + 1..], want, "{text}");
    let o = b.run(&["list", "--depth=1", "--json"], "");
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
}

#[test]
fn plain_commands_use_the_finder_trash() {
    let b = Box_::new("plain");
    let f = b.work().join("a b.txt");
    fs::write(&f, b"payload").unwrap();

    let o = b.run(&["put", "a b.txt"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!f.exists());
    assert!(b.finder().join("a b.txt").exists());
    // Nothing reaches the FreeDesktop trash.
    assert!(!b.root.join("xdg/Trash/files/a b.txt").exists());

    b.put_back("a b.txt", &f);
    let o = b.run(&["list"], "");
    assert!(
        out(&o).trim_end().ends_with(&*f.to_string_lossy()),
        "{}",
        out(&o)
    );
    let o = b.run(&["list", "--json"], "");
    assert!(out(&o).contains("\"name\":\"a b.txt\""), "{}", out(&o));
    // Ages count from the move into the trash, sizes from disk usage.
    let o = b.run(&["list", "--older-than=1d"], "");
    assert!(o.status.success() && out(&o).is_empty(), "{}", out(&o));
    let o = b.run(&["list", "--newer-than=1d"], "");
    assert!(out(&o).contains("a b.txt"), "{}", out(&o));
    let o = b.run(&["list", "--larger-than=1G"], "");
    assert!(out(&o).is_empty(), "{}", out(&o));

    let o = b.run(&["restore", "a b.txt"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(&f).unwrap(), b"payload");

    // A bare restore offers a numbered table and reads the pick.
    assert!(b.run(&["put", "a b.txt"], "").status.success());
    b.put_back("a b.txt", &f);
    let o = b.run(&["restore", "--plain"], "0\n");
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(f.exists());

    // Empty removes the items and keeps .DS_Store.
    assert!(b.run(&["put", "a b.txt"], "").status.success());
    let o = b.run(&["empty", "--plain"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("a b.txt").exists());
    assert!(b.finder().join(".DS_Store").exists());
}

#[test]
fn list_last_keeps_the_newest_finder_items() {
    let b = Box_::new("last");
    for n in ["old.txt", "new.txt"] {
        fs::write(b.work().join(n), b"x").unwrap();
        assert!(b.run(&["put", n], "").status.success());
        common::next_trash_second();
    }
    let o = b.run(&["list", "--last=1"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).lines().count(), 1, "{}", out(&o));
    assert!(out(&o).contains("new.txt"), "{}", out(&o));
    let o = b.run(&["list", "--last=0"], "");
    assert!(o.status.success() && out(&o).is_empty(), "{}", out(&o));
}

#[test]
fn finder_list_applies_each_sort_before_last() {
    let b = Box_::new("list-sort");
    let small = b.work().join("a/z-small.txt");
    let large = b.work().join("z/a-large.txt");
    fs::create_dir_all(small.parent().unwrap()).unwrap();
    fs::create_dir_all(large.parent().unwrap()).unwrap();
    fs::write(&small, b"x").unwrap();
    fs::write(&large, vec![b'x'; 128 * 1024]).unwrap();
    assert!(b.run(&["put", "a/z-small.txt"], "").status.success());
    common::next_trash_second();
    assert!(b.run(&["put", "z/a-large.txt"], "").status.success());
    let recs: Vec<Record> = [("z-small.txt", &small), ("a-large.txt", &large)]
        .iter()
        .map(|(n, p)| Record {
            name: (*n).into(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                p.parent()
                    .unwrap()
                    .to_string_lossy()
                    .trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    let names = |args: &[&str]| {
        let o = b.run(args, "");
        assert!(o.status.success(), "{}", err(&o));
        out(&o)
    };
    let by_size = names(&["list", "--sort=size", "--json"]);
    let large_at = by_size
        .find("a-large.txt")
        .unwrap_or_else(|| panic!("{by_size}"));
    let small_at = by_size
        .find("z-small.txt")
        .unwrap_or_else(|| panic!("{by_size}"));
    assert!(
        large_at < small_at && by_size.contains("\"size\":"),
        "{by_size}"
    );
    let by_name = names(&["list", "--sort=name", "--format={name}\\n"]);
    assert_eq!(
        by_name.lines().collect::<Vec<_>>(),
        ["a-large.txt", "z-small.txt"]
    );
    let by_path = names(&["list", "--sort=path", "--format={name}\\n"]);
    assert_eq!(
        by_path.lines().collect::<Vec<_>>(),
        ["z-small.txt", "a-large.txt"]
    );
    let reversed = names(&["list", "--reverse", "--format={name}\\n"]);
    assert_eq!(
        reversed.lines().collect::<Vec<_>>(),
        ["a-large.txt", "z-small.txt"]
    );
    let last = names(&["list", "--sort=size", "--last=1", "--format={name}\\n"]);
    assert_eq!(last, "z-small.txt\n");
}

#[test]
fn a_pin_or_the_setting_keeps_the_freedesktop_trash() {
    let b = Box_::new("pin");
    fs::write(b.work().join("x"), b"x").unwrap();
    let pin = format!("--trash-dir={}", b.root.join("xdg/Trash").display());
    let o = b.run(&["put", &pin, "x"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.root.join("xdg/Trash/files/x").exists());
    assert!(!b.finder().join("x").exists());

    // macos.trash in the config file switches every command back.
    fs::create_dir_all(b.root.join(".config/rtrash")).unwrap();
    fs::write(
        b.root.join(".config/rtrash/config.toml"),
        "[macos]\ntrash = \"freedesktop\"\n",
    )
    .unwrap();
    let mut c = common::rtrash_real(common::Real::Finder);
    let o = c
        .env_remove("RTRASH_DRM")
        .args(["list"])
        .env("HOME", &b.root)
        .env("XDG_DATA_HOME", b.root.join("xdg"))
        .env("XDG_CONFIG_HOME", b.root.join(".config"))
        .env_remove("RTRASH_MACOS_TRASH")
        .output()
        .unwrap();
    assert!(out(&o).contains("/x"), "{}{}", out(&o), err(&o));
}

#[test]
fn a_symlink_moves_in_as_itself() {
    let b = Box_::new("link");
    fs::write(b.work().join("target"), b"t").unwrap();
    std::os::unix::fs::symlink("target", b.work().join("ln")).unwrap();
    let o = b.run(&["put", "ln"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b
        .finder()
        .join("ln")
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(b.work().join("target").exists());
}

#[test]
fn undo_status_and_trash_stats_cover_the_finder_trash() {
    let b = Box_::new("undo");
    for n in ["one", "two"] {
        fs::write(b.work().join(n), vec![b'x'; 5000]).unwrap();
    }
    fs::write(b.work().join("later"), b"l").unwrap();
    assert!(b.run(&["put", "one", "two"], "").status.success());
    assert!(b.run(&["put", "later"], "").status.success());

    let o = b.run(&["status", "--json"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("\"total_items\": 3"), "{}", out(&o));
    assert!(out(&o).contains("\"finder\":true"), "{}", out(&o));
    let o = b.run(&["status"], "");
    assert!(out(&o).contains("Total: 3 items"), "{}", out(&o));
    let o = b.run(&["status", "--json", "--older-than=1d"], "");
    assert!(out(&o).contains("\"total_items\": 0"), "{}", out(&o));

    let o = b.run(&["trash-stats", "--json", "--top=1"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains(".Trash"), "{}", out(&o));
    assert!(out(&o).contains("\"items\":3"), "{}", out(&o));
    // Each put stored a total and a history line, read without a walk.
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("\"items\":3,\"stale\":false"),
        "{}",
        out(&o)
    );
    let o = b.run(&["trash-stats", "--history", "--json"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o).matches("\"event\":\"put\"").count(),
        2,
        "{}",
        out(&o)
    );
    // Finder rewriting its .DS_Store leaves the total current.
    fs::write(b.finder().join(".DS_Store"), b"Bud1").unwrap();
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(
        out(&o).contains("\"items\":3,\"stale\":false"),
        "{}",
        out(&o)
    );
    fs::remove_file(b.finder().join(".DS_Store")).unwrap();
    // A change rtrash did not make leaves the total stale until --measure.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(b.finder().join("by-finder"), b"f").unwrap();
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(out(&o).contains("\"stale\":true"), "{}", out(&o));
    let o = b.run(&["trash-stats", "--total", "--measure", "--json"], "");
    assert!(
        out(&o).contains("\"items\":4,\"stale\":false"),
        "{}",
        out(&o)
    );
    fs::remove_file(b.finder().join("by-finder")).unwrap();

    // Two runs: undo --list shows both, undo brings back the newest.
    let o = b.run(&["undo", "--list"], "");
    assert_eq!(out(&o).lines().count(), 2, "{}", out(&o));
    let o = b.run(&["undo"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.work().join("later").exists());
    assert!(!b.work().join("one").exists());
    let o = b.run(&["undo", "--json"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("restored_to"), "{}", out(&o));
    assert!(b.work().join("one").exists() && b.work().join("two").exists());
    assert_eq!(b.run(&["undo"], "").status.code(), Some(1));
    let o = b.run(&["trash-stats", "--history", "--json"], "");
    assert!(out(&o).contains("\"event\":\"undo\""), "{}", out(&o));
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(
        out(&o).contains("\"items\":0,\"stale\":false"),
        "{}",
        out(&o)
    );
}

#[test]
fn finder_undo_json_dry_run_keeps_stdout_to_one_document() {
    let b = Box_::new("undo-json-dry");
    let original = b.work().join("gone.txt");
    fs::write(&original, b"gone").unwrap();
    assert!(b.run(&["put", "gone.txt"], "").status.success());

    let human = b.run(&["undo", "-n"], "");
    assert!(human.status.success(), "{}", err(&human));
    assert!(
        out(&human).contains("would restore") && out(&human).contains("gone.txt"),
        "{}",
        out(&human)
    );
    assert!(b.finder().join("gone.txt").exists());

    let json = b.run(&["undo", "-n", "--json"], "");
    assert!(json.status.success(), "{}", err(&json));
    let value: serde_json::Value =
        serde_json::from_slice(&json.stdout).unwrap_or_else(|e| panic!("{e}: {}", out(&json)));
    assert_eq!(value["restored"].as_array().map(Vec::len), Some(1));
    assert!(
        err(&json).contains("would restore") && err(&json).contains("gone.txt"),
        "{}",
        err(&json)
    );
    assert!(b.finder().join("gone.txt").exists());
}

#[test]
fn volume_trashes_join_list_restore_rm_and_status() {
    use std::os::unix::fs::MetadataExt;
    let b = Box_::new("vol");
    let vol = b.root.join("vol");
    let uid = fs::metadata(&b.root).unwrap().uid();
    let vt = vol.join(".Trashes").join(uid.to_string());
    fs::create_dir_all(&vt).unwrap();
    fs::create_dir_all(vol.join("data")).unwrap();
    fs::write(vt.join("v.bin"), b"vol").unwrap();
    let rec = Record {
        name: "v.bin".into(),
        code: *b"ptbL",
        value: Value::Ustr("data/".into()),
    };
    fs::write(vt.join(".DS_Store"), ds_store::write(&[rec])).unwrap();
    let run = |args: &[&str]| {
        common::rtrash_real(common::Real::Finder)
            .env_remove("RTRASH_DRM")
            .args(args)
            .current_dir(b.work())
            .env("HOME", &b.root)
            .env("XDG_CONFIG_HOME", b.root.join(".config"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_FINDER_VOLUMES", &vol)
            .output()
            .unwrap()
    };
    let orig = vol.join("data/v.bin");
    let o = run(&["list"]);
    assert!(
        out(&o).contains(&*orig.to_string_lossy()),
        "{}{}",
        out(&o),
        err(&o)
    );
    let o = run(&["status", "--json"]);
    assert!(out(&o).contains(&*vt.to_string_lossy()), "{}", out(&o));
    let o = run(&["restore", &orig.to_string_lossy()]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(&orig).unwrap(), b"vol");

    // Back into the volume trash, then a Finder rm takes it for good.
    fs::rename(&orig, vt.join("v.bin")).unwrap();
    let shown = orig.to_str().unwrap();
    let o = run(&["rm", "-n", shown]);
    assert!(out(&o).contains("v.bin") && vt.join("v.bin").exists());
    let o = run(&["rm", shown]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!vt.join("v.bin").exists());
    assert!(vt.join(".DS_Store").exists());
    let o = run(&["rm", "--match=glob", "--older-than=1d", "*", "--force"]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
}

#[test]
fn restore_directory_scopes_the_finder_trash() {
    let b = Box_::new("dir");
    let sub = b.work().join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("in.txt"), "in").unwrap();
    fs::write(b.work().join("out.txt"), "out").unwrap();
    assert!(b.run(&["put", "sub/in.txt"], "").status.success());
    common::next_trash_second();
    assert!(b.run(&["put", "out.txt"], "").status.success());
    let recs: Vec<Record> = [("in.txt", &sub), ("out.txt", &b.work())]
        .iter()
        .map(|(n, d)| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!("{}/", d.to_string_lossy().trim_start_matches('/'))),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    // Only the item from under sub/ is in scope.
    let dir = format!("--directory={}", sub.display());
    let o = b.run(&["restore", &dir, "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(sub.join("in.txt")).unwrap(), b"in");
    assert!(!b.work().join("out.txt").exists());
    let o = b.run(&["restore", &dir, "--all"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
}

#[test]
fn restore_cwd_only_scopes_the_finder_trash() {
    let b = Box_::new("cwd");
    let away = b.root.join("away");
    fs::create_dir_all(&away).unwrap();
    fs::write(b.work().join("here.txt"), "here").unwrap();
    fs::write(away.join("there.txt"), "there").unwrap();
    assert!(b.run(&["put", "here.txt"], "").status.success());
    common::next_trash_second();
    let there = away.join("there.txt");
    assert!(b
        .run(&["put", &there.to_string_lossy()], "")
        .status
        .success());
    // Put Back records keep the path as written (/var on macOS), while the
    // current directory reads as /private/var there.
    let recs: Vec<Record> = [("here.txt", b.work()), ("there.txt", away.clone())]
        .iter()
        .map(|(n, d)| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!("{}/", d.to_string_lossy().trim_start_matches('/'))),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    let o = b.run(&["restore", "--cwd-only", "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(b.work().join("here.txt")).unwrap(), b"here");
    assert!(!there.exists());
    let o = b.run(&["restore", "--cwd-only", "--all"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
}

#[test]
fn trash_restore_scopes_the_finder_trash_to_the_cwd() {
    let b = Box_::new("tcwd");
    let away = b.root.join("away");
    fs::create_dir_all(&away).unwrap();
    let there = away.join("there.txt");
    fs::write(&there, "there").unwrap();
    assert!(b
        .run(&["put", &there.to_string_lossy()], "")
        .status
        .success());
    b.put_back("there.txt", &there);
    let tr = b.root.join("trash-restore");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rtrash"), &tr).unwrap();

    // Nothing came from work/, so trash-restore says so and restores nothing.
    let o = b.run_as(&tr, &[], "0\n");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(
        out(&o).starts_with("No files trashed from current dir ('"),
        "{}",
        out(&o)
    );
    assert!(!there.exists());
    // --all says the same, as trash-cli does.
    let o = b.run_as(&tr, &["--all"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(
        out(&o).starts_with("No files trashed from current dir ('"),
        "{}",
        out(&o)
    );
    assert!(!there.exists());
    // rtrash restore keeps every item in scope.
    let o = b.run(&["restore", "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(&there).unwrap(), b"there");
}

#[test]
fn trash_restore_takes_path_as_a_scope_on_the_finder_trash() {
    let b = Box_::new("tpath");
    let sub = b.work().join("sub");
    fs::create_dir_all(&sub).unwrap();
    let inner = sub.join("inner.txt");
    fs::write(&inner, "in").unwrap();
    assert!(b.run(&["put", "sub/inner.txt"], "").status.success());
    // The record keeps the written path (/var on macOS).
    b.put_back("inner.txt", &inner);
    let tr = b.root.join("trash-restore");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rtrash"), &tr).unwrap();

    // rtrash restore wants the exact place; trash-restore takes sub as a scope.
    let o = b.run(&["restore", "sub"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let o = b.run_as(&tr, &["sub"], "0\n");
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(fs::read(&inner).unwrap(), b"in");
}

#[test]
fn finder_trash_restore_asks_on_a_scope() {
    let b = Box_::new("task");
    let sub = b.work().join("sub");
    fs::create_dir_all(&sub).unwrap();
    for n in ["a.txt", "b.txt"] {
        fs::write(sub.join(n), n).unwrap();
        assert!(b.run(&["put", &format!("sub/{n}")], "").status.success());
        common::next_trash_second();
    }
    let recs: Vec<Record> = ["a.txt", "b.txt"]
        .iter()
        .map(|n| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                sub.to_string_lossy().trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();
    let tr = b.root.join("trash-restore");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rtrash"), &tr).unwrap();

    // A blank answer restores nothing, with trash-cli's one-space rows.
    let o = b.run_as(&tr, &["sub"], "\n");
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert!(out(&o).contains("No files were restored"), "{}", out(&o));
    // A piped answer gets no prompt, as on FreeDesktop and Windows.
    assert!(!err(&o).contains("What file to restore"), "{}", err(&o));
    let row = out(&o)
        .lines()
        .find(|l| l.starts_with("   0 "))
        .unwrap_or("")
        .to_string();
    assert!(!row.is_empty() && !row.starts_with("   0  "), "{}", out(&o));
    assert!(!sub.join("a.txt").exists() && !sub.join("b.txt").exists());
    // Numbered rows default oldest first; 1 is b.txt, and a.txt stays trashed.
    let o = b.run_as(&tr, &["sub"], "1\n");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(sub.join("b.txt")).unwrap(), b"b.txt");
    assert!(!sub.join("a.txt").exists());
}

#[test]
fn finder_restore_orders_the_numbered_list() {
    let b = Box_::new("order");
    // Trashed oldest first: z, a, m.
    let names = ["z.txt", "a.txt", "m.txt"];
    for n in names {
        fs::write(b.work().join(n), n).unwrap();
        assert!(b.run(&["put", n], "").status.success());
        common::next_trash_second();
    }
    let recs: Vec<Record> = names
        .iter()
        .map(|n| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                b.work().to_string_lossy().trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    let pick = |extra: &[&str]| {
        let mut args = vec!["restore", "--plain", "--dry-run"];
        args.extend_from_slice(extra);
        let o = b.run(&args, "0\n");
        assert!(o.status.success(), "{}", err(&o));
        out(&o)
            .lines()
            .find(|l| l.starts_with("would restore"))
            .unwrap_or_default()
            .to_string()
    };
    // Numbered restore defaults oldest-first, so z.txt (trashed first) is at 0.
    assert!(pick(&[]).contains("z.txt"), "{}", pick(&[]));
    // --sort=path puts a.txt before z.txt.
    assert!(
        pick(&["--sort=path"]).contains("a.txt"),
        "{}",
        pick(&["--sort=path"])
    );
    // --sort=date aliases oldest, for trash-restore compatibility.
    assert!(
        pick(&["--sort=date"]).contains("z.txt"),
        "{}",
        pick(&["--sort=date"])
    );
}

#[test]
fn finder_restore_json_reports_an_empty_match() {
    let b = Box_::new("jsonnone");
    fs::write(b.work().join("kept.txt"), "kept").unwrap();
    assert!(b.run(&["put", "kept.txt"], "").status.success());
    b.put_back("kept.txt", &b.work().join("kept.txt"));

    let o = b.run(&["restore", "--json", "--name=missing.txt"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert_eq!(
        out(&o).trim(),
        "{\"restored\":[],\"failed\":0,\"skipped\":0}",
        "{}",
        err(&o)
    );
    assert!(err(&o).contains("no trashed files match"), "{}", err(&o));
}

#[test]
fn finder_restore_takes_size_filters() {
    let b = Box_::new("size");
    fs::write(b.work().join("big.bin"), vec![7u8; 1 << 20]).unwrap();
    fs::write(b.work().join("small.txt"), b"s").unwrap();
    for n in ["big.bin", "small.txt"] {
        assert!(b.run(&["put", n], "").status.success());
    }
    let recs: Vec<Record> = ["big.bin", "small.txt"]
        .iter()
        .map(|n| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                b.work().to_string_lossy().trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    let o = b.run(&["restore", "--larger-than", "100k", "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.work().join("big.bin").exists());
    assert!(!b.work().join("small.txt").exists());
    let o = b.run(&["restore", "--smaller-than=100k", "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(b.work().join("small.txt")).unwrap(), b"s");
}

#[test]
fn finder_restore_sorts_by_size() {
    let b = Box_::new("sortsize");
    // small is older; big is newer and larger, so date order and size differ.
    fs::write(b.work().join("small.txt"), b"s").unwrap();
    assert!(b.run(&["put", "small.txt"], "").status.success());
    common::next_trash_second();
    fs::write(b.work().join("big.bin"), vec![7u8; 1 << 20]).unwrap();
    assert!(b.run(&["put", "big.bin"], "").status.success());
    let recs: Vec<Record> = ["big.bin", "small.txt"]
        .iter()
        .map(|n| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                b.work().to_string_lossy().trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    // Date order defaults oldest-first, so small.txt (trashed first) is first.
    let o = b.run(&["restore", "--plain", "--dry-run"], "0\n");
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).lines().next().unwrap_or("").ends_with("small.txt"));
    // --sort=size must differ and put big.bin at 0.
    let o = b.run(&["restore", "--plain", "--dry-run", "--sort=size"], "0\n");
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o)
            .lines()
            .find(|l| l.starts_with("would restore"))
            .unwrap_or_default()
            .contains("big.bin"),
        "{}",
        out(&o)
    );
}

#[test]
fn restore_matchers_work_on_the_finder_trash() {
    let b = Box_::new("match");
    for n in ["r1.log", "r2.log", "keep.txt"] {
        fs::write(b.work().join(n), n).unwrap();
        assert!(b.run(&["put", n], "").status.success());
        common::next_trash_second();
    }
    // Finder writes one .DS_Store with every Put Back record.
    let recs: Vec<Record> = ["r1.log", "r2.log", "keep.txt"]
        .iter()
        .map(|n| Record {
            name: n.to_string(),
            code: *b"ptbL",
            value: Value::Ustr(format!(
                "{}/",
                b.work().to_string_lossy().trim_start_matches('/')
            )),
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&recs)).unwrap();

    // A dry run names where the item would go and moves nothing.
    let o = b.run(&["restore", "-n", "--name=keep.txt"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).starts_with("would restore '"), "{}", out(&o));
    assert!(out(&o).contains("keep.txt"), "{}", out(&o));
    assert!(!b.work().join("keep.txt").exists());
    let o = b.run(
        &["restore", "--dry-run", "--json", "--glob=*.log", "--all"],
        "",
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).starts_with("{\"dry_run\":true,\"restored\":["),
        "{}",
        out(&o)
    );
    assert_eq!(err(&o).matches("would restore").count(), 2, "{}", err(&o));
    assert!(!b.work().join("r1.log").exists());

    // Two matches need --latest or --all.
    let o = b.run(&["restore", "--glob=*.log"], "");
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let o = b.run(&["restore", "--glob=*.log", "--latest"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.work().join("r2.log").exists() && !b.work().join("r1.log").exists());

    let o = b.run(&["restore", "--regex=r1\\.log$"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.work().join("r1.log").exists());

    let dest = b.root.join("elsewhere");
    fs::create_dir_all(&dest).unwrap();
    let to = format!("--to={}", dest.display());
    let o = b.run(&["restore", "--name=keep.txt", &to], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep.txt");
}

#[test]
fn empty_max_size_trims_the_finder_trash() {
    let b = Box_::new("maxsize");
    for (n, len) in [("big", 400_000), ("mid", 60_000), ("small", 10)] {
        fs::write(b.work().join(n), vec![b'x'; len]).unwrap();
    }
    assert!(b.run(&["put", "big", "mid", "small"], "").status.success());
    let o = b.run(
        &[
            "empty",
            "--max-size=200K",
            "--prune=largest",
            "-n",
            "--json",
        ],
        "",
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("\"removed\":1"), "{}", out(&o));
    assert!(b.finder().join("big").exists());
    let o = b.run(
        &["empty", "--max-size=200K", "--prune=largest", "--json"],
        "",
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("big").exists());
    assert!(b.finder().join("mid").exists() && b.finder().join("small").exists());
    // A budget the trash already fits removes nothing.
    let o = b.run(&["empty", "--max-size=1G", "--json"], "");
    assert!(out(&o).contains("\"removed\":0"), "{}", out(&o));
    assert_eq!(b.run(&["empty", "--dangling"], "").status.code(), Some(2));
}

/// Put and rm carry a current total forward instead of walking the trash:
/// a total doctored before them stays off by the same amount.
#[test]
fn put_and_rm_carry_the_finder_total() {
    let b = Box_::new("carry");
    fs::write(b.work().join("first"), b"1").unwrap();
    assert!(b.run(&["put", "first"], "").status.success());
    let key = b
        .finder()
        .to_string_lossy()
        .replace('%', "%25")
        .replace('/', "%2F");
    let total = b
        .root
        .join(format!("state/rtrash/finder-totals/{key}.total"));
    let body = fs::read_to_string(&total).unwrap();
    let f: Vec<&str> = body.split_whitespace().collect();
    assert_eq!((f[0], f[2], f[3]), ("v2", "1", "1"), "{body}");
    fs::write(&total, format!("v2 1000000000 1 1 {}\n", f[4])).unwrap();
    // A directory of three files: four inodes.
    fs::create_dir(b.work().join("second")).unwrap();
    for n in ["a", "b", "c"] {
        fs::write(b.work().join("second").join(n), vec![b'x'; 3000]).unwrap();
    }
    assert!(b.run(&["put", "-r", "second"], "").status.success());
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    let j = out(&o);
    assert!(j.contains("\"items\":2,\"stale\":false"), "{j}");
    let bytes = |j: &str| -> u64 {
        let i = j.find("\"bytes\":").unwrap() + 8;
        j[i..].split(',').next().unwrap().parse().unwrap()
    };
    assert!(bytes(&j) > 1_000_000_000, "{j}");
    assert!(j.contains("\"inodes\":5}"), "{j}");
    assert!(b.run(&["rm", "second", "--force"], "").status.success());
    let j = out(&b.run(&["trash-stats", "--total", "--json"], ""));
    assert!(j.contains("\"items\":1,\"stale\":false"), "{j}");
    assert_eq!(bytes(&j), 1_000_000_000, "{j}");
    assert!(j.contains("\"inodes\":1}"), "{j}");
    // A restore carries the item's size out as well.
    let to = format!("--to={}", b.work().display());
    let o = b.run(&["restore", "--name=first", &to], "");
    assert!(o.status.success(), "{}", err(&o));
    let j = out(&b.run(&["trash-stats", "--total", "--json"], ""));
    assert!(j.contains("\"items\":0,\"stale\":false"), "{j}");
    assert!(j.contains("\"inodes\":0}"), "{j}");
    assert!(bytes(&j) > 999_000_000, "{j}");
    // --measure finds the trash current and keeps the carried figure;
    // a change from outside makes it stale, and --measure then fixes it.
    fs::write(b.finder().join("outside"), b"o").unwrap();
    let j = out(&b.run(&["trash-stats", "--total", "--measure", "--json"], ""));
    assert!(j.contains("\"items\":1,\"stale\":false"), "{j}");
    assert!(bytes(&j) < 1_000_000, "{j}");
}

/// The files of a trash gone for over 90 days go at the next logged
/// change; recent ones and live trashes stay.
#[test]
fn stale_finder_totals_of_gone_volumes_are_pruned() {
    let b = Box_::new("prune");
    let dir = b.root.join("state/rtrash/finder-totals");
    fs::create_dir_all(&dir).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100 * 86_400);
    for (n, t) in [
        ("uuid-gone-.Trashes%2F501.total", old),
        ("uuid-gone-.Trashes%2F501.history", old),
        ("uuid-recent-x.total", std::time::SystemTime::now()),
        ("notes.txt", old),
    ] {
        let p = dir.join(n);
        fs::write(&p, b"v1 1 1 1\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
    fs::write(b.work().join("f"), b"1").unwrap();
    assert!(b.run(&["put", "f"], "").status.success());
    assert!(!dir.join("uuid-gone-.Trashes%2F501.total").exists());
    assert!(!dir.join("uuid-gone-.Trashes%2F501.history").exists());
    assert!(dir.join("uuid-recent-x.total").exists());
    assert!(dir.join("notes.txt").exists());
    let home = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".Trash.total"));
    assert!(home, "the live home total stays");
}

/// `reap --purge-trash` empties the Finder Trash on a short file system,
/// since a put there frees nothing, and carries the Finder total.
#[test]
fn reap_purge_trash_empties_the_finder_trash() {
    let b = Box_::new("reap-purge");
    let tmp = b.root.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let gone = b.work().join("gone.txt");
    fs::write(&gone, "g").unwrap();
    let o = b.run(&["put", gone.to_str().unwrap()], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.finder().join("gone.txt").exists());
    let tmp_arg = tmp.to_str().unwrap();
    let args = [
        "reap",
        "--when-below=100%",
        "--until=100%",
        "--purge-trash",
        "--older-than=1h",
        "--age-by=m",
    ];
    let mut dry: Vec<&str> = args.to_vec();
    dry.extend(["-n", tmp_arg]);
    let o = b.run(&dry, "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        err(&o).contains("would empty 1 item") && err(&o).contains("Finder Trash"),
        "{}",
        err(&o)
    );
    assert!(
        b.finder().join("gone.txt").exists(),
        "the dry run emptied it"
    );
    let mut real: Vec<&str> = args.to_vec();
    real.push(tmp_arg);
    let o = b.run(&real, "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("emptied 1 item"), "{}", err(&o));
    assert!(!b.finder().join("gone.txt").exists());

    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(out(&o).contains(r#""items":0"#), "{}", out(&o));
}

/// `empty --until-free` takes the oldest Finder items on a short file
/// system first.
#[test]
fn empty_until_free_takes_finder_items() {
    let b = Box_::new("until-free");
    let p = b.work().join("gone.txt");
    fs::write(&p, "g").unwrap();
    assert!(b.run(&["put", p.to_str().unwrap()], "").status.success());
    let fs_spec = format!("{}:{}", 1u64 << 40, b.root.display());
    let run = |args: &[&str], spec: &str| {
        common::rtrash_real(common::Real::Finder)
            .env_remove("RTRASH_DRM")
            .args(args)
            .env("HOME", &b.root)
            .env("XDG_DATA_HOME", b.root.join("xdg"))
            .env("XDG_CONFIG_HOME", b.root.join(".config"))
            .env("XDG_STATE_HOME", b.root.join("state"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_TEST_FS", spec)
            .output()
            .unwrap()
    };
    // A 1 TiB fake disk asked for all but one byte free: short.
    let want = format!("--until-free={}", (1u64 << 40) - 1);
    let o = run(&["empty", "--home-only", &want], &fs_spec);
    assert!(
        err(&o).contains("emptied 1 item") && err(&o).contains("Finder Trash"),
        "{}",
        err(&o)
    );
    assert!(!b.finder().join("gone.txt").exists());

    fs::write(&p, "g").unwrap();
    assert!(b.run(&["put", p.to_str().unwrap()], "").status.success());
    let human = run(&["empty", "--home-only", "-n", &want], &fs_spec);
    assert_eq!(human.status.code(), Some(1), "{}", err(&human));
    assert!(
        out(&human).contains("would remove") && out(&human).contains("gone.txt"),
        "{}",
        out(&human)
    );
    let dry = run(
        &["empty", "--home-only", "-n", "-v", "--json", &want],
        &fs_spec,
    );
    assert_eq!(dry.status.code(), Some(1), "{}", err(&dry));
    serde_json::from_slice::<serde_json::Value>(&dry.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", out(&dry)));
    assert!(!out(&dry).contains("would remove"), "{}", out(&dry));
    assert!(
        err(&dry).contains("would remove") && err(&dry).contains("gone.txt"),
        "{}",
        err(&dry)
    );
    assert!(b.finder().join("gone.txt").exists());
}

/// A trash budget trims the Finder Trash after a put, oldest first, and
/// never takes what that put moved; a put on a short disk warns.
#[test]
fn a_budget_trims_the_finder_trash_after_put_and_low_space_warns() {
    let b = Box_::new("budget");
    let fs_total = std::cell::Cell::new(1u64 << 40);
    let put = |name: &str, budget: Option<&str>| {
        let fs_total = fs_total.get();
        let p = b.work().join(name);
        fs::write(&p, "z".repeat(20_000)).unwrap();
        let mut c = common::rtrash_real(common::Real::Finder);
        c.env_remove("RTRASH_DRM")
            .arg("put")
            .arg(&p)
            .current_dir(b.work())
            .env("HOME", &b.root)
            .env("XDG_DATA_HOME", b.root.join("xdg"))
            .env("XDG_CONFIG_HOME", b.root.join(".config"))
            .env("XDG_STATE_HOME", b.root.join("state"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_OSASCRIPT", b.root.join("osascript"))
            .env(
                "RTRASH_TEST_FS",
                format!("{}:{}", fs_total, b.root.display()),
            )
            .env_remove("RTRASH_PRUNE");
        match budget {
            Some(v) => c.env("RTRASH_MAX_SIZE", v),
            None => c.env_remove("RTRASH_MAX_SIZE"),
        };
        c.output().unwrap()
    };
    assert!(put("old.bin", None).status.success());
    assert!(put("mid.bin", Some("1G")).status.success());
    assert!(
        b.finder().join("old.bin").exists(),
        "a roomy budget trimmed"
    );
    // A 1-byte budget: everything but this put's item goes.
    let o = put("new.bin", Some("1"));
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("removed 2 items from"), "{}", err(&o));
    assert!(b.finder().join("new.bin").exists());
    assert!(!b.finder().join("old.bin").exists() && !b.finder().join("mid.bin").exists());
    let o = b.run(&["trash-stats", "--total", "--json"], "");
    assert!(out(&o).contains(r#""items":1"#), "{}", out(&o));
    assert!(!err(&o).contains("is low"));
    // On a nearly full disk the put warns that it freed nothing.
    fs_total.set(45_000);
    let o = put("last.bin", None);
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("is low ("), "{}", err(&o));
}

/// Past RTRASH_WARN_SIZE, a Finder put warns from the stored total plus
/// what it moved; without a stored total it stays quiet rather than walk.
#[test]
fn a_finder_put_warns_past_the_warn_size() {
    let b = Box_::new("warn-size");
    let put = |name: &str, warn: &str| {
        let p = b.work().join(name);
        fs::write(&p, "z".repeat(20_000)).unwrap();
        common::rtrash_real(common::Real::Finder)
            .env_remove("RTRASH_DRM")
            .arg("put")
            .arg(&p)
            .current_dir(b.work())
            .env("HOME", &b.root)
            .env("XDG_DATA_HOME", b.root.join("xdg"))
            .env("XDG_CONFIG_HOME", b.root.join(".config"))
            .env("XDG_STATE_HOME", b.root.join("state"))
            .env("RTRASH_MACOS_TRASH", "finder")
            .env("RTRASH_OSASCRIPT", b.root.join("osascript"))
            .env("RTRASH_WARN_SIZE", warn)
            .env_remove("RTRASH_MAX_SIZE")
            .output()
            .unwrap()
    };
    let o = put("first.bin", "1K");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!err(&o).contains("past RTRASH_WARN_SIZE"), "{}", err(&o));
    let o = put("second.bin", "1K");
    assert!(
        err(&o).contains("past RTRASH_WARN_SIZE")
            && err(&o).contains("rtrash list --sort=size")
            && err(&o).contains("rtrash rm -i --max-count=1 --match=id ID")
            && !err(&o).contains("rtrash empty")
            && !err(&o).contains("would lose the work"),
        "{}",
        err(&o)
    );
    let o = put("third.bin", "1G");
    assert!(!err(&o).contains("past"), "{}", err(&o));
}

#[test]
fn a_finder_low_space_warning_scans_existing_risky_items() {
    let b = Box_::new("finder-git-risk");
    let repo = b.work().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    fs::write(repo.join("f"), b"x").unwrap();
    // A low-space fake file system rooted at the sandbox: both the Finder
    // trash and this ballast count against it.
    fs::write(b.root.join("ballast.bin"), vec![7u8; 95_000]).unwrap();
    let envs = [
        ("RTRASH_TEST_FS", &*format!("100000:{}", b.root.display())),
        ("RTRASH_WARN_SIZE", "1"),
    ];
    let first = b.run_env(&["put", "-r", repo.to_str().unwrap()], &envs);
    assert!(first.status.success(), "{}", err(&first));

    let plain = b.work().join("plain.txt");
    fs::write(&plain, b"ok").unwrap();
    let second = b.run_env(&["put", plain.to_str().unwrap()], &envs);
    let err = err(&second);
    assert!(second.status.success(), "{err}");
    assert!(err.contains("would lose the work"), "{err}");
    assert!(
        !err.contains("rtrash rm -i --max-count=1 --match=id ID"),
        "{err}"
    );
}

#[test]
fn finder_matching_ignores_unicode_normalization() {
    let b = Box_::new("nfc");
    let nfd = "ne\u{301}e.txt";
    let nfc = "n\u{e9}e.txt";
    let f = b.work().join(nfd);
    fs::write(&f, b"x").unwrap();
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);

    // The list shows the composed spelling a user types.
    let o = b.run(&["list"], "");
    assert!(out(&o).contains(nfc), "{}", out(&o));
    assert!(!out(&o).contains(nfd), "{}", out(&o));

    // Restore by the composed name, by a matcher, and by the full path.
    let o = b.run(&["restore", nfc], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(f.exists(), "restored to the bytes Finder recorded");
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);
    let o = b.run(&["restore", &format!("--name={nfc}")], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(f.exists());
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);
    let o = b.run(&["finder", "restore", nfc], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(f.exists());

    // rm takes a composed glob for a decomposed name. A second file keeps
    // the glob from being every entry in the trash.
    let other = b.work().join("other.dat");
    fs::write(&other, b"o").unwrap();
    assert!(b.run(&["put", "other.dat"], "").status.success());
    b.put_back("other.dat", &other);
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);
    let o = b.run(&["rm", "--match=glob", "n\u{e9}*"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join(nfd).exists());

    // And a regex typed decomposed for the same name. The glob rm above
    // deleted the payload, and put_back only writes the record, so the
    // file is made again first.
    fs::write(&f, b"x").unwrap();
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);
    let o = b.run(&["rm", "--regex", "/ne\u{301}e\\.txt$"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join(nfd).exists());
}

#[test]
fn finder_mass_guard_groups_symlinked_scope_spellings() {
    let b = Box_::new("mass-scope-alias");
    let root_name = b.root.file_name().unwrap();
    let front = b
        .root
        .with_file_name(format!("{}-front", root_name.to_string_lossy()));
    std::os::unix::fs::symlink(b.root.parent().unwrap(), &front).unwrap();
    let through_front = front.join(root_name);
    let alias = b
        .root
        .with_file_name(format!("{}-alias", root_name.to_string_lossy()));
    std::os::unix::fs::symlink(&through_front, &alias).unwrap();
    fs::create_dir(b.finder()).unwrap();
    let nfd = "ne\u{301}e.txt";
    for name in [nfd, "other.dat"] {
        fs::write(b.finder().join(name), b"x").unwrap();
    }
    let record = |name: &str, folder: &Path| Record {
        name: name.into(),
        code: *b"ptbL",
        value: Value::Ustr(format!(
            "{}/",
            folder.to_string_lossy().trim_start_matches('/')
        )),
    };
    fs::write(
        b.finder().join(".DS_Store"),
        ds_store::write(&[
            record(nfd, &alias.join("work")),
            record("other.dat", &through_front.join("work")),
        ]),
    )
    .unwrap();

    let alias_text = alias.to_string_lossy().into_owned();
    let alias_xdg = alias.join("xdg").to_string_lossy().into_owned();
    let out = b.run_env(
        &["rm", "--match=glob", "n\u{e9}*"],
        &[("HOME", &alias_text), ("XDG_DATA_HOME", &alias_xdg)],
    );
    fs::remove_file(&alias).unwrap();
    fs::remove_file(&front).unwrap();
    assert!(out.status.success(), "{}", err(&out));
    assert!(!b.finder().join(nfd).exists());
    assert!(b.finder().join("other.dat").exists());
}

#[test]
fn finder_rm_exact_with_no_match_exits_one() {
    let b = Box_::new("rm-exact-no-match");
    fs::write(b.work().join("kept.txt"), b"x").unwrap();
    assert!(b.run(&["put", "kept.txt"], "").status.success());
    let missing = b.work().join("kept");
    for args in [
        vec!["rm", "--match=exact", missing.to_str().unwrap()],
        vec!["rm", "-n", "--match=exact", missing.to_str().unwrap()],
        vec!["rm", "--json", "--match=exact", missing.to_str().unwrap()],
        vec![
            "rm",
            "-n",
            "--json",
            "--match=exact",
            missing.to_str().unwrap(),
        ],
    ] {
        let out = b.run(&args, "");
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", err(&out));
        assert!(
            err(&out).contains("no exact match"),
            "{args:?}: {}",
            err(&out)
        );
        assert!(err(&out).contains("near miss"), "{args:?}: {}", err(&out));
        assert!(
            err(&out).contains("no trash items match"),
            "{args:?}: {}",
            err(&out)
        );
        if args.contains(&"--json") {
            let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout))
            });
            assert_eq!(body["removed"], 0, "{args:?}: {body}");
        }
    }
    assert!(b.finder().join("kept.txt").exists());
}

#[test]
fn finder_empty_exact_with_no_match_exits_one() {
    let b = Box_::new("empty-exact-no-match");
    fs::write(b.work().join("kept.txt"), b"x").unwrap();
    assert!(b.run(&["put", "kept.txt"], "").status.success());
    let missing = b.work().join("kept");
    let path = missing.to_str().unwrap();
    for args in [
        vec!["empty", path],
        vec!["empty", "-n", path],
        vec!["empty", "--json", path],
        vec!["empty", "-n", "--json", path],
    ] {
        let out = b.run(&args, "");
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", err(&out));
        assert!(
            err(&out).contains("no exact match"),
            "{args:?}: {}",
            err(&out)
        );
        assert!(err(&out).contains("near miss"), "{args:?}: {}", err(&out));
        assert!(
            err(&out).contains("no trash items match"),
            "{args:?}: {}",
            err(&out)
        );
        if args.contains(&"--json") {
            let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(body["removed"], 0, "{args:?}: {body}");
        }
    }
    assert!(b.finder().join("kept.txt").exists());
}

#[test]
fn list_and_restore_use_the_put_log_before_finder_writes_ds_store() {
    let b = Box_::new("nods");
    let f = b.work().join("a b %\u{e9}.txt");
    fs::write(&f, b"payload").unwrap();
    assert!(b.run(&["put", "a b %\u{e9}.txt"], "").status.success());
    // No .DS_Store yet, as on a fresh account.
    assert!(!b.finder().join(".DS_Store").exists());
    let o = b.run(&["list"], "");
    assert!(out(&o).contains(&*f.to_string_lossy()), "{}", out(&o));
    let o = b.run(&["restore", &f.to_string_lossy()], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(&f).unwrap(), b"payload");
}

#[test]
fn undo_finds_a_name_finder_stored_decomposed() {
    let b = Box_::new("nfcundo");
    let nfc = "n\u{e9}e.txt";
    let f = b.work().join(nfc);
    fs::write(&f, b"x").unwrap();
    assert!(b.run(&["put", nfc], "").status.success());
    // Finder keeps the name decomposed; the log has it composed.
    fs::rename(b.finder().join(nfc), b.finder().join("ne\u{301}e.txt")).unwrap();
    let o = b.run(&["undo"], "");
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(fs::read(&f).unwrap(), b"x");
}

#[test]
fn an_unscoped_finder_empty_needs_all_for_older_puts() {
    let b = Box_::new("guard");
    for n in ["g1", "g2"] {
        fs::write(b.work().join(n), b"x").unwrap();
        assert!(b.run(&["put", n], "").status.success());
    }
    let o = b.run(&["empty", "--plain"], "");
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(b.finder().join("g1").exists() && b.finder().join("g2").exists());
    let o = b.run(&["empty", "--plain", "--all"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("g1").exists() && !b.finder().join("g2").exists());
}

#[test]
fn restore_takes_a_path_through_a_linked_folder() {
    // As /var and /private/var on macOS: the put records one spelling,
    // the user types the other.
    let b = Box_::new("linked");
    let link = b.root.join("link");
    std::os::unix::fs::symlink(b.work(), &link).unwrap();
    fs::write(b.work().join("l.txt"), b"l").unwrap();
    assert!(b.run(&["put", "l.txt"], "").status.success());
    let o = b.run(&["restore", &link.join("l.txt").to_string_lossy()], "");
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(fs::read(b.work().join("l.txt")).unwrap(), b"l");
}

#[test]
fn rm_batch_takes_the_latest_finder_put() {
    let b = Box_::new("rmbatch");
    for n in ["k", "d1", "d2"] {
        fs::write(b.work().join(n), b"x").unwrap();
    }
    assert!(b.run(&["put", "k"], "").status.success());
    assert!(b.run(&["put", "d1", "d2"], "").status.success());
    let o = b.run(&["rm", "--batch=last"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("d1").exists() && !b.finder().join("d2").exists());
    assert!(b.finder().join("k").exists());
}

#[test]
fn list_glob_filters_the_finder_trash() {
    let b = Box_::new("listglob");
    for n in ["x.log", "y.txt"] {
        fs::write(b.work().join(n), b"x").unwrap();
        assert!(b.run(&["put", n], "").status.success());
    }
    let o = b.run(&["list", "--glob=*.log"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("x.log") && !out(&o).contains("y.txt"),
        "{}",
        out(&o)
    );
}

#[test]
fn list_format_reads_the_finder_trash() {
    let b = Box_::new("listfmt");
    fs::write(b.work().join("x.log"), b"abc").unwrap();
    assert!(b.run(&["put", "x.log"], "").status.success());
    let o = b.run(&["list", "--format={name}|{size}\\n"], "");
    assert!(o.status.success(), "{}", err(&o));
    let line = out(&o).lines().next().unwrap_or_default().to_string();
    let (name, size) = line.split_once('|').expect("one row");
    assert_eq!(name, "x.log");
    assert!(size.parse::<u64>().unwrap() >= 3, "{line}");
}

#[test]
fn finder_list_json_includes_scoped_id() {
    let b = Box_::new("listjsonid");
    fs::write(b.work().join("x.log"), b"abc").unwrap();
    assert!(b.run(&["put", "x.log"], "").status.success());
    let o = b.run(&["list", "--json"], "");
    assert!(o.status.success(), "{}", err(&o));
    let json = out(&o);
    assert!(json.contains("\"id\":\""), "{json}");
}

#[test]
fn finder_match_id_round_trips_a_decomposed_name() {
    let b = Box_::new("idnfd");
    let nfd = "ne\u{301}e.txt";
    fs::write(b.work().join(nfd), b"x").unwrap();
    assert!(b.run(&["put", nfd], "").status.success());
    let listed = b.run(&["list", "--format={id}\\t{name}\\n"], "");
    assert!(listed.status.success(), "{}", err(&listed));
    let row = out(&listed).lines().next().unwrap_or_default().to_string();
    let (id, name) = row.split_once('\t').expect("id and name");
    assert_eq!(name, nfd, "{row}");
    let rm = b.run(&["rm", "--match=id", id], "");
    assert!(rm.status.success(), "{}", err(&rm));
    assert!(!b.finder().join(nfd).exists());
}

#[test]
fn finder_rm_refuses_risky_git_work_without_force_and_dry_run_reports_it() {
    let b = Box_::new("rm-git-risk");
    let repo = b.work().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    fs::write(repo.join("f"), b"x").unwrap();
    assert!(b.run(&["put", "-r", "repo"], "").status.success());

    let dry = b.run(&["rm", "-n", "repo"], "");
    assert_eq!(dry.status.code(), Some(1), "{}", err(&dry));
    assert!(err(&dry).contains("refusing to remove"), "{}", err(&dry));

    let blocked = b.run(&["rm", "repo"], "");
    assert_eq!(blocked.status.code(), Some(1), "{}", err(&blocked));
    assert!(
        err(&blocked).contains("refusing to remove"),
        "{}",
        err(&blocked)
    );
    assert!(err(&blocked).contains("pass -f"), "{}", err(&blocked));
    assert!(out(&b.run(&["list"], "")).contains("repo"));

    let forced = b.run(&["rm", "-f", "repo"], "");
    assert!(forced.status.success(), "{}", err(&forced));
    assert!(!out(&b.run(&["list"], "")).contains("repo"));
}

#[test]
fn verbose_finder_empty_names_the_put_back_place() {
    let b = Box_::new("emptyv");
    fs::write(b.work().join("x.log"), b"abc").unwrap();
    assert!(b.run(&["put", "x.log"], "").status.success());
    let o = b.run(&["empty", "--all", "-v"], "");
    assert!(o.status.success(), "{}", err(&o));
    let line = out(&o).lines().next().unwrap_or_default().to_string();
    assert!(
        line.starts_with("removed ") && line.ends_with("/x.log"),
        "{line}"
    );
    assert!(!line.contains(".Trash"), "{line}");
}

#[test]
fn interactive_finder_empty_of_an_exact_path_honors_the_reply() {
    let b = Box_::new("emptyiexact");
    fs::write(b.work().join("chosen.txt"), b"chosen").unwrap();
    fs::write(b.work().join("kept.txt"), b"kept").unwrap();
    assert!(b
        .run(&["put", "chosen.txt", "kept.txt"], "")
        .status
        .success());

    let no = b.run(&["empty", "-i", "chosen.txt"], "no\n");
    assert!(no.status.success(), "{}", err(&no));
    assert!(
        err(&no).contains("Permanently remove 1 item"),
        "{}",
        err(&no)
    );
    assert!(b.finder().join("chosen.txt").exists());
    assert!(b.finder().join("kept.txt").exists());

    let yes = b.run(&["empty", "-i", "chosen.txt"], "y\n");
    assert!(yes.status.success(), "{}", err(&yes));
    assert!(!b.finder().join("chosen.txt").exists());
    assert!(b.finder().join("kept.txt").exists());
}

#[test]
fn finder_empty_exact_keeps_a_protected_path() {
    let b = Box_::new("emptyexactkeep");
    fs::create_dir_all(b.root.join(".config/rtrash")).unwrap();
    let kept = b.work().join("kept.txt");
    fs::write(
        b.root.join(".config/rtrash/keep"),
        format!("{}\n", kept.display()),
    )
    .unwrap();
    fs::write(&kept, b"kept").unwrap();
    fs::write(b.work().join("other.txt"), b"other").unwrap();
    assert!(b
        .run(&["put", "kept.txt", "other.txt"], "")
        .status
        .success());

    let o = b.run(&["empty", "-f", kept.to_str().unwrap()], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("listed in the keep file"), "{}", err(&o));
    let json = b.run(&["empty", "--json", kept.to_str().unwrap()], "");
    assert!(json.status.success(), "{}", err(&json));
    let body: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(body["removed"], 0, "{body}");
    let rm = b.run(&["rm", "--json", kept.to_str().unwrap()], "");
    assert!(rm.status.success(), "{}", err(&rm));
    let rm_body: serde_json::Value = serde_json::from_slice(&rm.stdout).unwrap();
    assert_eq!(rm_body["removed"], 0, "{rm_body}");
    assert_eq!(rm_body["matches"], serde_json::json!([]), "{rm_body}");
    assert!(b.finder().join("kept.txt").exists());
    assert!(b.finder().join("other.txt").exists());
}

#[test]
fn finder_empty_exact_refuses_duplicate_originals_until_an_id_selects_one() {
    let b = Box_::new("emptyexactambiguous");
    fs::create_dir_all(b.finder()).unwrap();
    for name in ["same one", "same two"] {
        fs::write(b.finder().join(name), name).unwrap();
    }
    let folder = format!("{}/", b.work().to_string_lossy().trim_start_matches('/'));
    let records: Vec<Record> = ["same one", "same two"]
        .into_iter()
        .flat_map(|name| {
            [
                Record {
                    name: name.into(),
                    code: *b"ptbL",
                    value: Value::Ustr(folder.clone()),
                },
                Record {
                    name: name.into(),
                    code: *b"ptbN",
                    value: Value::Ustr("same.txt".into()),
                },
            ]
        })
        .collect();
    fs::write(b.finder().join(".DS_Store"), ds_store::write(&records)).unwrap();
    let original = b.work().join("same.txt");

    let refused = b.run(&["empty", "-f", original.to_str().unwrap()], "");
    assert_eq!(refused.status.code(), Some(2), "{}", err(&refused));
    assert!(
        err(&refused).contains("refusing 2 trash items with original path"),
        "{}",
        err(&refused)
    );
    assert!(b.finder().join("same one").exists());
    assert!(b.finder().join("same two").exists());

    let removed = b.run(
        &["rm", "--id=same one", original.to_str().unwrap(), "--yes"],
        "",
    );
    assert!(removed.status.success(), "{}", err(&removed));
    assert!(!b.finder().join("same one").exists());
    assert!(b.finder().join("same two").exists());
}

/// Odd but valid file names (APFS takes no invalid UTF-8) through put,
/// every list form, restore, rm and empty on the Finder Trash. Each
/// command must finish without a panic; restore brings back the bytes.
#[test]
fn odd_names_survive_the_finder_trash() {
    let names = [
        "new\nline",
        "tab\there",
        "-leading dash",
        "%2F not a slash",
        "e\u{301}cole",
        "\u{202e}txt.exe",
        "emoji \u{1f5d1}",
        "  spaced  ",
    ];
    let b = Box_::new("oddnames");
    let ok = |o: &Output, what: &str| {
        assert!(
            o.status.code() != Some(101) && !err(o).contains("panicked"),
            "{what} panicked: {}",
            err(o)
        );
    };
    for n in names {
        fs::write(b.work().join(n), n.as_bytes()).unwrap();
        let o = b.run(&["put", "--", n], "");
        ok(&o, "put");
        assert!(o.status.success(), "put {n:?}: {}", err(&o));
    }
    for args in [
        &["list"][..],
        &["list", "--json"],
        &["list", "--format={name}\\0{path}\\0{size}\\0"],
        &["list", "--glob=*"],
        &["empty", "-n", "-v", "--all"],
        &["status"],
    ] {
        let o = b.run(args, "");
        ok(&o, &format!("{args:?}"));
        assert!(o.status.success(), "{args:?}: {}", err(&o));
    }
    // The undo log knows every original, so restore by path works before
    // Finder writes any Put Back record.
    let first = b.work().join(names[4]);
    let o = b.run(&["restore", first.to_str().unwrap()], "");
    ok(&o, "restore");
    assert!(o.status.success(), "restore: {}", err(&o));
    assert_eq!(fs::read(&first).unwrap(), names[4].as_bytes());
    // A payload gone from under the trash: the commands still finish.
    let gone = b.finder().join(names[0]);
    if gone.exists() {
        fs::remove_file(&gone).unwrap();
    }
    for args in [
        &["list"][..],
        &["list", "--json"],
        &["empty", "-n", "-v", "--all"],
    ] {
        ok(
            &b.run(args, ""),
            &format!("{args:?} after a payload vanished"),
        );
    }
    let o = b.run(&["rm", "--glob", "*"], "");
    ok(&o, "rm");
    let o = b.run(&["empty", "--all", "-v"], "");
    ok(&o, "empty");
    assert!(o.status.success(), "{}", err(&o));
}

#[test]
fn list_show_trashpath_names_the_item_in_the_finder_trash() {
    let b = Box_::new("showtrash");
    fs::write(b.work().join("seen.txt"), b"seen").unwrap();
    let o = b.run(&["put", "seen.txt"], "");
    assert!(o.status.success(), "{}", err(&o));
    let o = b.run(&["list", "--show-trashpath"], "");
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    let at = text.lines().find_map(|l| l.strip_prefix("  trash: "));
    let at = at.unwrap_or_else(|| panic!("{text}"));
    assert!(at.ends_with(".Trash/seen.txt"), "{text}");
    assert!(Path::new(at).exists(), "{text}");
    let o = b.run(&["list", "--json", "--show-trashpath"], "");
    assert!(out(&o).contains(".Trash/seen.txt\""), "{}", out(&o));
}

/// Under `RTRASH_NO_PERMANENT` the Finder Trash keeps everything: empty
/// and rm refuse, the size cap after a put keeps the older item, and a
/// restore that would overwrite a file fails with both copies intact.
#[test]
fn no_permanent_guard_covers_the_finder_trash() {
    let b = Box_::new("noperm");
    for (n, len) in [("old.bin", 60_000), ("new.bin", 60_000), ("pg.txt", 3)] {
        fs::write(b.work().join(n), vec![b'x'; len]).unwrap();
    }
    assert!(b.run(&["put", "old.bin", "pg.txt"], "").status.success());
    for args in [
        &["empty", "--all"][..],
        &["empty", "--max-size=10K"],
        &["rm", "--name=old.bin"],
    ] {
        let o = b.run_guarded(args, None);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", err(&o));
        assert!(err(&o).contains("RTRASH_NO_PERMANENT"), "{args:?}");
        assert!(b.finder().join("old.bin").exists(), "{args:?}");
    }
    let o = b.run_guarded(&["put", "new.bin"], Some("100K"));
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.finder().join("new.bin").exists());
    assert!(b.finder().join("old.bin").exists(), "the cap removed it");
    assert!(err(&o).contains("RTRASH_NO_PERMANENT"), "{}", err(&o));
    fs::write(b.work().join("pg.txt"), b"newer").unwrap();
    let o = b.run_guarded(&["restore", "--name=pg.txt", "-f"], None);
    assert!(!o.status.success(), "{}", out(&o));
    assert!(err(&o).contains("RTRASH_NO_PERMANENT"), "{}", err(&o));
    assert_eq!(fs::read(b.work().join("pg.txt")).unwrap(), b"newer");
    assert!(b.finder().join("pg.txt").exists());
}

/// The cap on permanent deletions counts Finder Trash matches first: an
/// rm or empty past it refuses and leaves every item.
#[test]
fn max_count_refuses_finder_rm_and_empty_past_the_cap() {
    let b = Box_::new("maxcount");
    let names = ["fc-a", "fc-b", "fc-c"];
    for n in names {
        fs::write(b.work().join(n), n).unwrap();
    }
    fs::write(b.work().join("other.dat"), b"o").unwrap();
    assert!(b
        .run(&["put", "fc-a", "fc-b", "fc-c", "other.dat"], "")
        .status
        .success());
    let cap2 = [("RTRASH_MAX_PERMANENT", "2")];
    for (args, envs, says) in [
        (
            &["rm", "--max-count=2", "--glob", "fc-*"][..],
            &[][..],
            "3 items would be deleted",
        ),
        (
            &["rm", "--glob", "fc-*"][..],
            &cap2[..],
            "3 items would be deleted",
        ),
        (
            &["empty", "--all"][..],
            &cap2[..],
            "4 items would be deleted",
        ),
    ] {
        let o = b.run_env(args, envs);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", err(&o));
        assert!(err(&o).contains(says), "{}", err(&o));
        assert!(
            names.iter().all(|n| b.finder().join(n).exists()),
            "{args:?}"
        );
    }
    let o = b.run_env(&["rm", "--max-count=1", "fc-a"], &cap2);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("fc-a").exists());
    let cap3 = [("RTRASH_MAX_PERMANENT", "3")];
    let o = b.run_env(&["empty", "--all"], &cap3);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join("fc-b").exists() && !b.finder().join("fc-c").exists());
}

/// `RTRASH_ALLOW_ROOTS` on the Finder Trash: put keeps to the roots
/// through the unresolved temp dir (on macOS /var leads to /private/var)
/// and refuses a symlinked folder that leads out; rm refuses an item with
/// no Put Back place; restore --to keeps inside; empty refuses.
#[test]
fn allow_roots_keeps_finder_put_restore_and_rm_inside() {
    let b = Box_::new("allowroots");
    let (inside, outside) = (b.work().join("fa-in"), b.work().join("fa-out"));
    fs::create_dir_all(&inside).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, inside.join("fa-link")).unwrap();
    for f in ["fa-in/fa-a", "fa-out/fa-b"] {
        fs::write(b.work().join(f), f).unwrap();
    }
    // The scope names the root as the temp dir spells it, not resolved.
    let scope_s = inside.display().to_string();
    let scope = [("RTRASH_ALLOW_ROOTS", scope_s.as_str())];
    // A refusal names one outside path and leaves the trash as it was
    // just before the call.
    let finder = b.finder();
    let refused = |args: &[&str]| {
        let lines = [(common::OUTSIDE, 1)];
        common::assert_refused_unchanged(&args, &[finder.as_path()], 2, &lines, || {
            b.run_env(args, &scope)
        });
    };
    refused(&["put", "fa-in/fa-a", "fa-out/fa-b"]);
    refused(&["put", "fa-in/fa-link/fa-b"]);
    let o = b.run_env(&["put", "fa-in/fa-a"], &scope);
    assert!(o.status.success(), "{}", err(&o));
    assert!(b.finder().join("fa-a").exists());
    // fa-b goes in unscoped, so the put log records an origin outside;
    // fa-c lands in the trash by hand, so it has no origin at all and
    // counts as outside. fa-a came from inside, so only --to refuses it.
    let o = b.run_env(&["put", "fa-out/fa-b"], &[]);
    assert!(o.status.success(), "{}", err(&o));
    fs::write(b.finder().join("fa-c"), "fa-c").unwrap();
    let to_out = format!("--to={}", outside.display());
    for (args, item) in [
        (&["rm", "--match=glob", "fa-b"][..], "fa-b"),
        (&["rm", "--match=glob", "fa-c"][..], "fa-c"),
        (&["restore", &to_out, "fa-a"][..], "fa-a"),
    ] {
        refused(args);
        assert!(b.finder().join(item).exists(), "{args:?}");
    }
    let o = b.run_env(&["empty", "--all"], &scope);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(b.finder().join("fa-a").exists());
    let to_in = format!("--to={}", inside.display());
    let o = b.run_env(&["restore", &to_in, "fa-a"], &scope);
    assert!(o.status.success(), "{}", err(&o));
    assert!(inside.join("fa-a").exists() && !b.finder().join("fa-a").exists());
}

/// `status --check` on the Finder Trash says it has no records to check,
/// exits 0 and touches nothing; `--fix` the same.
#[test]
fn status_check_explains_the_finder_trash_has_no_records() {
    let b = Box_::new("fcheck");
    fs::write(b.work().join("fk-a"), "fk-a").unwrap();
    assert!(b.run(&["put", "fk-a"], "").status.success());
    for args in [&["status", "--check"][..], &["status", "--check", "--fix"]] {
        let o = b.run(args, "");
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", err(&o));
        assert!(err(&o).contains("no .trashinfo records"), "{}", err(&o));
        assert!(b.finder().join("fk-a").exists(), "{args:?}");
    }
}

#[test]
fn finder_rm_keeps_an_item_that_took_the_name_while_it_asked() {
    let b = Box_::new("rm-retaken");
    fs::write(b.work().join("a.o"), b"first").unwrap();
    let o = b.run(&["put", "a.o"], "");
    assert!(o.status.success(), "{}", err(&o));
    let mut cmd = common::rtrash_real(common::Real::Finder);
    cmd.env_remove("RTRASH_DRM")
        .args(["rm", "-i", "a.o"])
        .current_dir(b.work())
        .env("HOME", &b.root)
        .env("XDG_DATA_HOME", b.root.join("xdg"))
        .env("XDG_CONFIG_HOME", b.root.join(".config"))
        .env("RTRASH_MACOS_TRASH", "finder")
        .env("RTRASH_OSASCRIPT", b.root.join("osascript"))
        .env("XDG_STATE_HOME", b.root.join("state"))
        .env_remove("RTRASH_MAX_PERMANENT")
        .env_remove("RTRASH_ALLOW_ROOTS");
    let mut rm = common::Asking::spawn(&mut cmd);
    // rm has read the Finder Trash once it asks.
    rm.wait_for("(y/N) ");
    // Meanwhile Finder gives the name to another item.
    fs::write(b.root.join("a.o.new"), b"second").unwrap();
    fs::rename(b.root.join("a.o.new"), b.finder().join("a.o")).unwrap();
    let (status, rest) = rm.answer("y\n");
    assert!(!status.success(), "{rest}");
    assert!(rest.contains("changed in the trash"), "{rest}");
    assert_eq!(fs::read(b.finder().join("a.o")).unwrap(), b"second");
}

/// A repository that takes the name of a listed item while rm asks stays,
/// whichever of the two checks (the git scan or the identity) meets it first.
#[test]
fn finder_rm_keeps_a_repository_that_took_the_name_while_it_asked() {
    if !common::have_git() {
        return;
    }
    let b = Box_::new("rm-retaken-git");
    fs::write(b.work().join("rr"), b"plain").unwrap();
    let o = b.run(&["put", "rr"], "");
    assert!(o.status.success(), "{}", err(&o));
    let mut cmd = common::rtrash_real(common::Real::Finder);
    cmd.env_remove("RTRASH_DRM")
        .args(["rm", "-i", "rr"])
        .current_dir(b.work())
        .env("HOME", &b.root)
        .env("XDG_DATA_HOME", b.root.join("xdg"))
        .env("XDG_CONFIG_HOME", b.root.join(".config"))
        .env("RTRASH_MACOS_TRASH", "finder")
        .env("RTRASH_OSASCRIPT", b.root.join("osascript"))
        .env("XDG_STATE_HOME", b.root.join("state"))
        .env_remove("RTRASH_MAX_PERMANENT")
        .env_remove("RTRASH_ALLOW_ROOTS");
    let mut rm = common::Asking::spawn(&mut cmd);
    rm.wait_for("(y/N) ");
    let repo = b.root.join("rr.new");
    fs::create_dir(&repo).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &b.root)
        .output();
    if !init.is_ok_and(|o| o.status.success()) {
        let _ = rm.answer("n\n");
        common::skip("git unavailable; skipping");
        return;
    }
    fs::write(repo.join("f"), b"work").unwrap();
    fs::remove_file(b.finder().join("rr")).unwrap();
    fs::rename(&repo, b.finder().join("rr")).unwrap();
    let (status, rest) = rm.answer("y\n");
    assert!(!status.success(), "{rest}");
    assert_eq!(fs::read(b.finder().join("rr").join("f")).unwrap(), b"work");
}

/// The Git scan can take long enough for a Finder name to change hands.
/// A change made at the end of that scan must fail the identity check that
/// immediately follows it.
#[test]
fn finder_rm_rechecks_identity_after_the_git_scan() {
    if !common::have_git() {
        return;
    }
    let b = Box_::new("rm-recheck-after-git");
    let repo = b.work().join("repo");
    fs::create_dir(&repo).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &b.root)
        .output();
    if !init.is_ok_and(|o| o.status.success()) {
        common::skip("git unavailable; skipping");
        return;
    }
    let put = b.run(&["put", "-r", "repo"], "");
    assert!(put.status.success(), "{}", err(&put));
    let payload = b.finder().join("repo");
    let out = b.run_env(
        &["rm", "-y", "repo"],
        &[("RTRASH_TEST_AFTER_PROBE", payload.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(1), "{}", err(&out));
    assert!(err(&out).contains("changed in the trash"), "{}", err(&out));
    assert!(payload.join(".rtrash-probe-seam").is_file());
}

/// Finder rm refuses an item that holds dirty git work, as rm on a
/// FreeDesktop trash does, in a dry run too; `-f` removes it.
#[test]
fn finder_rm_refuses_a_repository_that_holds_risky_work() {
    if !common::have_git() {
        return;
    }
    let b = Box_::new("rm-git");
    let repo = b.work().join("fr-repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &b.root)
            .output()
            .unwrap()
    };
    if !git(&["init", "-q"]).status.success() {
        common::skip("git unavailable; skipping");
        return;
    }
    fs::write(repo.join("f"), b"x").unwrap();
    fs::write(b.work().join("spared.txt"), b"spared").unwrap();
    let o = b.run(&["put", "-r", "fr-repo", "spared.txt"], "");
    assert!(o.status.success(), "{}", err(&o));
    let kept = b.finder().join("fr-repo");
    assert!(kept.join("f").exists());
    for args in [
        &["rm", "--match=glob", "fr-repo"][..],
        &["rm", "-n", "--match=glob", "fr-repo"][..],
        &["rm", "-y", "--match=glob", "fr-repo"][..],
    ] {
        let o = b.run(args, "");
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", err(&o));
        assert!(
            err(&o).contains("refusing to remove"),
            "{args:?}: {}",
            err(&o)
        );
        assert!(err(&o).contains("-f"), "{args:?}: {}", err(&o));
        assert!(kept.join("f").exists(), "{args:?}");
    }
    let o = b.run(&["rm", "-f", "--match=glob", "fr-repo"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!kept.exists());
}

/// The id that list prints for a name Finder stored decomposed is the id
/// rm's `--match=id` reads: both hash the composed name.
#[test]
fn a_finder_id_hashes_the_composed_name() {
    let b = Box_::new("nfc-id");
    let nfd = "ne\u{301}e.txt";
    let f = b.work().join(nfd);
    fs::write(&f, b"x").unwrap();
    assert!(b.run(&["put", nfd], "").status.success());
    b.put_back(nfd, &f);
    let o = b.run(&["list", "--format={id}\\n"], "");
    assert!(o.status.success(), "{}", err(&o));
    let id = out(&o).lines().next().unwrap_or_default().to_string();
    assert!(id.contains('@'), "{}", out(&o));
    assert!(!id.contains("e%CC%81"), "decomposed bytes in the id: {id}");
    let o = b.run(&["rm", "--match=id", &id], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(!b.finder().join(nfd).exists());
}

/// A low-space put names git work an earlier put left in the Finder trash,
/// not only the work of this put, and does not point at removing it.
#[test]
fn a_low_space_finder_put_names_risky_work_already_in_the_trash() {
    if !common::have_git() {
        return;
    }
    let b = Box_::new("low-old-risk");
    let repo = b.work().join("old-repo");
    fs::create_dir(&repo).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &b.root)
        .output();
    if !init.is_ok_and(|o| o.status.success()) {
        common::skip("git unavailable; skipping");
        return;
    }
    fs::write(repo.join("f"), b"x").unwrap();
    let o = b.run(&["put", "-r", "old-repo"], "");
    assert!(o.status.success(), "{}", err(&o));
    let plain = b.work().join("plain.bin");
    fs::write(&plain, "z".repeat(20_000)).unwrap();
    let mut c = common::rtrash_real(common::Real::Finder);
    c.env_remove("RTRASH_DRM")
        .arg("put")
        .arg(&plain)
        .current_dir(b.work())
        .env("HOME", &b.root)
        .env("XDG_DATA_HOME", b.root.join("xdg"))
        .env("XDG_CONFIG_HOME", b.root.join(".config"))
        .env("XDG_STATE_HOME", b.root.join("state"))
        .env("RTRASH_MACOS_TRASH", "finder")
        .env("RTRASH_OSASCRIPT", b.root.join("osascript"))
        .env("RTRASH_TEST_FS", format!("45000:{}", b.root.display()));
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let text = err(&o);
    assert!(
        text.contains("is low (")
            && text.contains("would lose the work")
            && text.contains("old-repo")
            && !text.contains("plain.bin")
            && !text.contains("rtrash rm"),
        "{text}"
    );
}

/// An undo log that cannot be written does not hide git work: the put still
/// names each repository, and does not promise `undo`.
#[test]
fn an_unwritable_undo_log_still_names_the_git_work_it_moved() {
    if !common::have_git() {
        return;
    }
    let b = Box_::new("log-fail-risk");
    let repo = b.work().join("old-repo");
    fs::create_dir(&repo).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &b.root)
        .output();
    if !init.is_ok_and(|o| o.status.success()) {
        common::skip("git unavailable; skipping");
        return;
    }
    fs::write(repo.join("f"), b"x").unwrap();
    let state = b.root.join("state");
    fs::write(&state, b"not a directory").unwrap();
    let o = b.run(&["put", "-r", "old-repo"], "");
    let text = err(&o);
    assert!(o.status.success(), "{text}");
    assert!(!repo.exists(), "{text}");
    assert!(text.contains("could not be written"), "{text}");
    assert!(
        text.contains("'")
            && text.contains("old-repo")
            && text.contains("contains a git repository"),
        "{text}"
    );
    assert!(!text.contains("`rtrash undo` brings it back"), "{text}");
}
