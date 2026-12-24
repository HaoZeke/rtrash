//! `rtrash scan` lists regenerable build and cache directories and
//! moves them only when `--trash` is given.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# a cache\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let root = common::scratch_dir("scan", tag);
        fs::create_dir_all(root.join("work")).unwrap();
        let root = fs::canonicalize(&root).unwrap_or(root);
        Scratch(root)
    }

    fn home(&self) -> &Path {
        &self.0
    }

    fn work(&self) -> PathBuf {
        self.0.join("work")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn plant(work: &Path) {
    fs::create_dir_all(work.join("keep")).unwrap();
    fs::write(work.join("keep/file.txt"), b"keep").unwrap();
    fs::create_dir_all(work.join("proj/target/debug")).unwrap();
    fs::write(work.join("proj/Cargo.toml"), b"[package]\nname=\"p\"\n").unwrap();
    fs::write(work.join("proj/target/CACHEDIR.TAG"), TAG).unwrap();
    fs::write(work.join("proj/target/debug/foo"), b"obj").unwrap();
    fs::create_dir_all(work.join("other/target")).unwrap();
    fs::write(work.join("other/Cargo.toml"), b"[package]\nname=\"o\"\n").unwrap();
    fs::write(work.join("other/target/notes.txt"), b"not a build").unwrap();
    fs::create_dir_all(work.join("env/.venv/lib")).unwrap();
    fs::write(work.join("env/.venv/pyvenv.cfg"), b"home = /usr\n").unwrap();
    fs::write(work.join("env/.venv/lib/x"), b"py").unwrap();
    fs::create_dir_all(work.join("bare/.venv/lib")).unwrap();
    fs::write(work.join("bare/.venv/lib/x"), b"no marker").unwrap();
    fs::create_dir_all(work.join("js/node_modules/pkg")).unwrap();
    fs::write(work.join("js/node_modules/pkg/index.js"), b"1").unwrap();
    fs::create_dir_all(work.join("pkg/__pycache__")).unwrap();
    fs::write(work.join("pkg/__pycache__/m.pyc"), b"pyc").unwrap();
    fs::create_dir_all(work.join("cache/inside")).unwrap();
    fs::write(work.join("cache/CACHEDIR.TAG"), TAG).unwrap();
    fs::write(work.join("cache/inside/blob"), b"cached").unwrap();
    fs::create_dir_all(work.join("Zotero/storage/AB12/node_modules/pkg")).unwrap();
    fs::write(work.join("Zotero/storage/AB12/x.pdf"), b"%PDF").unwrap();
    fs::write(
        work.join("Zotero/storage/AB12/node_modules/pkg/index.js"),
        b"1",
    )
    .unwrap();
    fs::create_dir_all(work.join(".git/objects/ab")).unwrap();
    fs::write(work.join(".git/objects/ab/cd"), b"blob").unwrap();
}

fn run(home: &Path, args: &[&str]) -> Output {
    common::rtrash(home)
        .args(args)
        .current_dir(home.join("work"))
        .output()
        .expect("run rtrash")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn shows(text: &str, path: &Path) -> bool {
    row_kind(text, path).is_some()
}

/// The kind column of the human row whose path is `path`.
fn row_kind(text: &str, path: &Path) -> Option<String> {
    let path = plain_shown(path);
    text.lines().find_map(|line| {
        let (_, rest) = line.split_once("  ")?;
        let (kind, name) = rest.split_once("  ")?;
        (name == path).then(|| kind.to_string())
    })
}

#[test]
fn help_names_the_default_and_the_trash_flag() {
    let home = Scratch::new("help");
    let out = run(home.home(), &["scan", "--help"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let help = stdout(&out);
    assert!(help.contains("--trash"), "{help}");
    assert!(help.contains("--dry-run"), "{help}");
    assert!(help.contains("default"), "{help}");
    assert!(
        help.contains("CACHEDIR.TAG") || help.contains("du --artefacts"),
        "{help}"
    );
    assert!(help.contains("--xdev"), "{help}");
    assert!(
        help.contains("1 directory could not be read under DIR"),
        "{help}"
    );
    assert!(
        help.contains("\"directories\" when the count is not 1"),
        "{help}"
    );
    assert!(
        help.contains("A file that cannot be stat'd is counted in that line too"),
        "{help}"
    );
    assert!(
        help.contains("missing or cannot be reached as a path"),
        "{help}"
    );
    assert!(
        help.contains("a parent that is not a directory or cannot be searched"),
        "{help}"
    );
    assert!(!help.contains("1 when a DIR cannot be read"), "{help}");
    let top = run(home.home(), &["--help"]);
    assert!(top.status.success(), "{}", stderr(&top));
    assert!(stdout(&top).contains("scan"), "{}", stdout(&top));
}

#[test]
fn scan_lists_build_caches_and_leaves_them_in_place() {
    let home = Scratch::new("list");
    let work = home.work();
    plant(&work);
    let out = run(home.home(), &["scan", work.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = stdout(&out);
    let target = work.join("proj").join("target");
    let venv = work.join("env").join(".venv");
    let modules = work.join("js").join("node_modules");
    let pyc = work.join("pkg").join("__pycache__");
    let cache = work.join("cache");
    assert_eq!(
        row_kind(&listed, &target).as_deref(),
        Some("cargo-target"),
        "{listed}"
    );
    assert_eq!(
        row_kind(&listed, &venv).as_deref(),
        Some("python-env"),
        "{listed}"
    );
    assert_eq!(
        row_kind(&listed, &modules).as_deref(),
        Some("node-modules"),
        "{listed}"
    );
    assert_eq!(
        row_kind(&listed, &pyc).as_deref(),
        Some("python-cache"),
        "{listed}"
    );
    assert_eq!(
        row_kind(&listed, &cache).as_deref(),
        Some("cache"),
        "{listed}"
    );
    assert!(
        !shows(&listed, &work.join("other").join("target")),
        "{listed}"
    );
    assert!(
        !shows(&listed, &work.join("bare").join(".venv")),
        "{listed}"
    );
    assert!(!listed.contains("Zotero"), "{listed}");
    assert!(!listed.contains(".git"), "{listed}");
    assert!(
        !shows(&listed, &work.join("keep").join("file.txt")),
        "{listed}"
    );
    assert_eq!(listed.lines().count(), 5, "{listed}");
    assert!(
        target.join("debug/foo").is_file(),
        "a list moved a build file"
    );
    assert!(work.join("keep/file.txt").is_file());
    assert!(work.join("Zotero/storage/AB12/x.pdf").is_file());
    assert!(
        !home.home().join("xdg/Trash").exists(),
        "a list created a trash"
    );
    assert!(!stderr(&out).contains("would trash"), "{}", stderr(&out));
}

#[test]
fn scan_of_the_working_directory_lists_the_same_caches() {
    let home = Scratch::new("cwd");
    let work = home.work();
    plant(&work);
    let out = run(home.home(), &["scan"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = stdout(&out);
    assert!(
        shows(&listed, &work.join("proj").join("target")),
        "{listed}"
    );
    assert!(
        shows(&listed, &work.join("js").join("node_modules")),
        "{listed}"
    );
    assert!(work.join("proj/target/debug/foo").is_file());
}

#[test]
fn json_and_nul_list_the_same_directories() {
    let home = Scratch::new("formats");
    let work = home.work();
    plant(&work);
    let target = work.join("proj").join("target");
    let json = run(home.home(), &["scan", "--json", work.to_str().unwrap()]);
    assert!(json.status.success(), "{}", stderr(&json));
    let expected = [
        (plain_shown(&target), "cargo-target"),
        (plain_shown(&work.join("env").join(".venv")), "python-env"),
        (
            plain_shown(&work.join("js").join("node_modules")),
            "node-modules",
        ),
        (
            plain_shown(&work.join("pkg").join("__pycache__")),
            "python-cache",
        ),
        (plain_shown(&work.join("cache")), "cache"),
    ];
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(rows.len(), expected.len(), "{rows:?}");
    assert!(!stdout(&json).contains("Zotero"), "{}", stdout(&json));
    let table = run(home.home(), &["scan", work.to_str().unwrap()]);
    assert!(table.status.success(), "{}", stderr(&table));
    let listed = stdout(&table);
    assert_eq!(listed.lines().count(), expected.len(), "{listed}");
    for (path, kind) in &expected {
        let row = rows
            .iter()
            .find(|row| row["path"].as_str() == Some(path.as_str()))
            .unwrap_or_else(|| panic!("missing {path} in {rows:?}"));
        assert_eq!(row["kind"].as_str(), Some(*kind), "{row}");
        assert!(row["apparent"].as_u64().unwrap() > 0, "{row}");
        let size = rtrash::util::format_bytes(row["disk"].as_u64().unwrap());
        let line = format!("{size}  {kind}  {path}");
        assert!(listed.lines().any(|s| s == line), "{listed}");
    }
    let zero = run(home.home(), &["scan", "-0", work.to_str().unwrap()]);
    assert!(zero.status.success(), "{}", stderr(&zero));
    let body = String::from_utf8(zero.stdout).unwrap();
    assert!(body.ends_with('\0'), "missing final NUL");
    let mut paths: Vec<_> = body.split_terminator('\0').collect();
    let mut names = expected.each_ref().map(|(path, _)| path.as_str());
    paths.sort_unstable();
    names.sort_unstable();
    assert_eq!(paths, names);
    assert!(target.join("debug/foo").is_file());
}

#[test]
fn exclude_drops_a_name_and_a_zotero_root_is_not_entered() {
    let home = Scratch::new("exclude");
    let work = home.work();
    plant(&work);
    let out = run(
        home.home(),
        &["scan", "--exclude", "node_modules", work.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = stdout(&out);
    assert!(
        !shows(&listed, &work.join("js").join("node_modules")),
        "{listed}"
    );
    assert!(
        shows(&listed, &work.join("proj").join("target")),
        "{listed}"
    );
    let zotero = work.join("Zotero");
    let skipped = run(home.home(), &["scan", zotero.to_str().unwrap()]);
    assert!(skipped.status.success(), "{}", stderr(&skipped));
    assert!(stdout(&skipped).trim().is_empty(), "{}", stdout(&skipped));
    assert!(
        stderr(&skipped).contains("excluded"),
        "{}",
        stderr(&skipped)
    );
    assert!(zotero
        .join("storage/AB12/node_modules/pkg/index.js")
        .is_file());
}

#[test]
fn trash_moves_only_the_listed_directories() {
    let home = Scratch::new("trash");
    let work = home.work();
    plant(&work);
    let out = run(
        home.home(),
        &["scan", "--trash", "--home-only", work.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("moved"), "{}", stderr(&out));
    for rel in [
        "proj/target",
        "env/.venv",
        "js/node_modules",
        "pkg/__pycache__",
        "cache",
    ] {
        assert!(!work.join(rel).exists(), "{rel} stayed: {}", stdout(&out));
    }
    assert!(
        work.join("keep/file.txt").is_file(),
        "trash took a file that was not listed"
    );
    assert!(work.join("proj/Cargo.toml").is_file());
    assert!(work.join("other/target/notes.txt").is_file());
    assert!(work.join("bare/.venv/lib/x").is_file());
    assert!(work.join("Zotero/storage/AB12/x.pdf").is_file());
    assert!(work.join(".git/objects/ab/cd").is_file());
    #[cfg(unix)]
    {
        let files = home.home().join("xdg/Trash/files");
        for name in ["target", ".venv", "node_modules", "__pycache__", "cache"] {
            assert!(files.join(name).is_dir(), "{name} is not in the trash");
        }
    }
    let again = run(home.home(), &["scan", work.to_str().unwrap()]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(
        stdout(&again).trim().is_empty(),
        "a second scan still listed {}",
        stdout(&again)
    );
}

#[test]
fn scanning_a_cache_directory_itself_lists_that_directory() {
    let home = Scratch::new("root");
    let work = home.work();
    plant(&work);
    let target = work.join("proj").join("target");
    let out = run(home.home(), &["scan", target.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = stdout(&out);
    assert_eq!(
        row_kind(&listed, &target).as_deref(),
        Some("cargo-target"),
        "{listed}"
    );
    assert!(
        !shows(&listed, &target.join("debug").join("foo")),
        "{listed}"
    );
    assert_eq!(listed.lines().count(), 1, "{listed}");
    assert!(target.join("debug/foo").is_file());
}

#[test]
fn trash_and_dry_run_together_move_nothing() {
    let home = Scratch::new("both");
    let work = home.work();
    plant(&work);
    let out = run(
        home.home(),
        &["scan", "--trash", "--dry-run", work.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(work.join("proj/target/debug/foo").is_file());
    assert!(!home.home().join("xdg/Trash").exists());
}

#[test]
fn a_missing_directory_is_an_error_and_an_unknown_flag_is_usage() {
    let home = Scratch::new("usage");
    let missing = home.work().join("no-such");
    let out = run(home.home(), &["scan", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("no-such"), "{}", stderr(&out));
    let bad = run(home.home(), &["scan", "--not-a-flag"]);
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
    let slash = run(home.home(), &["scan", "--exclude=a/b"]);
    assert_eq!(slash.status.code(), Some(2), "{}", stderr(&slash));
}

/// Scratch canonicalizes, which on Windows is a `\\?\` path. Messages
/// use the plain form of that path.
fn plain_shown(path: &Path) -> String {
    rtrash::util::plain_path(path).display().to_string()
}

fn assert_scan_cannot_reach(home: &Scratch, operand: &Path) {
    let out = run(home.home(), &["scan", operand.to_str().unwrap()]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains(&plain_shown(operand)), "{err}");
    #[cfg(unix)]
    assert!(err.contains("Not a directory"), "{err}");
    assert!(!err.contains("could not be read under"), "{err}");
}

/// A parent that is a file is not a directory, so `scan file/child` exits 1.
/// `scan file/child/grand` exits 1 because that operand's parent cannot be
/// canonicalized.
#[test]
fn a_path_through_a_file_exits_1() {
    let home = Scratch::new("notdir");
    let file = home.work().join("file");
    fs::write(&file, b"x").unwrap();
    assert_scan_cannot_reach(&home, &file.join("child"));
    assert_scan_cannot_reach(&home, &file.join("child").join("grand"));
}

#[cfg(unix)]
fn shut_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
}

#[cfg(unix)]
fn open_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
}

#[cfg(unix)]
struct OpenOnDrop(PathBuf);

#[cfg(unix)]
impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        open_dir(&self.0);
    }
}

/// A directory the walk cannot read is not named. The line is the count
/// and the scan root: `1 directory could not be read under` that root.
#[cfg(unix)]
#[test]
fn an_unreadable_directory_is_counted_under_the_scan_root() {
    if unsafe { libc::geteuid() } == 0 {
        common::skip("root can read mode 000");
        return;
    }
    let home = Scratch::new("unread");
    let work = home.work();
    let hid = work.join("hid");
    shut_dir(&hid);
    let _open = OpenOnDrop(hid.clone());
    let out = run(home.home(), &["scan", work.to_str().unwrap()]);
    let err = stderr(&out);
    let listed = stdout(&out);
    assert!(out.status.success(), "{err}");
    let one = format!("1 directory could not be read under {}", work.display());
    assert!(err.contains(&one), "{err}");
    assert!(!err.contains(&hid.display().to_string()), "{err}");
    assert!(!listed.contains(&hid.display().to_string()), "{listed}");
    let other = work.join("hid2");
    shut_dir(&other);
    let _open2 = OpenOnDrop(other.clone());
    let out = run(home.home(), &["scan", work.to_str().unwrap()]);
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    let two = format!("2 directories could not be read under {}", work.display());
    assert!(err.contains(&two), "{err}");
    assert!(!err.contains(&hid.display().to_string()), "{err}");
    assert!(!err.contains(&other.display().to_string()), "{err}");
}

/// The operand itself is mode 000: it exists, it cannot be listed, and
/// the scan counts it under its own path and exits 0.
#[cfg(unix)]
#[test]
fn a_mode_000_directory_operand_exits_0() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        common::skip("root can read mode 000");
        return;
    }
    let home = Scratch::new("operand");
    let dir = home.work().join("shutroot");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("kept"), b"x").unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let _open = OpenOnDrop(dir.clone());
    let out = run(home.home(), &["scan", dir.to_str().unwrap()]);
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    let line = format!("1 directory could not be read under {}", dir.display());
    assert!(err.contains(&line), "{err}");
    assert!(
        !err.contains(&dir.join("kept").display().to_string()),
        "{err}"
    );
}

#[cfg(unix)]
fn cache_dir(work: &Path, name: &str) -> PathBuf {
    let dir = work.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("CACHEDIR.TAG"), TAG).unwrap();
    fs::write(dir.join("payload"), b"p").unwrap();
    dir
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn stamp(path: &Path) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).unwrap();
    (meta.ctime(), meta.ctime_nsec())
}

#[cfg(unix)]
#[test]
fn an_unlistable_directory_is_not_trashed() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        common::skip("root can list mode 0311");
        return;
    }
    let home = Scratch::new("unlist");
    let cache = cache_dir(&home.work(), "cache");
    let hid = cache.join("hid");
    fs::create_dir(&hid).unwrap();
    fs::write(hid.join("x"), b"x").unwrap();
    fs::set_permissions(&hid, fs::Permissions::from_mode(0o311)).unwrap();
    let before = stamp(&hid);
    let out = run(
        home.home(),
        &[
            "scan",
            "--trash",
            "--home-only",
            home.work().to_str().unwrap(),
        ],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!("cannot trash '{}'", cache.display())),
        "{err}"
    );
    assert!(hid.join("x").is_file(), "the cache was trashed: {err}");
    assert_eq!(mode_of(&hid), 0o311, "{err}");
    assert_eq!(stamp(&hid), before, "{err}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn global_state() -> std::fs::File {
    use std::os::unix::io::AsRawFd;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("rtrash-global-state.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    file
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn root_ok(args: &[&str]) -> bool {
    let root = unsafe { libc::geteuid() } == 0;
    let mut cmd = std::process::Command::new(if root { args[0] } else { "sudo" });
    if !root {
        cmd.arg("-n");
    }
    cmd.args(if root { &args[1..] } else { args })
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn bind(src: &Path, dst: &Path) -> bool {
    root_ok(&[
        "mount",
        "--bind",
        src.to_str().unwrap(),
        dst.to_str().unwrap(),
    ])
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct Unmounts(Vec<PathBuf>);

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Drop for Unmounts {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = root_ok(&["umount", "-l", path.to_str().unwrap()]);
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_bind_inside_a_cache_is_not_trashed_and_a_clean_cache_is() {
    use std::os::unix::fs::MetadataExt;
    let _global = global_state();
    let home = Scratch::new("bind");
    let work = home.work();
    let bad = cache_dir(&work, "bad");
    let good = cache_dir(&work, "good");
    let src_dir = work.join("src-dir");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("inner"), b"dir-bytes").unwrap();
    let src_file = work.join("src-file");
    fs::write(&src_file, b"file-bytes").unwrap();
    let dir_at = bad.join("dir-bind");
    let file_at = bad.join("file-bind");
    fs::create_dir(&dir_at).unwrap();
    fs::write(&file_at, b"placeholder").unwrap();
    if !bind(&src_dir, &dir_at) || !bind(&src_file, &file_at) {
        common::skip("a bind mount cannot be made");
        return;
    }
    let _um = Unmounts(vec![file_at.clone(), dir_at.clone()]);
    assert_eq!(
        fs::symlink_metadata(&file_at).unwrap().dev(),
        fs::symlink_metadata(&bad).unwrap().dev(),
        "the file bind left the cache device"
    );
    let listed = run(home.home(), &["scan", work.to_str().unwrap()]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let text = stdout(&listed);
    assert!(shows(&text, &bad) && shows(&text, &good), "{text}");
    assert!(
        !stderr(&listed).contains("cannot trash"),
        "{}",
        stderr(&listed)
    );
    let out = run(
        home.home(),
        &["scan", "--trash", "--home-only", work.to_str().unwrap()],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("cannot trash"), "{err}");
    assert!(err.contains("is on another device or mount"), "{err}");
    assert!(!err.contains("refusing to unlink"), "{err}");
    assert!(err.contains(&bad.display().to_string()), "{err}");
    assert!(bad.join("payload").is_file(), "the bound cache was trashed");
    assert_eq!(fs::read(src_dir.join("inner")).unwrap(), b"dir-bytes");
    assert_eq!(fs::read(&src_file).unwrap(), b"file-bytes");
    assert!(!good.exists(), "the clean cache stayed: {err}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_refused_cache_keeps_a_mode_0500_directory() {
    use std::os::unix::fs::PermissionsExt;
    let _global = global_state();
    let home = Scratch::new("mode");
    let work = home.work();
    let cache = cache_dir(&work, "cache");
    let locked = cache.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("x"), b"x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let before = stamp(&locked);
    let src = work.join("src-file");
    fs::write(&src, b"s").unwrap();
    let at = cache.join("file-bind");
    fs::write(&at, b"p").unwrap();
    if !bind(&src, &at) {
        common::skip("a bind mount cannot be made");
        return;
    }
    let _um = Unmounts(vec![at]);
    let out = run(
        home.home(),
        &["scan", "--trash", "--home-only", work.to_str().unwrap()],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        cache.join("locked/x").is_file(),
        "the cache was trashed: {err}"
    );
    assert_eq!(mode_of(&locked), 0o500, "{err}");
    assert_eq!(stamp(&locked), before, "{err}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_rejected_cache_and_an_interrupted_put_exit_130() {
    let _global = global_state();
    let home = Scratch::new("sigint");
    let work = home.work();
    let bad = cache_dir(&work, "bad");
    let good = cache_dir(&work, "good");
    let src = work.join("src-file");
    fs::write(&src, b"s").unwrap();
    let at = bad.join("file-bind");
    fs::write(&at, b"p").unwrap();
    if !bind(&src, &at) {
        common::skip("a bind mount cannot be made");
        return;
    }
    let _um = Unmounts(vec![at]);
    let out = common::rtrash(home.home())
        .args(["scan", "--trash", "--home-only", work.to_str().unwrap()])
        .env("RTRASH_TEST_SIGINT", "after-item:1")
        .current_dir(&work)
        .output()
        .unwrap();
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(130), "{err}");
    assert!(err.contains("cannot trash"), "{err}");
    assert!(err.contains("stopped by Ctrl-C"), "{err}");
    assert!(bad.join("payload").is_file(), "{err}");
    assert!(!good.exists(), "{err}");
}
