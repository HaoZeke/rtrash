use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::info;
use crate::util::{join_info, join_name};

/// A `files/` + `info/` pair per the freedesktop.org Trash spec.
#[derive(Clone, Debug)]
pub struct TrashDir {
    /// Directory containing `files/` and `info/`.
    pub root: PathBuf,
    /// For per-mount trash dirs, the mount point; `Path=` values are relative to it.
    pub topdir: Option<PathBuf>,
}

impl TrashDir {
    /// A trash dir given by its root path (a `--trash-dir` pin), with the
    /// directories above it resolved the way [`abs_nofollow`] resolves an
    /// original location. A volume layout keeps its own `.Trash-$uid` or
    /// `.Trash/$uid` names and gets a resolved topdir, so relative `Path=`
    /// values match originals whose parents went through a symlink.
    pub fn from_root(root: &Path) -> io::Result<TrashDir> {
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        Ok(match infer_topdir(&root) {
            Some(top) => {
                let rest = root
                    .strip_prefix(&top)
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                let top = resolve_existing(&top);
                TrashDir {
                    root: top.join(rest),
                    topdir: Some(top),
                }
            }
            None => TrashDir {
                root: resolve_parent(&root),
                topdir: None,
            },
        })
    }

    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }
    pub fn info(&self) -> PathBuf {
        self.root.join("info")
    }

    /// Make `files/` and `info/` (mode 0700) when missing. Either one
    /// that is a symbolic link is refused, as trash-cli 0.26.9 refuses
    /// it: a put through it would land wherever the link points, and a
    /// `--trash-dir` pin of such a trash is refused by list and empty.
    pub fn ensure(&self) -> io::Result<()> {
        for d in [self.files(), self.info()] {
            if fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "'{}' is a symbolic link; a trash takes only a real folder there",
                        d.display()
                    ),
                ));
            }
        }
        let mut b = fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(self.files())?;
        b.create(self.info())?;
        Ok(())
    }

    /// Original path recorded in `info`, resolved to absolute.
    ///
    /// Relative volume paths are joined to `topdir` only if they do not escape
    /// it via `..` (hostile/corrupt `.trashinfo` fail closed to the joined path
    /// rejected by callers that use [`resolve_original_checked`]).
    pub fn resolve_original(&self, recorded: &Path) -> PathBuf {
        match self.resolve_original_checked(recorded) {
            Ok(p) => p,
            // Fail soft for list display: show the raw joined/lex path, but
            // restore must use the checked form.
            Err(_) => match (&self.topdir, recorded.is_absolute()) {
                (Some(top), false) => top.join(recorded),
                _ => recorded.to_path_buf(),
            },
        }
    }

    /// Like [`resolve_original`] but returns an error when a volume trash's
    /// `Path=` could lead out of its volume: a relative one with any `..`,
    /// or an absolute one with `..` or outside the topdir.
    pub fn resolve_original_checked(&self, recorded: &Path) -> io::Result<PathBuf> {
        match (&self.topdir, recorded.is_absolute()) {
            (Some(top), false) => {
                if recorded
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    // Also reject after lexical clean escapes top.
                    let joined = lexical_join_under(top, recorded);
                    if !joined.starts_with(top) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "trash Path= escapes volume topdir",
                        ));
                    }
                    // ParentDir present is enough to refuse even if still under top
                    // after clean (spec paths should not need ..).
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "trash Path= must not contain '..'",
                    ));
                }
                Ok(top.join(recorded))
            }
            // A volume trash holds what came from its volume, so an
            // absolute Path= must stay inside it, as trash-cli 0.26.9
            // requires: a stick that names `/home/u/.bashrc` restores
            // nothing there. On the root volume every path is inside.
            (Some(top), true) => {
                let climbs = recorded
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir));
                if climbs || !recorded.starts_with(top) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "trash Path= is absolute and outside the volume topdir",
                    ));
                }
                Ok(recorded.to_path_buf())
            }
            (None, _) => Ok(recorded.to_path_buf()),
        }
    }
}

/// Join `rel` under `top` with lexical `..` resolution (no symlink walk).
fn lexical_join_under(top: &Path, rel: &Path) -> PathBuf {
    let mut out = top.to_path_buf();
    for c in rel.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// How a path meets a trash directory: put refuses to trash such a path,
/// and restore refuses to write to one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Overlap {
    /// The path is the trash directory or contains it.
    Contains,
    /// The path is inside the trash directory.
    Inside,
}

/// Whether `abs` (absolute, its parent resolved) is, contains or sits inside
/// the trash at `root`, compared both as named and with the trash's
/// symlinks resolved. A `Trash` that is a symlink (glib #1640) is the trash
/// by either name: trashing the link would move it into the trash it
/// points at, and the next put would make a new, empty home trash.
pub(crate) fn trash_overlap(abs: &Path, root: &Path) -> Option<Overlap> {
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if real.starts_with(abs) || root.starts_with(abs) {
        Some(Overlap::Contains)
    } else if abs.starts_with(&real) || abs.starts_with(root) {
        Some(Overlap::Inside)
    } else {
        None
    }
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(test)]
thread_local! {
    static TEST_HOME_TRASH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`home_trash`] return `path` on this thread until dropped.
#[cfg(test)]
#[must_use = "the home trash override ends when this guard drops"]
pub struct HomeTrashOverride {
    prev: Option<PathBuf>,
}

#[cfg(test)]
impl Drop for HomeTrashOverride {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_HOME_TRASH.with(|slot| *slot.borrow_mut() = prev);
    }
}

/// Point [`home_trash`] at `path` on this thread. A unit test of an
/// unscoped empty uses this instead of `XDG_DATA_HOME`, which other
/// tests in the process also read.
#[cfg(test)]
pub fn override_home_trash(path: PathBuf) -> HomeTrashOverride {
    let prev = TEST_HOME_TRASH.with(|slot| slot.replace(Some(path)));
    HomeTrashOverride { prev }
}

/// The home trash, `$XDG_DATA_HOME/Trash`, with symlinks above `Trash`
/// resolved. Original locations record resolved parents (see
/// [`abs_nofollow`]), so the trash root they are reported next to is
/// resolved the same way (on macOS `/var` is a symlink to `/private/var`).
pub fn home_trash() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_HOME_TRASH.with(|slot| slot.borrow().clone()) {
        return path;
    }
    resolve_parent(&crate::platform::home_trash_from(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ))
}

/// `path` with symlinks resolved in its longest existing ancestor; the
/// components that do not exist yet are appended as written.
pub fn resolve_existing(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if let Ok(real) = ancestor.canonicalize() {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

/// `path` with its parent resolved by [`resolve_existing`] and its last
/// component kept, so a symlinked trash root stays as named.
fn resolve_parent(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            resolve_existing(parent).join(name)
        }
        _ => path.to_path_buf(),
    }
}

fn dev_of(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|m| m.dev())
}

/// The device the home trash at `root` keeps its items on: where `root`
/// leads when it exists, so a `Trash` symlinked to another disk counts as
/// that disk (glib #1640), else the deepest existing ancestor's.
fn home_dev(root: &Path) -> Option<u64> {
    fs::metadata(root)
        .ok()
        .map(|m| m.dev())
        .or_else(|| dev_of_deepest_existing(root))
}

/// Device of the deepest existing ancestor (the fs the path would land on).
fn dev_of_deepest_existing(path: &Path) -> Option<u64> {
    let mut cur = path;
    loop {
        if let Some(d) = dev_of(cur) {
            return Some(d);
        }
        cur = cur.parent()?;
    }
}

/// The volume `path` is on, for a trash beside it: on Linux the deepest
/// mount point above it among every mount (btrfs-safe when many
/// subvolumes share one `st_dev`), or `None` when that mount is of a type
/// discovery skips; see [`volume_top_from_table`]. Elsewhere, or with no
/// volume discovery, an `st_dev` parent walk.
pub fn volume_top_of_path(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if crate::platform::volume_trash_discovery() {
            if let Ok(table) = read_mount_table() {
                return volume_top_from_table(path, &table);
            }
            // Termux and other Android sandboxes may deny the table
            // (trash-cli #348): the st_dev walk below finds the volume as
            // it does where there is no table.
        }
    }
    let dev = dev_of(path).or_else(|| dev_of_deepest_existing(path));
    Some(match dev {
        Some(d) => mount_top_of_by_dev(path, d),
        None => PathBuf::from("/"),
    })
}

/// The volume `path` is on, from a `/proc/self/mounts`-style table: the
/// deepest mount point above it, whatever its type, or `None` when the
/// mount in view there is one [`is_pseudo_fs`] skips. Such a mount must
/// not hand its files to the trash of the mount around it, which is
/// another device (a document portal under `/run/user/$uid`, say); `None`
/// sends them to the home trash.
pub fn volume_top_from_table(path: &Path, content: &str) -> Option<PathBuf> {
    let table = mount_table(content);
    let mounts: Vec<PathBuf> = table.iter().map(|(m, _)| m.clone()).collect();
    let top = longest_mount_prefix(path, &mounts);
    match table.iter().find(|(m, _)| *m == top) {
        Some((_, fstype)) if is_pseudo_fs(fstype) => None,
        _ => Some(top),
    }
}

/// Pure helper: longest mount-point prefix of `path` from a mount list.
/// Used by put selection and unit-tested with synthetic tables (btrfs multi-subvol).
pub fn longest_mount_prefix(path: &Path, mounts: &[PathBuf]) -> PathBuf {
    let mut best: Option<&Path> = None;
    let mut best_comps = 0usize;
    for m in mounts {
        if path.starts_with(m) {
            let comps = m.components().count();
            // Prefer deeper mounts; for equal depth prefer longer OsStr (ties rare).
            let better = match best {
                None => true,
                Some(b) => {
                    let bc = b.components().count();
                    comps > bc || (comps == bc && m.as_os_str().len() > b.as_os_str().len())
                }
            };
            if better {
                best = Some(m.as_path());
                best_comps = comps;
            }
        }
    }
    let _ = best_comps;
    best.unwrap_or(Path::new("/")).to_path_buf()
}

/// Legacy fallback: walk parents while `st_dev` matches.
fn mount_top_of_by_dev(start: &Path, dev: u64) -> PathBuf {
    let mut cur = start.to_path_buf();
    while let Some(parent) = cur.parent() {
        match dev_of(parent) {
            Some(d) if d == dev => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    cur
}

fn sticky_and_dir(meta: &fs::Metadata) -> bool {
    meta.is_dir() && (meta.permissions().mode() & 0o1000) != 0
}

/// Why a `$topdir/.Trash` that exists cannot serve as the shared trash,
/// or `None` when it can.
fn shared_trash_problem(meta: &fs::Metadata) -> Option<&'static str> {
    if meta.file_type().is_symlink() {
        Some("is a symbolic link")
    } else if !meta.is_dir() {
        Some("is not a directory")
    } else if meta.permissions().mode() & 0o1000 == 0 {
        Some("lacks the sticky bit")
    } else {
        None
    }
}

/// Why a per-user volume trash (`$top/.Trash/$uid` or `$top/.Trash-$uid`)
/// that exists must not be used by `uid`, or `None` when it can. Only the
/// owner's own real directory will do: a directory another user made
/// there first, or a symlink, would hand them whatever gets trashed. One
/// that group or others can write to is refused too, since anyone with
/// write access could swap its `files/` or `info/` for a symlink of their
/// own (trash-cli #433).
fn user_trash_problem(meta: &fs::Metadata, uid: u32) -> Option<&'static str> {
    if meta.file_type().is_symlink() {
        Some("is a symbolic link")
    } else if !meta.is_dir() {
        Some("is not a directory")
    } else if meta.uid() != uid {
        Some("belongs to another user")
    } else if meta.permissions().mode() & 0o022 != 0 {
        Some("is writable by other users")
    } else {
        None
    }
}

/// Warn at most once per path and process, so trashing or listing many
/// files from one mount prints one line.
fn warn_once(path: &Path, message: String) {
    static WARNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if warned.iter().any(|p| p == path) {
        return;
    }
    warned.push(path.to_path_buf());
    eprintln!("rtrash: warning: {message}");
}

/// Warn that `shared` cannot serve, naming the trash used instead.
fn warn_shared_trash_once(shared: &Path, why: &str, fallback: &Path) {
    warn_once(
        shared,
        format!(
            "'{}' {why}; using '{}'",
            shared.display(),
            fallback.display()
        ),
    );
}

/// Make the per-user volume trash at `root` ready for `uid`: create it
/// (mode 0700) when missing, then use it only when it is that user's own
/// real directory. Refusing returns an error and warns once.
fn ensure_user_trash(td: &TrashDir, uid: u32, fallback: &Path) -> io::Result<()> {
    // A fresh partition owned by root, or a trash made read-only, would
    // otherwise send items to the fallback (a copy across file systems
    // for the home trash) without a word.
    let say = |e: &io::Error| {
        warn_shared_trash_once(&td.root, &format!("cannot be used ({e})"), fallback);
    };
    match fs::DirBuilder::new().mode(0o700).create(&td.root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            say(&e);
            return Err(e);
        }
    }
    let meta = fs::symlink_metadata(&td.root)?;
    if let Some(why) = user_trash_problem(&meta, uid) {
        warn_shared_trash_once(&td.root, why, fallback);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    }
    td.ensure().inspect_err(say)?;
    // files/ and info/ that exist but refuse writes (made read-only by
    // hand, or a read-only remount) would fail each item later; fall back
    // now, once, with the reason.
    for d in [td.files(), td.info()] {
        if !writable(&d) {
            let e = io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("'{}' is not writable", d.display()),
            );
            say(&e);
            return Err(e);
        }
    }
    Ok(())
}

/// Make the home trash ready and check that `files/` and `info/` take
/// writes. The home trash has no fallback, so a read-only one fails here
/// with one clear reason instead of a failure for each item.
pub fn ensure_home(td: &TrashDir) -> io::Result<()> {
    td.ensure()?;
    for d in [td.files(), td.info()] {
        if !writable(&d) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "the home trash is not writable: '{}' refuses new entries",
                    d.display()
                ),
            ));
        }
    }
    Ok(())
}

/// True when this process may create entries in `dir`.
fn writable(dir: &Path) -> bool {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path for the call's duration.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// The trash `uid` uses on the volume mounted at `top`: `$top/.Trash/$uid`
/// when `$top/.Trash` is a sticky directory and not a symlink, else
/// `$top/.Trash-$uid`. Either must be the user's own real directory, made
/// here when missing. `None` sends the caller to the home trash.
fn select_on_volume(top: &Path, uid: u32) -> Option<TrashDir> {
    let own = top.join(format!(".Trash-{uid}"));
    let shared = top.join(".Trash");
    if let Ok(meta) = fs::symlink_metadata(&shared) {
        if sticky_and_dir(&meta) {
            let td = TrashDir {
                root: shared.join(uid.to_string()),
                topdir: Some(top.to_path_buf()),
            };
            if ensure_user_trash(&td, uid, &own).is_ok() {
                return Some(td);
            }
        } else if let Some(why) = shared_trash_problem(&meta) {
            // The spec asks for the failed check to be reported.
            warn_shared_trash_once(&shared, why, &own);
        }
    }
    let td = TrashDir {
        root: own,
        topdir: Some(top.to_path_buf()),
    };
    ensure_user_trash(&td, uid, &home_trash())
        .is_ok()
        .then_some(td)
}

/// The existing trash directories of `uid` on the volume mounted at `mp`,
/// under the rules [`select_on_volume`] puts by: anything else there is
/// skipped with a warning, so `list`, `empty` and `rm` never act through
/// a symlink or in a directory another user planted.
fn volume_trashes_of(mp: &Path, uid: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let shared = mp.join(".Trash");
    let shared_ok = fs::symlink_metadata(&shared).is_ok_and(|m| sticky_and_dir(&m));
    let mut consider = |cand: PathBuf| {
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            return;
        };
        match user_trash_problem(&meta, uid) {
            None => out.push(cand),
            Some(why) => warn_once(&cand, format!("skipping '{}', which {why}", cand.display())),
        }
    };
    if shared_ok {
        consider(shared.join(uid.to_string()));
    }
    consider(mp.join(format!(".Trash-{uid}")));
    out
}

/// The device on which a rename of `abs` (with metadata `meta`) takes place.
/// On Linux btrfs, an unmounted nested subvolume root (`ino == 256`) lives as
/// a directory entry inside its parent subvolume, so `renameat2` compares the
/// parent's subvolume root against the destination trash; using the parent's
/// `st_dev` selects a trash on that parent subvolume for an O(1) move instead
/// of selecting a trash inside `abs` itself.
pub(crate) fn rename_dev(abs: &Path, meta: &fs::Metadata) -> u64 {
    #[cfg(target_os = "linux")]
    if meta.is_dir()
        && meta.ino() == crate::fastdelete::BTRFS_FIRST_FREE_OBJECTID
        && crate::fastdelete::is_btrfs(abs)
    {
        if let Some(p_dev) = abs.parent().and_then(dev_of) {
            if p_dev != meta.dev() {
                return p_dev;
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = abs;
    meta.dev()
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static TEST_SUBVOL_REGISTRY: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(target_os = "linux")]
fn subvol_registry_path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_SUBVOL_REGISTRY.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })?;
    Some(state.join("rtrash").join("subvol-trashes"))
}

#[cfg(target_os = "linux")]
fn parse_subvol_registry(content: &str) -> Vec<PathBuf> {
    content
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect()
}

#[cfg(target_os = "linux")]
fn register_subvol_trash(root: &Path) {
    let Some(reg_path) = subvol_registry_path() else {
        return;
    };
    let _ = register_subvol_trash_at(&reg_path, root);
}

#[cfg(target_os = "linux")]
fn register_subvol_trash_at(reg_path: &Path, root: &Path) -> io::Result<()> {
    let Some(text) = root.to_str() else {
        return Ok(());
    };
    if text.contains('\n') || text.contains('\r') || !root.is_absolute() {
        return Ok(());
    }
    let mut keep: Vec<PathBuf> = fs::read_to_string(reg_path)
        .ok()
        .map(|s| parse_subvol_registry(&s))
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p != root && is_valid_trash_root(p))
        .collect();
    keep.push(root.to_path_buf());
    let mut out = String::new();
    let mut seen: Vec<&Path> = Vec::with_capacity(keep.len());
    for p in &keep {
        let Some(s) = p.to_str() else {
            continue;
        };
        if s.contains('\n') || s.contains('\r') || seen.contains(&p.as_path()) {
            continue;
        }
        seen.push(p.as_path());
        out.push_str(s);
        out.push('\n');
    }
    if let Some(parent) = reg_path.parent() {
        let mut b = fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(parent)?;
    }
    crate::file_replace::write_own(reg_path, out.as_bytes())
}

/// Existing valid per-user trash roots previously created on nested btrfs
/// subvolumes (which do not appear in `/proc/self/mounts`). Each path is
/// checked with [`user_trash_problem`] and [`is_valid_trash_root`] before
/// returning it, matching [`volume_trashes_of`].
#[cfg(target_os = "linux")]
fn registered_subvol_trashes(uid: u32) -> Vec<PathBuf> {
    let Some(reg_path) = subvol_registry_path() else {
        return Vec::new();
    };
    registered_subvol_trashes_from(&reg_path, uid)
}

#[cfg(target_os = "linux")]
fn registered_subvol_trashes_from(reg_path: &Path, uid: u32) -> Vec<PathBuf> {
    let Ok(content) = fs::read_to_string(reg_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for cand in parse_subvol_registry(&content) {
        if infer_topdir(&cand).is_none() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        match user_trash_problem(&meta, uid) {
            None if is_valid_trash_root(&cand) => out.push(cand),
            None => {}
            Some(why) => warn_once(
                &cand,
                format!("skipping '{}', which {why}", crate::util::err_path(&cand)),
            ),
        }
    }
    out
}

/// Trash dir for a file on device `dev` at absolute path `abs`.
/// Home trash when on the same fs; otherwise on Linux btrfs nested subvolumes
/// `<subvol_root>/.Trash-$uid`, else `$top/.Trash/$uid` (must be a sticky
/// non-symlink dir) or `$top/.Trash-$uid`; home trash as last resort (put
/// then copies across devices).
///
/// Volume `top` is the **mount point** of `abs` (longest `/proc/self/mounts`
/// prefix on Linux), not a pure `st_dev` walk — required when btrfs subvolumes
/// share one device id. When an unmounted nested btrfs subvolume carries a
/// distinct anonymous `st_dev` below `top`, `mount_top_of_by_dev` finds its
/// root so puts inside the subvolume stay an O(1) rename.
///
/// **macOS (experimental):** always the FreeDesktop home trash under
/// `$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`. This is **not** Finder Trash;
/// volume `.Trash-$uid` discovery is disabled for the experimental path.
pub fn select(abs: &Path, dev: u64) -> io::Result<TrashDir> {
    if crate::platform::is_macos_fdo_experimental() {
        let _ = (abs, dev);
        let home = TrashDir {
            root: home_trash(),
            topdir: None,
        };
        ensure_home(&home)?;
        return Ok(home);
    }

    let home = TrashDir {
        root: home_trash(),
        topdir: None,
    };
    if home_dev(&home.root) == Some(dev) {
        ensure_home(&home)?;
        return Ok(home);
    }

    let mount_top = volume_top_of_path(abs);
    #[cfg(target_os = "linux")]
    if let Some(ref top) = mount_top {
        if dev_of(top) != Some(dev) && crate::fastdelete::is_btrfs(abs) {
            let walk_start = if dev_of(abs) == Some(dev) {
                abs
            } else {
                abs.parent().unwrap_or(abs)
            };
            let subvol_root = mount_top_of_by_dev(walk_start, dev);
            if subvol_root != *top && dev_of(&subvol_root) == Some(dev) {
                if let Some(td) = select_on_volume(&subvol_root, uid()) {
                    register_subvol_trash(&td.root);
                    return Ok(td);
                }
            }
        }
    }

    if let Some(td) = mount_top.and_then(|top| select_on_volume(&top, uid())) {
        return Ok(td);
    }
    ensure_home(&home)?;
    Ok(home)
}

/// Infer the FreeDesktop volume topdir from a trash root path.
///
/// - `$top/.Trash-$uid` → `Some(top)`
/// - `$top/.Trash/$uid` → `Some(top)`
/// - home-style trash (or unrecognized layout) → `None` (Path= is absolute)
pub fn infer_topdir(root: &Path) -> Option<PathBuf> {
    let name = root.file_name()?.to_string_lossy();
    let parent = root.parent()?;

    // $topdir/.Trash-$uid
    if let Some(rest) = name.strip_prefix(".Trash-") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(parent.to_path_buf());
        }
    }

    // $topdir/.Trash/$uid
    let parent_name = parent.file_name()?.to_string_lossy();
    if parent_name == ".Trash" && !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
        return parent.parent().map(|p| p.to_path_buf());
    }

    None
}

/// Resolve the set of trash directories to operate on: explicit pins, or every
/// visible trash dir when `pins` is empty.
///
/// Pins that look like volume trash roots (`.Trash-$uid` or `.Trash/$uid`) get
/// a `topdir` so relative `Path=` values resolve the same as in [`all`].
/// Explicit pins must look like a FreeDesktop trash root (real `files/` and
/// `info/` directories, not symlinks) so a mistaken `--trash-dir=./project` with
/// co-incidental child names cannot mass-wipe.
pub fn resolve_dirs(pins: &[PathBuf]) -> Vec<TrashDir> {
    resolve_dirs_opts(pins, false)
}

/// Like [`resolve_dirs`], but `home_only` restricts unpinned discovery to the
/// home trash (scripts that must not touch volume trash on USB mounts).
pub fn resolve_dirs_opts(pins: &[PathBuf], home_only: bool) -> Vec<TrashDir> {
    if pins.is_empty() {
        return if home_only { home_only_dirs() } else { all() };
    }
    // A trash pinned twice, however spelled, is one trash: a command that
    // locks every root at once would otherwise wait on its own lock.
    let mut seen = RootSet::default();
    pins.iter()
        .filter_map(|p| {
            let td = TrashDir::from_root(p).ok()?;
            if !is_valid_trash_root(&td.root) {
                eprintln!(
                    "rtrash: ignoring --trash-dir='{}' (need non-symlink files/ and info/ directories)",
                    crate::util::err_path(&p)
                );
                return None;
            }
            Some(td)
        })
        .filter(|td| seen.first(&td.root))
        .collect()
}

/// Trash roots met so far, by device and inode: one folder reached through
/// a bind mount, or spelled two ways, counts once (trash-cli #301 and #341,
/// gtrash #20). A root that cannot be read counts by its path. Every list
/// of trash roots drops repeats through [`RootSet::first`].
#[derive(Default)]
struct RootSet {
    ids: HashSet<(u64, u64)>,
    unread: HashSet<PathBuf>,
}

impl RootSet {
    /// Whether `root` is met here for the first time.
    fn first(&mut self, root: &Path) -> bool {
        match fs::metadata(root) {
            Ok(m) => self.ids.insert((m.dev(), m.ino())),
            Err(_) => self.unread.insert(root.to_path_buf()),
        }
    }
}

/// Home trash only (if it exists), for `--home-only`.
pub fn home_only_dirs() -> Vec<TrashDir> {
    let home = home_trash();
    if home.is_dir() {
        vec![TrashDir {
            root: home,
            topdir: None,
        }]
    } else {
        Vec::new()
    }
}

/// True when `root` has non-symlink directory children `files` and `info`.
pub fn is_valid_trash_root(root: &Path) -> bool {
    for name in ["files", "info"] {
        let p = root.join(name);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }
    }
    true
}

/// All trash dirs visible to this user: home trash plus every non-pseudo
/// mounted volume’s existing user trash (trash-cli multi-volume default),
/// when it passes the checks a put would make ([`volume_trashes_of`]).
/// Does not create missing volume trash dirs — only discovers existing ones.
/// A trash seen through several mounts (a bind mount) comes once, with the
/// first of them in the mount table as its top: a bind mount is listed after
/// the mount it shows.
pub fn all() -> Vec<TrashDir> {
    let mut seen = RootSet::default();
    let mut out = Vec::new();
    let home = home_trash();
    if home.is_dir() {
        seen.first(&home);
        out.push(TrashDir {
            root: home,
            topdir: None,
        });
    }
    let uid = uid();
    for mp in mount_points() {
        // A dead network share must not hang the scan (glib #605).
        let found = crate::mount_probe::probe(&mp, move |mp| volume_trashes_of(mp, uid));
        for cand in found.unwrap_or_default() {
            if seen.first(&cand) {
                out.push(TrashDir {
                    root: cand,
                    topdir: Some(mp.clone()),
                });
            }
        }
    }
    #[cfg(target_os = "linux")]
    for cand in registered_subvol_trashes(uid) {
        if let Ok(td) = TrashDir::from_root(&cand) {
            if seen.first(&td.root) {
                out.push(td);
            }
        }
    }
    out
}

/// Every trash this process can read, for `list --all-users`: each
/// account's home trash at the default `~/.local/share/Trash` (another
/// user's `XDG_DATA_HOME` is unknowable), plus every `.Trash/$uid` and
/// `.Trash-$uid` on each mounted volume, plus this user's own trash. Root
/// reads them all; anyone else gets the ones that let them in. Nothing is
/// created or changed.
pub fn all_users() -> Vec<TrashDir> {
    let mut seen = RootSet::default();
    let mut out = Vec::new();
    let mut push = |root: PathBuf, topdir: Option<PathBuf>| {
        if seen.first(&root)
            && is_valid_trash_root(&root)
            && fs::read_dir(root.join("info")).is_ok()
        {
            out.push(TrashDir { root, topdir });
        }
    };
    for td in all() {
        push(td.root, td.topdir);
    }
    for home in user_homes() {
        // Homes on a network share answer within the probe's wait or not
        // at all (glib #605).
        let trash = home.join(".local/share/Trash");
        if let Some(root) = crate::mount_probe::probe(&trash, resolve_parent) {
            push(root, None);
        }
    }
    for mp in mount_points() {
        let found = crate::mount_probe::probe(&mp, volume_user_trashes);
        for root in found.unwrap_or_default() {
            push(root, Some(mp.clone()));
        }
    }
    out
}

/// The per-user trash roots on the volume mounted at `mp`: `.Trash/$uid`
/// and `.Trash-$uid` for any numeric uid.
pub fn volume_user_trashes(mp: &Path) -> Vec<PathBuf> {
    let numeric = |s: &std::ffi::OsStr| {
        let b = s.as_bytes();
        !b.is_empty() && b.iter().all(u8::is_ascii_digit)
    };
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(mp.join(".Trash")) {
        out.extend(
            rd.flatten()
                .filter(|e| numeric(&e.file_name()))
                .map(|e| e.path()),
        );
    }
    if let Ok(rd) = fs::read_dir(mp) {
        out.extend(
            rd.flatten()
                .filter(|e| {
                    let name = e.file_name();
                    name.as_bytes()
                        .strip_prefix(b".Trash-")
                        .is_some_and(|rest| numeric(std::ffi::OsStr::from_bytes(rest)))
                })
                .map(|e| e.path()),
        );
    }
    out.sort();
    out
}

/// Home directories from the user database (`getpwent`, so NSS sources
/// such as LDAP count too). Android's libc 0.2.186 has no `getpwent`,
/// so that target adds none.
fn user_homes() -> Vec<PathBuf> {
    let mut out = Vec::new();
    passwd_homes(&mut out);
    out.sort();
    out.dedup();
    out
}

#[cfg(not(target_os = "android"))]
fn passwd_homes(out: &mut Vec<PathBuf>) {
    unsafe {
        libc::setpwent();
        loop {
            let pw = libc::getpwent();
            if pw.is_null() {
                break;
            }
            let dir = (*pw).pw_dir;
            if !dir.is_null() {
                let home = std::ffi::CStr::from_ptr(dir).to_bytes();
                if home.first() == Some(&b'/') && home != b"/" {
                    out.push(PathBuf::from(std::ffi::OsStr::from_bytes(home)));
                }
            }
        }
        libc::endpwent();
    }
}

#[cfg(target_os = "android")]
fn passwd_homes(_out: &mut Vec<PathBuf>) {}

/// The account name owning `path`, or its uid when the user database has
/// no name for it.
pub fn owner_name(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "?".to_string();
    };
    uid_name(meta.uid())
}

/// The account name of `uid`, or the number when the user database has no
/// name for it.
pub fn uid_name(uid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 1024];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) };
    if rc == 0 && !res.is_null() && !pw.pw_name.is_null() {
        let name = unsafe { std::ffi::CStr::from_ptr(pw.pw_name) };
        return name.to_string_lossy().into_owned();
    }
    uid.to_string()
}

/// Identity of a payload: device, inode and change time, so a new item
/// that got the inode and name of a removed one still differs.
pub(crate) type PayloadId = (u64, u64, i64, i64);

pub(crate) fn payload_id(path: &Path) -> Option<PayloadId> {
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

/// What a command counted in one trash before it took the lock: each
/// payload in files/ with its identity, and each name in info/. Under the
/// lock it acts only on what it counted, so an item put after the count,
/// or after the user said yes to it, stays (round 245).
pub struct Seen {
    dir: TrashDir,
    files: HashMap<OsString, PayloadId>,
    info: HashSet<OsString>,
}

impl Seen {
    /// Count `dir` now.
    pub fn take(dir: &TrashDir) -> Seen {
        let files_dir = dir.files();
        let files = fs::read_dir(&files_dir)
            .map(|r| {
                r.flatten()
                    .filter_map(|e| Some((e.file_name(), payload_id(&e.path())?)))
                    .collect()
            })
            .unwrap_or_default();
        let info = fs::read_dir(dir.info())
            .map(|r| r.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        Seen {
            dir: dir.clone(),
            files,
            info,
        }
    }

    /// The trash that was counted.
    pub fn dir(&self) -> &TrashDir {
        &self.dir
    }

    /// How many payloads the count found, which is the item count an
    /// empty reports.
    pub fn items(&self) -> u64 {
        self.files.len() as u64
    }

    /// Device and inode of the payload `name`, as counted.
    pub fn dev_ino(&self, name: &OsStr) -> Option<(u64, u64)> {
        self.files.get(name).map(|(dev, ino, _, _)| (*dev, *ino))
    }

    /// The payload `name` in files/ is the one counted.
    pub fn saw_payload(&self, name: &OsStr) -> bool {
        self.files
            .get(name)
            .is_some_and(|id| payload_id(&self.dir.files().join(name)) == Some(*id))
    }

    /// The item `name` is as counted: its payload is the counted one, or
    /// there was none then and is none now; and a record it has now was
    /// counted too.
    pub fn saw_item(&self, name: &OsStr) -> bool {
        if payload_id(&self.dir.files().join(name)) != self.files.get(name).copied() {
            return false;
        }
        let mut rec = name.to_os_string();
        rec.push(".trashinfo");
        self.info.contains(&rec) || crate::util::is_gone(&self.dir.info().join(&rec))
    }

    /// The name `rec` in info/ was counted. The record of a payload that
    /// came later may have a counted name; check the payload for that.
    pub fn saw_record(&self, rec: &OsStr) -> bool {
        self.info.contains(rec)
    }
}

/// Exclusive per-trash-root lock (flock on `root/.rtrash.lock`) so put and empty
/// cannot interleave a half-written pair under the same root.
///
/// flock is per open file, so a thread that takes a lock it already holds
/// waits for itself forever. A debug build panics instead, naming where
/// the lock was first taken, so a test fails at once rather than hanging
/// until the runner kills it.
pub struct TrashLock {
    _file: fs::File,
    #[cfg(debug_assertions)]
    _held: held::Mark,
}

impl TrashLock {
    /// Exclusive lock for the critical section of put/empty. It waits for
    /// another process at most [`lock_wait`] (see [`wait_for_lock`]).
    #[track_caller]
    pub fn acquire(root: &Path) -> io::Result<Self> {
        Self::acquire_flags(root, libc::LOCK_EX, std::panic::Location::caller())
    }

    /// Non-blocking attempt. It fails, and never panics, on a
    /// lock this thread holds.
    #[track_caller]
    pub fn try_acquire(root: &Path) -> io::Result<Self> {
        let at = std::panic::Location::caller();
        Self::acquire_flags(root, libc::LOCK_EX | libc::LOCK_NB, at)
    }

    fn acquire_flags(
        root: &Path,
        flags: i32,
        at: &'static std::panic::Location<'static>,
    ) -> io::Result<Self> {
        let file = match crate::drm::open_lock_file(root) {
            Ok(Some(file)) => file,
            Err(e) => return Err(e),
            Ok(None) => {
                fs::create_dir_all(root)?;
                let path = root.join(".rtrash.lock");
                // O_NOFOLLOW: a symlink planted at the lock name is not the lock,
                // and must not be followed into whatever it points at.
                fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)?
            }
        };
        // Before the flock, which would never return.
        #[cfg(debug_assertions)]
        let mark = {
            let meta = file.metadata()?;
            let blocking = flags & libc::LOCK_NB == 0;
            held::Mark::take((meta.dev(), meta.ino()), root, blocking, at)
        };
        #[cfg(not(debug_assertions))]
        let _ = at;
        if flags & libc::LOCK_NB == 0 {
            wait_for_lock(&file, root)?;
        } else {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(TrashLock {
            _file: file,
            #[cfg(debug_assertions)]
            _held: mark,
        })
    }
}

/// How long a blocking [`TrashLock::acquire`] waits for another process
/// to let go of the lock: `RTRASH_LOCK_WAIT` seconds (fractions allowed,
/// at most a day; 0 does not wait), else 120.
pub fn lock_wait() -> std::time::Duration {
    static WAIT: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *WAIT.get_or_init(|| {
        std::env::var("RTRASH_LOCK_WAIT")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| (0.0..=86_400.0).contains(s))
            .map(std::time::Duration::from_secs_f64)
            .unwrap_or(std::time::Duration::from_secs(120))
    })
}

/// A wait for the trash lock longer than this names the trash on stderr.
const LOCK_NOTE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Take the exclusive flock of `file`, the lock file of `root`, polling
/// (trash-cli #354: a blocking flock hung without a word behind a long
/// empty or a process stuck on a dead mount). After [`LOCK_NOTE_AFTER`]
/// it says once which trash it waits for. After [`lock_wait`], or on
/// Ctrl-C, it gives up with an error, so the caller changes nothing.
fn wait_for_lock(file: &fs::File, root: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let wait = lock_wait();
    let start = std::time::Instant::now();
    let mut noted = false;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EWOULDBLOCK) => {}
            Some(libc::EINTR) => continue,
            _ => return Err(e),
        }
        let waited = start.elapsed();
        if waited >= wait {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "another process kept the trash lock for {} s (RTRASH_LOCK_WAIT sets the wait)",
                    wait.as_secs_f64()
                ),
            ));
        }
        if crate::interrupt::requested() {
            return Err(io::Error::other(
                "stopped by Ctrl-C while waiting for the trash lock",
            ));
        }
        if !noted && waited >= LOCK_NOTE_AFTER {
            noted = true;
            eprintln!(
                "rtrash: note: waiting for the trash lock on '{}', which another process has",
                crate::util::err_path(root)
            );
        }
        let step = std::time::Duration::from_millis(if noted { 100 } else { 20 });
        std::thread::sleep(step.min(wait.saturating_sub(waited)));
    }
}

/// Debug builds: the trash locks this thread holds, by lock file (device
/// and inode, however the root was spelled), with where each was taken.
#[cfg(debug_assertions)]
mod held {
    use std::cell::RefCell;
    use std::panic::Location;
    use std::path::Path;

    type Held = Vec<((u64, u64), &'static Location<'static>)>;

    thread_local! {
        static HELD: RefCell<Held> = const { RefCell::new(Vec::new()) };
    }

    /// This thread's claim on one lock file, given up when dropped.
    pub(super) struct Mark(Option<(u64, u64)>);

    impl Mark {
        /// Claim lock file `id` of `root` for a lock taken at `at`. A
        /// blocking take of a file this thread holds panics; a
        /// non-blocking one claims nothing, since its flock fails anyway.
        pub(super) fn take(
            id: (u64, u64),
            root: &Path,
            blocking: bool,
            at: &'static Location<'static>,
        ) -> Mark {
            let first = HELD.with(|h| h.borrow().iter().find(|(i, _)| *i == id).map(|(_, l)| *l));
            match (first, blocking) {
                (Some(first), true) => panic!(
                    "this thread already holds the trash lock on '{}', taken at {first}; \
                     taking it again at {at} would wait forever",
                    root.display()
                ),
                (Some(_), false) => Mark(None),
                (None, _) => {
                    HELD.with(|h| h.borrow_mut().push((id, at)));
                    Mark(Some(id))
                }
            }
        }
    }

    impl Drop for Mark {
        fn drop(&mut self) {
            let Some(id) = self.0 else {
                return;
            };
            // At thread exit the list may be gone already.
            let _ = HELD.try_with(|h| {
                let mut h = h.borrow_mut();
                if let Some(k) = h.iter().position(|(i, _)| *i == id) {
                    h.remove(k);
                }
            });
        }
    }
}

const PSEUDO_FS: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "securityfs",
    "cgroup",
    "cgroup2",
    "pstore",
    "bpf",
    "autofs",
    "mqueue",
    "hugetlbfs",
    "debugfs",
    "tracefs",
    "fusectl",
    "configfs",
    "binfmt_misc",
    "rpc_pipefs",
    "nsfs",
    "efivarfs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "fuse.lxcfs",
    "fuse.snapfuse",
    "squashfs",
    "selinuxfs",
    "smackfs",
    "nfsd",
];

/// Whether `fstype` is a pseudo file system: no files of its own to
/// trash or measure (kernel interfaces, `lxcfs`'s view of `/proc`, a
/// portal or `gvfs` view of files kept elsewhere), or a read-only image
/// (`squashfs`, `snapfuse`). Anything else is listed, whether it is a
/// disk, a network share or a VM or container mount: `virtiofs`, `9p`,
/// `fuse.sshfs`, `overlay`, `tmpfs` and `ramfs` all hold files a user
/// can trash (trash-cli #412).
pub fn is_pseudo_fs(fstype: &str) -> bool {
    PSEUDO_FS.contains(&fstype) || fstype.starts_with("cgroup")
}

/// Mount-point escapes per fstab(5): `\040` space, `\011` tab, `\012` newline, `\134` backslash.
pub fn unescape_mount(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            let oct = &b[i + 1..i + 4];
            if oct.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = (oct[0] - b'0') * 64 + (oct[1] - b'0') * 8 + (oct[2] - b'0');
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// Non-pseudo mount points for multi-volume FreeDesktop discovery.
///
/// - **Linux:** `/proc/self/mounts` (including `/`).
/// - **macOS experimental / other non-Linux Unix:** empty list so [`all`] stays
///   home-only; [`volume_top_of_path`] still falls back to an `st_dev` parent walk
///   when put needs a mount top on non-experimental builds.
pub fn mount_points() -> Vec<PathBuf> {
    if !crate::platform::volume_trash_discovery() {
        return Vec::new();
    }
    #[cfg(target_os = "linux")]
    {
        // Without the table (Termux, trash-cli #348) only `/` is known.
        let Ok(content) = read_mount_table() else {
            return vec![PathBuf::from("/")];
        };
        mount_points_from_table(&content)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No /proc: home-only discovery; st_dev walk remains available for select.
        Vec::new()
    }
}

/// The mount table, `/proc/self/mounts`, the one place rtrash reads it.
/// Termux and other Android sandboxes may deny it (trash-cli #348), and
/// elsewhere than Linux it is missing: every caller falls back on the
/// error. Debug builds fail the read under `RTRASH_TEST_NO_MOUNTS`, so
/// tests can reach those fallbacks.
pub fn read_mount_table() -> io::Result<String> {
    const TABLE: &str = "/proc/self/mounts";
    read_mount_file(TABLE)
}

/// `/proc/self/mountinfo`, including each mount's id. The same seam as
/// [`read_mount_table`]: `RTRASH_TEST_NO_MOUNTS` denies it in debug builds.
/// The safe walk uses this when `statx` returns `ENOSYS`.
pub fn read_mountinfo() -> io::Result<String> {
    const TABLE: &str = "/proc/self/mountinfo";
    read_mount_file(TABLE)
}

fn read_mount_file(table: &str) -> io::Result<String> {
    if cfg!(debug_assertions) && std::env::var_os("RTRASH_TEST_NO_MOUNTS").is_some() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        return Err(io::Error::new(denied.kind(), format!("{table}: {denied}")));
    }
    fs::read_to_string(table).map_err(|e| io::Error::new(e.kind(), format!("{table}: {e}")))
}

/// The top of the mount `path` is on, by a walk up while the device stays
/// the same: for when the mount table cannot be read.
#[cfg(target_os = "linux")]
pub(crate) fn mount_top_by_walk(path: &Path) -> Option<PathBuf> {
    Some(mount_top_of_by_dev(path, dev_of(path)?))
}

/// Each mount point in an fstab/mounts-style table once, in table order,
/// with the type of the mount in view there: a later mount on the same
/// point hides the earlier one. Nothing is filtered out.
pub(crate) fn mount_table(content: &str) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        let (Some(mp), Some(fstype)) = (fields.next(), fields.next()) else {
            continue;
        };
        let mp = unescape_mount(mp);
        match out.iter_mut().find(|(m, _)| *m == mp) {
            Some(slot) => slot.1 = fstype.to_string(),
            None => out.push((mp, fstype.to_string())),
        }
    }
    out
}

/// Parse an fstab/mounts-style table into non-pseudo mount points (testable).
/// A mount point whose mount in view is a pseudo file system is left out,
/// even when an earlier mount there was not.
pub fn mount_points_from_table(content: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = mount_table(content)
        .into_iter()
        .filter(|(_, fstype)| !is_pseudo_fs(fstype))
        .map(|(m, _)| m)
        .collect();
    if !out.iter().any(|m| m == Path::new("/")) {
        out.insert(0, PathBuf::from("/"));
    }
    out
}

/// Absolute path without resolving the final component (so symlinks trash as
/// symlinks): canonicalize the parent, re-attach the file name.
pub fn abs_nofollow(path: &Path) -> io::Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.canonicalize()?,
        _ => std::env::current_dir()?,
    };
    Ok(parent.join(file_name))
}

/// Move `abs` into `trash`, reserving a unique name with its whole
/// `.trashinfo` (the spec's atomicity requirement; see
/// `reserve_record`). Returns the name used.
///
/// Holds [`TrashLock`] for the duration of reserve → fsync → payload move so
/// concurrent empty of the same root cannot tear the pair.
///
/// A trashed directory then gets its `directorysizes` line. The size walk
/// runs in parallel and outside the lock, so a big tree does not hold up
/// other puts and empties of the same root; the lock is taken again only
/// to write the line.
pub fn trash_move(
    abs: &Path,
    meta: &fs::Metadata,
    trash: &TrashDir,
    allow_cross: bool,
) -> io::Result<String> {
    // Drop the catalog before the trash changes, so a list during this
    // put cannot replay the entries from before it.
    crate::catalog_cache::invalidate(trash);
    trash.ensure()?;
    let name = {
        // A Ctrl-C here waits until the record, payload and total agree.
        let _critical = crate::interrupt::critical();
        let _lock = TrashLock::acquire(&trash.root)?;
        let before = crate::trash_total::cached(trash);
        let name = trash_move_locked(abs, meta, trash, allow_cross)?;
        // Keep a total that was current before this put current after it.
        if let Some((bytes, items)) = before {
            let added = DirSizes::load(trash).entry_bytes(&name);
            crate::trash_total::store(trash, bytes.saturating_add(added), items + 1);
        } else {
            crate::trash_total::forget(trash);
        }
        crate::trash_total::touched(trash);
        name
    };
    if meta.is_dir() {
        record_dir_size(trash, &name);
    }
    Ok(name)
}

/// Write the `directorysizes` line for the trashed directory `name`.
/// Best effort: a cache that cannot be written is rebuilt by `status`.
pub fn record_dir_size(trash: &TrashDir, name: &str) {
    // A run asked to stop skips the walk; `status` rebuilds the line.
    if crate::interrupt::requested() {
        return;
    }
    let dest = join_name(&trash.files(), name);
    let record = join_info(&trash.info(), name);
    let Some(seen) = RecordLook::take(&record) else {
        return;
    };
    let size = crate::fastdelete::disk_usage(&dest);
    let Ok(mtime) = info_mtime_secs(&record) else {
        return;
    };
    let inodes = crate::trash_inodes::tree_inodes(&dest);
    #[cfg(test)]
    {
        if let Some(f) = tests::AFTER_WALK.take() {
            f();
        }
    }
    if let Ok(_lock) = TrashLock::acquire(&trash.root) {
        // Under the lock, the line goes only to the record the walk
        // sized. A restore or rm since, then a put that gave the name to
        // another item, would leave that item with this size.
        if RecordLook::take(&record).as_ref() != Some(&seen) {
            return;
        }
        let _critical = crate::interrupt::critical();
        let _ = directorysizes_upsert(trash, name, size, mtime);
        crate::trash_inodes::record(trash, name, inodes);
    }
}

/// One look at a record: its bytes, and which file held them since when.
/// Two looks that differ saw two records, even under one name.
#[derive(PartialEq, Eq)]
struct RecordLook {
    body: Vec<u8>,
    file: (u64, u64, i64, i64),
}

impl RecordLook {
    fn take(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let body = info::read_bounded(path, info::RECORD_CAP).ok()?;
        let file = (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec());
        Some(RecordLook { body, file })
    }
}

/// Inner put path (caller holds the trash-root lock). Exposed for tests.
/// `allow_cross` lets a rename that fails with EXDEV fall through to a
/// copy. Without it the copy does not start.
pub fn trash_move_locked(
    abs: &Path,
    meta: &fs::Metadata,
    trash: &TrashDir,
    allow_cross: bool,
) -> io::Result<String> {
    // From the name taken to the payload moved, or both undone: a Ctrl-C
    // never leaves a half-written record or a payload without one.
    let _critical = crate::interrupt::critical();
    // Keep the bytes of a name that is not UTF-8, as other tools do, so
    // two such names never fold into one replacement-character name.
    let base = crate::util::str_from_os_ref(abs.file_name().unwrap_or_default());

    let recorded: PathBuf = match &trash.topdir {
        Some(top) => abs
            .strip_prefix(top)
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| abs.to_path_buf()),
        None => abs.to_path_buf(),
    };
    let body = info::render_batch(&recorded, &info::now_local_string(), Some(info::batch_id()));

    let name = reserve_record(trash, &base, body.as_bytes())?;

    let dest = join_name(&trash.files(), &name);
    let moved = match rename_noreplace(abs, &dest) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if !allow_cross {
                // The devices looked the same, and the kernel still
                // refused the rename. Do not start the copy. The error
                // path below drops the record reserved above.
                Err(refuse_cross_device(abs, &trash.files(), meta))
            } else {
                // A directory inside that this user can't empty would stop the
                // removal halfway; refuse before copying, as a rename would.
                // A copy that would fill the trash's file system is refused too.
                tree_removable(abs, meta)
                    .and_then(|()| crate::space::guard_copy(abs, meta, &trash.files()))
                    .and_then(|()| {
                        // A Ctrl-C stops the copy, which then takes back what
                        // it made; the error path below removes the record.
                        crate::interrupt::abortable(|| move_by_copy(abs, &dest, meta))
                    })
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = moved {
        if let Some(left) = source_left(&e) {
            // The copy is whole and part of the original may be gone, so
            // the trash entry stays: dropping it would lose those files.
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "copied into the trash as '{}', but removing the original failed: {}; \
                     the rest of the original remains at '{}'",
                    crate::util::show_name(&name),
                    left.err,
                    crate::util::err_path(&left.kept),
                ),
            ));
        }
        if record_stays(&e) {
            // The payload is still in files/: a partial copy that could not
            // be removed, a published copy whose directory sync failed, or
            // a source that changed after publish. The record stays so that
            // leftover is not unaccounted for.
            return Err(e);
        }
        let _ = fs::remove_file(join_info(&trash.info(), &name));
        return Err(e);
    }
    Ok(name)
}

/// The start of the name of the file in `info/` that a put writes its
/// record into before it links the record to its trash name. `status
/// --check --fix` removes one that a killed put left behind.
pub const PUT_TEMP_PREFIX: &str = ".rtrash-put.";

/// How many names past the first a put tries for one item.
const NAME_TRIES: u64 = 10_000;

/// The trash names a put tries for `base`, in order: `base`, `base.2`
/// and on, skipping one a payload with no record already holds. `take`
/// claims a name (true), finds it taken (false) or fails; the first name
/// it claims is returned.
fn claim_name(
    trash: &TrashDir,
    base: &str,
    mut take: impl FnMut(&str) -> io::Result<bool>,
) -> io::Result<String> {
    let files = trash.files();
    for attempt in 0..=NAME_TRIES {
        let name = if attempt == 0 {
            base.to_string()
        } else {
            format!("{base}.{}", attempt + 1)
        };
        if crate::util::is_there(&join_name(&files, &name)) {
            continue;
        }
        if take(&name)? {
            return Ok(name);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not reserve a unique trash name",
    ))
}

/// Take a trash name for `base` in `trash` and give it the record
/// `body`, which appears whole or not at all.
///
/// The record is written and synced under a temporary name in `info/`
/// first, then hard-linked to `NAME.trashinfo`. link(2) fails when that
/// name exists, so it reserves the name as O_EXCL does, and a tool that
/// reads `info/` meanwhile never meets an empty or cut-off record. A put
/// killed before the link leaves only the temporary, which no other tool
/// reads as a record. On a file system with no hard links (FAT, exFAT,
/// some network mounts) the record is made in place with O_EXCL.
fn reserve_record(trash: &TrashDir, base: &str, body: &[u8]) -> io::Result<String> {
    let _critical = crate::interrupt::critical();
    let info_dir = trash.info();
    let (temp, mut file) = create_put_temp(&info_dir)?;
    crate::interrupt::test_seam("in-record");
    let written = file.write_all(body).and_then(|()| sync_file(&mut file));
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    let mut no_links = false;
    let linked = claim_name(trash, base, |name| {
        match link_record(&temp, &join_info(&info_dir, name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => {
                no_links = hard_links_unsupported(&e);
                Err(e)
            }
        }
    });
    let _ = fs::remove_file(&temp);
    let name = match linked {
        Err(_) if no_links => reserve_in_place(trash, base, body)?,
        other => other?,
    };
    // Durable reservation before payload move (crash mid-put must not leave a
    // truncated .trashinfo as the only recoverability record).
    let _ = sync_dir(&info_dir);
    Ok(name)
}

/// A fresh, empty `.rtrash-put.PID.N` in `info_dir` for a record.
fn create_put_temp(info_dir: &Path) -> io::Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    for n in 0..NAME_TRIES {
        let temp = info_dir.join(format!("{PUT_TEMP_PREFIX}{pid}.{n}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(f) => return Ok((temp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not make a temporary record",
    ))
}

/// Hard-link the written record `temp` to its trash name `dest`.
fn link_record(temp: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        if tests::NO_HARD_LINKS.with(std::cell::Cell::get) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
    }
    fs::hard_link(temp, dest)
}

/// Whether link(2) failed with `e` because the file system has no hard
/// links: EPERM on FAT and exFAT, EOPNOTSUPP or ENOSYS on some mounts.
fn hard_links_unsupported(e: &io::Error) -> bool {
    let codes = [libc::EPERM, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS];
    e.raw_os_error().is_some_and(|c| codes.contains(&c))
}

/// [`reserve_record`] where there are no hard links: create
/// `NAME.trashinfo` with O_EXCL, then write `body` into it. A write that
/// fails takes the record back.
fn reserve_in_place(trash: &TrashDir, base: &str, body: &[u8]) -> io::Result<String> {
    let _critical = crate::interrupt::critical();
    let info_dir = trash.info();
    let mut opened = None;
    let name = claim_name(trash, base, |name| {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(join_info(&info_dir, name))
        {
            Ok(f) => {
                opened = Some(f);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    })?;
    let Some(mut file) = opened else {
        return Err(io::Error::other("no record was opened"));
    };
    let written = file.write_all(body).and_then(|()| sync_file(&mut file));
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(join_info(&info_dir, &name));
        return Err(e);
    }
    Ok(name)
}

/// Flush file data+metadata to stable storage.
pub fn sync_file(file: &mut fs::File) -> io::Result<()> {
    file.sync_all()
}

fn sync_dir(path: &Path) -> io::Result<()> {
    let f = fs::File::open(path)?;
    f.sync_all()
}

fn sync_after_stage(dir: &Path) -> io::Result<()> {
    refuse_named("stage")?;
    sync_dir(dir)
}

fn sync_after_unlink(dir: &Path) -> io::Result<()> {
    refuse_named("unlink")?;
    sync_dir(dir)
}

fn sync_after_restore(dir: &Path) -> io::Result<()> {
    refuse_named("restore")?;
    sync_dir(dir)
}

fn sync_after_publish(dir: &Path) -> io::Result<()> {
    refuse_named("publish")?;
    sync_dir(dir)
}

fn refuse_named(which: &str) -> io::Result<()> {
    #[cfg(test)]
    {
        let seam = match which {
            "stage" => SyncSeam::SrcStage,
            "unlink" => SyncSeam::SrcUnlink,
            "restore" => SyncSeam::SrcRestore,
            "publish" => SyncSeam::Publish,
            _ => SyncSeam::Off,
        };
        if FAIL_SYNC.with(|c| c.get()) == seam {
            FAIL_SYNC.with(|c| c.set(SyncSeam::Off));
            let msg = if which == "publish" {
                "test publish sync failed"
            } else {
                "test source directory sync failed"
            };
            return Err(io::Error::other(msg));
        }
    }
    #[cfg(not(test))]
    let _ = which;
    Ok(())
}

/// Rename `src` onto `dest` only when `dest` is absent. Linux uses
/// `renameat2(RENAME_NOREPLACE)`. macOS uses `renamex_np(RENAME_EXCL)`.
/// Where that call is missing, the rename is refused. Linking `dest` and
/// then unlinking `src` is two steps: if the unlink fails, `dest` is
/// already a name of the inode and a later cleanup can drop the trash
/// record while that name remains. A plain `rename` is never used: it
/// would replace a name created after the caller looked.
fn rename_exclusive(src: &Path, dest: &Path) -> io::Result<()> {
    match rename_exclusive_os(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if exclusive_unavailable(&e) => rename_exclusive_fallback(src, dest, e),
        Err(e) => Err(e),
    }
}

fn rename_noreplace(src: &Path, dest: &Path) -> io::Result<()> {
    rename_exclusive(src, dest)
}

fn exclusive_unavailable(err: &io::Error) -> bool {
    let Some(code) = err.raw_os_error() else {
        return false;
    };
    // `ENOTSUP` and `EOPNOTSUPP` are one value on Linux and two elsewhere.
    code == libc::ENOSYS
        || code == libc::EINVAL
        || code == libc::ENOTSUP
        || code == libc::EOPNOTSUPP
}

fn rename_exclusive_os(src: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(code) = forced_exclusive_errno() {
        return Err(io::Error::from_raw_os_error(code));
    }
    let from = path_cstr(src)?;
    let to = path_cstr(dest)?;
    // Android has the same renameat2 syscall as Linux. libc 0.2.186
    // exposes `SYS_renameat2` on both, and `renameat2` the function on
    // Android. The syscall keeps musl, which does not always export the
    // function, on the same path.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // RENAME_NOREPLACE is 1.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                1usize,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(target_os = "macos")]
    {
        let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    // libc 0.2.186 has no exclusive-rename flag for FreeBSD, Dragonfly,
    // NetBSD or OpenBSD. `SHM_RENAME_NOREPLACE` is for shm, not files.
    // Those targets take the fallback below.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        let _ = (from, to);
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

#[cfg(test)]
fn forced_exclusive_errno() -> Option<i32> {
    let code = FORCE_EXCLUSIVE.with(|c| c.get());
    if code == 0 {
        None
    } else {
        Some(code)
    }
}

/// No atomic no-replace rename. A regular file is hard-linked onto
/// `dest` and the source name is then unlinked. A symbolic link is
/// created anew at `dest` and the source name is then unlinked. Either
/// new name is removed again if the source name cannot be unlinked. If
/// that removal also fails, the error is [`PublishedKept`] so a trash
/// record that already names `dest` is not dropped. A directory, or any
/// other type a link cannot publish, is refused.
fn rename_exclusive_fallback(src: &Path, dest: &Path, os_err: io::Error) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return publish_symlink(src, dest);
    }
    if meta.is_file() {
        return publish_hard_link(src, dest);
    }
    let kind = if meta.is_dir() {
        "directory"
    } else {
        "file of this type"
    };
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "cannot move '{}' onto '{}' without an exclusive rename ({os_err}); \
             a {kind} has no safe link to publish, so the move was refused",
            crate::util::err_path(src),
            crate::util::err_path(dest),
        ),
    ))
}

fn publish_hard_link(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let src_id = (meta.dev(), meta.ino());
    let from = path_cstr(src)?;
    let to = path_cstr(dest)?;
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // `linkat` made another name of `src_id`. A stat of `dest` here would
    // name a file that replaced that link, and the rollback would delete it.
    seam_replace_link_dest(dest);
    finish_link_move(src, dest, src_id, src_id, None)
}

fn publish_symlink(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let src_id = (meta.dev(), meta.ino());
    let target = fs::read_link(src)?;
    let target_c = path_cstr(&target)?;
    let to = path_cstr(dest)?;
    if unsafe { libc::symlinkat(target_c.as_ptr(), libc::AT_FDCWD, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let dest_id = match fs::symlink_metadata(dest) {
        Ok(linked) => (linked.dev(), linked.ino()),
        Err(e) if crate::util::is_gone(dest) => return Err(e),
        Err(e) => {
            return Err(published_kept(
                dest,
                format!("the new name could not be identified ({e})"),
            ));
        }
    };
    finish_link_move(src, dest, src_id, dest_id, Some(target))
}

/// The new name exists. Unlink the old one only when it is still the
/// inode that was linked, then drop the new one if that unlink fails.
/// A source that changed is left alone. Any error while checking the old
/// name still removes the new one, or keeps the record if that removal
/// fails, so a payload is never left without a record. When neither name
/// can be removed, the error is [`PublishedKept`] and it says that the
/// source is an extra hard link of the published file, or for a symbolic
/// link a second link to the same target.
fn finish_link_move(
    src: &Path,
    dest: &Path,
    src_id: (u64, u64),
    dest_id: (u64, u64),
    target: Option<PathBuf>,
) -> io::Result<()> {
    seam_replace_link_src(src);
    seam_reuse_link_src(src);
    let same = match same_linked_file(src, src_id, target.as_deref()) {
        Ok(same) => same,
        Err(e) => return roll_back_published(src, dest, dest_id, e),
    };
    if same {
        if let Err(e) = unlink_link_name(src) {
            let kept = match target.as_deref() {
                Some(to) => format!(
                    "is a second symbolic link to '{}', like the published one",
                    crate::util::err_path(to)
                ),
                None => "is an extra hard link of the published file".to_string(),
            };
            return match unlink_if_same(dest, dest_id) {
                Ok(()) => Err(e),
                Err(undo) => Err(published_kept(
                    dest,
                    format!(
                        "unlinking '{}' failed ({e}) and removing the new link failed ({undo}); \
                         '{}' {kept}",
                        crate::util::err_path(src),
                        crate::util::err_path(src),
                    ),
                )),
            };
        }
        return Ok(());
    }
    match unlink_if_same(dest, dest_id) {
        Ok(()) => Err(io::Error::other(format!(
            "not unlinking '{}': it is no longer the file that was linked; {}",
            crate::util::err_path(src),
            "the new name was removed",
        ))),
        Err(undo) => Err(published_kept(
            dest,
            format!(
                "'{}' changed before it could be unlinked \
                 and removing the new link failed ({undo})",
                crate::util::err_path(src),
            ),
        )),
    }
}

/// `dest` is already a name of the published file. Remove that name when
/// it is still `dest_id`. If it cannot be removed, keep the record.
fn roll_back_published(
    src: &Path,
    dest: &Path,
    dest_id: (u64, u64),
    cause: io::Error,
) -> io::Result<()> {
    match unlink_if_same(dest, dest_id) {
        Ok(()) => Err(cause),
        Err(undo) => Err(published_kept(
            dest,
            format!(
                "checking '{}' failed ({cause}) and removing the new link failed ({undo})",
                crate::util::err_path(src),
            ),
        )),
    }
}

fn same_linked_file(path: &Path, id: (u64, u64), target: Option<&Path>) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if crate::util::is_gone(path) => {
            let _ = e;
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    if observed_link_id((meta.dev(), meta.ino()), id) != id {
        return Ok(false);
    }
    let Some(want) = target else {
        return Ok(true);
    };
    // A regular file can be given the inode a symlink just freed. `read_link`
    // then fails with `EINVAL`. That is a different file, not an error that
    // may skip the rollback of `dest`.
    if !meta.file_type().is_symlink() {
        return Ok(false);
    }
    match fs::read_link(path) {
        Ok(got) if got == want => Ok(true),
        Ok(_) => Ok(false),
        Err(e)
            if e.raw_os_error() == Some(libc::EINVAL)
                || e.raw_os_error() == Some(libc::ENOENT)
                || crate::util::is_gone(path) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Device and inode the source check should see. A test can report the
/// published id for a file that has a new one: that is ext4 giving a
/// regular file the inode a symlink just freed. APFS does not, so the
/// suite can ask without the allocator.
fn observed_link_id(actual: (u64, u64), published: (u64, u64)) -> (u64, u64) {
    #[cfg(test)]
    if MATCH_LINK_ID.with(|c| c.replace(false)) {
        return published;
    }
    #[cfg(not(test))]
    let _ = published;
    actual
}

fn unlink_if_same(path: &Path, id: (u64, u64)) -> io::Result<()> {
    if same_linked_file(path, id, None)? {
        unlink_link_name(path)
    } else {
        Err(io::Error::other(format!(
            "'{}' is no longer the link this move created",
            crate::util::err_path(path),
        )))
    }
}

fn unlink_link_name(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if UNLINK_FAILS.with(|c| {
        let left = c.get();
        if left == 0 {
            false
        } else {
            c.set(left - 1);
            true
        }
    }) {
        return Err(io::Error::other("test unlink failed"));
    }
    let Some(name) = path.file_name() else {
        return Err(io::Error::other("cannot unlink a path with no name"));
    };
    let parent = open_dir(parent_dir(path))?;
    let name_c = name_cstr(name)?;
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name_c.as_ptr(), 0) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn seam_replace_link_src(path: &Path) {
    #[cfg(test)]
    if REPLACE_LINK_SRC.with(|c| c.replace(false)) {
        let _ = unlink_link_name(path);
        if let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            let _ = file.write_all(b"replacement-data");
        }
    }
    #[cfg(not(test))]
    let _ = path;
}

/// After `linkat` and before the source is checked: replace `dest` with a
/// different file. The unlink counter is put back, so the test can still
/// fail the source unlink that follows.
fn seam_replace_link_dest(path: &Path) {
    #[cfg(test)]
    if REPLACE_LINK_DEST.with(|c| c.replace(false)) {
        let saved = UNLINK_FAILS.with(|c| c.replace(0));
        let _ = unlink_link_name(path);
        UNLINK_FAILS.with(|c| c.set(saved));
        if let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            let _ = file.write_all(b"victim-dest");
        }
    }
    #[cfg(not(test))]
    let _ = path;
}

/// Replace a symlink at `path` with a regular file under a new inode,
/// after the published name exists and before the source is checked.
fn seam_reuse_link_src(path: &Path) {
    #[cfg(test)]
    if REUSE_LINK_SRC.with(|c| c.replace(false)) {
        reuse_link_src_as_file(path);
    }
    #[cfg(not(test))]
    let _ = path;
}

#[cfg(test)]
fn reuse_link_src_as_file(path: &Path) {
    if !matches!(crate::util::look(path), crate::util::Look::There(_)) {
        return;
    }
    // Created while the symlink still exists, then renamed over it, so the
    // inode cannot be the one just freed. ext4 would recycle that inode on
    // a create after unlink; APFS does not. Two files alive at once cannot
    // share an inode, and rename keeps the new file's.
    let staging = next_private(parent_dir(path), "fresh");
    let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
    else {
        return;
    };
    if file.write_all(b"reused-inode").is_err() {
        drop(file);
        let _ = unlink_link_name(&staging);
        return;
    }
    drop(file);
    if fs::rename(&staging, path).is_err() {
        let _ = unlink_link_name(&staging);
    }
}

fn info_mtime_secs(path: &Path) -> io::Result<i64> {
    use std::time::SystemTime;
    let meta = fs::metadata(path)?;
    let d = meta
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    Ok(d.as_secs() as i64)
}

/// Largest `directorysizes` cache read; a bigger one is ignored, and the
/// sizes are walked instead.
const SIZES_CAP: u64 = 64 << 20;

/// One line of a trash root's `directorysizes` cache: `SIZE MTIME NAME`,
/// where SIZE is the directory's block usage in bytes and MTIME the
/// seconds of its `.trashinfo` file's modification time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeLine {
    /// The directory's name under `files/`, decoded to its raw bytes.
    pub name: Vec<u8>,
    pub size: u64,
    pub mtime: i64,
}

/// Longest `directorysizes` line read. A name under `files/` is at most a
/// few hundred bytes even fully percent-encoded; a longer line is ignored
/// and the directory is walked. The value of every shorter line is unchanged.
const SIZE_LINE_MAX: usize = 64 * 1024;

/// Parse one `directorysizes` line, without its newline. The spec lets a
/// writer percent-encode anything from just `%` and newline up to every
/// byte RFC 2396 reserves, so the name is decoded and every comparison is
/// on its bytes: `My Dir`, `My%20Dir` and `My%20D%69r` name one directory.
///
/// `None` for a line that is not `SIZE MTIME NAME` with decimal numbers
/// (MTIME may be negative), for a line longer than [`SIZE_LINE_MAX`], and
/// for a name that cannot be a child of `files/`: empty, `.`, `..`, or
/// with a `/` or NUL byte. The spec refuses a `/` even as `%2F`.
pub fn directorysizes_parse_line(line: &[u8]) -> Option<SizeLine> {
    if line.len() > SIZE_LINE_MAX {
        return None;
    }
    let mut parts = line.splitn(3, |&b| b == b' ');
    let size = parse_u64_field(parts.next()?)?;
    let mtime = parse_i64_field(parts.next()?)?;
    let name = crate::util::url_decode_bytes(parts.next()?);
    let bad = name.is_empty()
        || name == b"."
        || name == b".."
        || name.iter().any(|&b| b == b'/' || b == 0);
    if bad {
        return None;
    }
    Some(SizeLine { name, size, mtime })
}

/// A decimal `u64`. Leading zeros do not change the value. More than 20
/// significant digits cannot fit, so the rest of a long run is not scanned
/// by the general parser.
fn parse_u64_field(b: &[u8]) -> Option<u64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut i = 0;
    while i + 1 < b.len() && b[i] == b'0' {
        i += 1;
    }
    let sig = &b[i..];
    if sig.len() > 20 {
        return None;
    }
    std::str::from_utf8(sig).ok()?.parse().ok()
}

/// A decimal `i64`, optional leading `-`. Same digit rule as
/// [`parse_u64_field`].
fn parse_i64_field(b: &[u8]) -> Option<i64> {
    let (neg, digits) = match b.strip_prefix(b"-") {
        Some(rest) => (true, rest),
        None => (false, b),
    };
    let v = parse_u64_field(digits)?;
    if neg {
        if v == i64::MAX as u64 + 1 {
            Some(i64::MIN)
        } else if v <= i64::MAX as u64 {
            Some(-(v as i64))
        } else {
            None
        }
    } else if v <= i64::MAX as u64 {
        Some(v as i64)
    } else {
        None
    }
}

/// Every valid line of the `directorysizes` cache at `path`, read by
/// [`info::read_bounded`] so a FIFO or device there cannot hang or flood a
/// command. The file is bytes, not text: a writer that encodes only `%`
/// and newline leaves other bytes of a name as they are. A later line for
/// a name replaces the earlier one, so each name appears once.
pub fn read_size_lines(path: &Path) -> io::Result<Vec<SizeLine>> {
    let body = info::read_bounded(path, SIZES_CAP)?;
    let mut lines: Vec<SizeLine> = Vec::new();
    let mut at: HashMap<Vec<u8>, usize> = HashMap::new();
    for line in body
        .split(|&b| b == b'\n')
        .filter_map(directorysizes_parse_line)
    {
        match at.get(&line.name) {
            Some(&i) => lines[i] = line,
            None => {
                at.insert(line.name.clone(), lines.len());
                lines.push(line);
            }
        }
    }
    Ok(lines)
}

/// Read the `directorysizes` cache of `trash`, let `edit` change its lines,
/// and write the result through a temporary file and a rename, as the spec
/// requires. Every line comes out in one encoding, a name once. A cache
/// that cannot be read counts as empty, since the cache may lose lines;
/// one left with no lines is removed. Nothing is written when `edit`
/// changes nothing.
///
/// Every update of the cache goes through here: a put, rm, restore, empty
/// and the write back of [`DirSizes`].
pub fn directorysizes_rewrite(
    trash: &TrashDir,
    edit: impl FnOnce(&mut Vec<SizeLine>),
) -> io::Result<()> {
    let path = trash.root.join("directorysizes");
    if crate::drm::root_frozen(&trash.root) {
        return Ok(());
    }
    let before = read_size_lines(&path).unwrap_or_default();
    let mut lines = before.clone();
    edit(&mut lines);
    if lines == before {
        return Ok(());
    }
    if lines.is_empty() {
        match crate::drm::remove_owned_file(&path) {
            Ok(true) => return Ok(()),
            Err(e) => return Err(e),
            Ok(false) => return fs::remove_file(&path),
        }
    }
    let body: String = lines
        .iter()
        .map(|l| {
            let enc = crate::util::url_encode(&l.name);
            format!("{} {} {enc}\n", l.size, l.mtime)
        })
        .collect();
    match crate::drm::write_owned_file(&path, body.as_bytes()) {
        Ok(true) => Ok(()),
        Err(e) => Err(e),
        Ok(false) => crate::file_replace::write_own(&path, body.as_bytes()),
    }
}

/// The raw bytes of trash entry `name`, as [`SizeLine::name`] holds them.
fn size_key(name: &str) -> Vec<u8> {
    crate::util::os_from_str(name).as_bytes().to_vec()
}

/// Insert or replace the `directorysizes` line of directory `name`,
/// whichever encoding the old line used.
pub fn directorysizes_upsert(
    trash: &TrashDir,
    name: &str,
    size: u64,
    mtime: i64,
) -> io::Result<()> {
    let name = size_key(name);
    directorysizes_rewrite(trash, |lines| {
        lines.retain(|l| l.name != name);
        lines.push(SizeLine { name, size, mtime });
    })
}

/// Drop the `directorysizes` line of `name`, if there is one (used by
/// selective trash-rm and restore).
pub fn directorysizes_remove(trash: &TrashDir, name: &str) {
    let name = size_key(name);
    let _ = directorysizes_rewrite(trash, |lines| lines.retain(|l| l.name != name));
}

/// Keep only the `directorysizes` lines of the entries in `kept`.
pub fn directorysizes_keep(trash: &TrashDir, kept: &[String]) {
    let keep: HashSet<Vec<u8>> = kept.iter().map(|n| size_key(n.as_str())).collect();
    let _ = directorysizes_rewrite(trash, |lines| lines.retain(|l| keep.contains(&l.name)));
}

/// The `directorysizes` cache of one trash root, read once. Sizes are
/// block usage as `du -B1` reports it ([`crate::fastdelete::disk_usage`]),
/// which the spec asks for.
///
/// Lookups that miss walk the payload and remember the result;
/// [`DirSizes::write_back`] then adds those lines and drops lines whose
/// directory is gone, the spec's suggested algorithm. Safe to share
/// between threads.
pub struct DirSizes<'a> {
    trash: &'a TrashDir,
    /// Decoded name to (size, trashinfo mtime).
    lines: HashMap<Vec<u8>, (u64, i64)>,
    misses: std::sync::Mutex<Vec<SizeLine>>,
}

impl<'a> DirSizes<'a> {
    pub fn load(trash: &'a TrashDir) -> Self {
        let lines = read_size_lines(&trash.root.join("directorysizes"))
            .unwrap_or_default()
            .into_iter()
            .map(|l| (l.name, (l.size, l.mtime)))
            .collect();
        DirSizes {
            trash,
            lines,
            misses: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The cached size of directory payload `name`, when its line is still
    /// valid: the payload is a directory and the line's mtime equals the
    /// current `.trashinfo` mtime.
    pub fn cached(&self, name: &str) -> Option<u64> {
        let meta = fs::symlink_metadata(join_name(&self.trash.files(), name)).ok()?;
        if !meta.is_dir() {
            return None;
        }
        self.cached_dir(name)
    }

    /// [`Self::cached`] for a payload already known to be a directory.
    fn cached_dir(&self, name: &str) -> Option<u64> {
        let (size, mtime) = *self.lines.get(&size_key(name))?;
        let info = join_info(&self.trash.info(), name);
        (info_mtime_secs(&info).ok()? == mtime).then_some(size)
    }

    /// Bytes of the payload `files/NAME`: the cache for a directory with a
    /// valid line, otherwise a walk, remembered for [`Self::write_back`]
    /// when the payload is a directory with a `.trashinfo`.
    pub fn payload_bytes(&self, name: &str) -> u64 {
        let payload = join_name(&self.trash.files(), name);
        let Ok(meta) = fs::symlink_metadata(&payload) else {
            return 0;
        };
        if !meta.is_dir() {
            // One stat answers for a file, a symlink or a special file.
            return crate::du_fs::disk_bytes(&payload, &meta);
        }
        if let Some(size) = self.cached_dir(name) {
            return size;
        }
        let size = crate::fastdelete::disk_usage(&payload);
        let info = join_info(&self.trash.info(), name);
        {
            if let Ok(mtime) = info_mtime_secs(&info) {
                self.misses
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(SizeLine {
                        name: size_key(name),
                        size,
                        mtime,
                    });
            }
        }
        size
    }

    /// Payload plus `.trashinfo` bytes for one entry.
    pub fn entry_bytes(&self, name: &str) -> u64 {
        let info = join_info(&self.trash.info(), name);
        let info_sz =
            fs::symlink_metadata(&info).map_or(0, |m| crate::du_fs::disk_bytes(&info, &m));
        self.payload_bytes(name).saturating_add(info_sz)
    }

    /// Write the sizes walked since [`Self::load`] into the cache, and drop
    /// lines whose payload is no longer a directory. Nothing is written when
    /// nothing changed. Best effort: a trash root this user cannot write
    /// keeps its old cache.
    pub fn write_back(self) {
        self.write_back_with(true);
    }

    /// [`Self::write_back`] for a caller that already holds the root's
    /// [`TrashLock`].
    pub fn write_back_locked(self) {
        self.write_back_with(false);
    }

    fn write_back_with(self, lock: bool) {
        let misses = self.misses.into_inner().unwrap_or_else(|e| e.into_inner());
        let files = self.trash.files();
        let gone = |name: &[u8]| {
            let path = files.join(OsStr::from_bytes(name));
            match crate::util::look(&path) {
                crate::util::Look::Gone => true,
                crate::util::Look::There(meta) => !meta.is_dir(),
                crate::util::Look::Unreachable(_) => false,
            }
        };
        if misses.is_empty() && !self.lines.keys().any(|name| gone(name)) {
            return;
        }
        let _lock = if lock {
            match TrashLock::acquire(&self.trash.root) {
                Ok(l) => Some(l),
                Err(_) => return,
            }
        } else {
            None
        };
        // The rewrite reads again under the lock: a put may have added a
        // line meanwhile.
        let _ = directorysizes_rewrite(self.trash, |lines| {
            lines.retain(|l| !gone(&l.name));
            for miss in misses {
                lines.retain(|l| l.name != miss.name);
                lines.push(miss);
            }
        });
    }
}

/// Cached directory payload size from `$trash/directorysizes` when the line
/// is still valid for `name` (see [`DirSizes::cached`]). Any doubt → `None`
/// so callers walk instead.
pub fn directorysizes_cached_size(trash: &TrashDir, name: &str) -> Option<u64> {
    DirSizes::load(trash).cached(name)
}

/// Approximate reclaimable bytes for one named trash entry (payload + its
/// `.trashinfo` when present). A directory payload uses a valid
/// `directorysizes` line; callers sizing many entries should hold one
/// [`DirSizes`] and write it back instead.
pub fn entry_reclaim_bytes(trash: &TrashDir, name: &str) -> u64 {
    DirSizes::load(trash).entry_bytes(name)
}

/// Reclaimable bytes for a path under `files/` (top-level name), using the
/// directorysizes cache when the payload is a directory with a valid line.
pub fn files_child_reclaim_bytes(trash: &TrashDir, path: &Path) -> u64 {
    match path.file_name() {
        Some(name) if path.parent() == Some(trash.files().as_path()) => {
            DirSizes::load(trash).payload_bytes(&crate::util::str_from_os_ref(name))
        }
        _ => crate::fastdelete::disk_usage(path),
    }
}

fn remove_any(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.is_dir() {
        // scratch: callers decide; permanent_guard::remove gates user data.
        crate::fastdelete::remove_path(path)
    } else {
        fs::remove_file(path)
    }
}

/// Owned directory descriptors one walk keeps open. Deeper frames close
/// their shallowest ancestors and reopen them through `..`.
const WALK_FD_BUDGET: usize = 16;

/// One directory on an explicit walk stack.
struct WalkDir {
    fd: Option<OwnedFd>,
    /// Device and inode, recorded when `fd` is closed.
    id: (u64, u64),
    entries: Vec<OsString>,
}

fn open_dir_nofollow(path: &Path) -> io::Result<OwnedFd> {
    let c = path_cstr(path)?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// A directory opened through any symlinks on the way, for a parent
/// whose own path may be a link (a symlinked trash folder).
fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let c = path_cstr(path)?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_dir(dirfd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn name_cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

fn fstatat_nofollow(dirfd: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn is_type(st: &libc::stat, kind: libc::mode_t) -> bool {
    (st.st_mode & libc::S_IFMT) == kind
}

fn file_id(st: &libc::stat) -> (u64, u64) {
    // `as _` so a platform whose `dev_t` is not `u64` still builds, and a
    // platform where it already is does not cast a type to itself.
    (st.st_dev as _, st.st_ino as _)
}

fn fd_dev_ino(fd: RawFd) -> io::Result<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Open the parent of `child` through `..` and check it is still `id`.
fn reopen_parent_dir(child: RawFd, id: (u64, u64)) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            child,
            c"..".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if fd_dev_ino(fd.as_raw_fd())? != id {
        return Err(io::Error::other(
            "the directory moved while it was being copied",
        ));
    }
    Ok(fd)
}

/// Names in `dirfd`, not `.` or `..`. The descriptor stays open.
fn read_names(dirfd: RawFd) -> io::Result<Vec<OsString>> {
    // A previous read of this description left the offset at the end.
    // `fdopendir` does not rewind, so start at the first entry.
    if unsafe { libc::lseek(dirfd, 0, libc::SEEK_SET) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let dup = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    let dir = unsafe { libc::fdopendir(dup) };
    if dir.is_null() {
        let e = io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(e);
    }
    let mut names = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            break;
        }
        let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from(OsStr::from_bytes(bytes)));
    }
    unsafe { libc::closedir(dir) };
    Ok(names)
}

fn walk_fd(frame: &WalkDir) -> RawFd {
    frame.fd.as_ref().map_or(-1, |f| f.as_raw_fd())
}

/// Close the shallowest open frame once more than [`WALK_FD_BUDGET`]
/// directories are open, so depth never costs a descriptor per level.
fn trim_walk(stack: &mut [WalkDir], lo: &mut usize) -> io::Result<()> {
    if stack.len() - *lo <= WALK_FD_BUDGET {
        return Ok(());
    }
    let f = &mut stack[*lo];
    if let Some(old) = f.fd.take() {
        f.id = fd_dev_ino(old.as_raw_fd())?;
    }
    *lo += 1;
    Ok(())
}

/// Reopen `stack[parent]` from `child` when its descriptor was closed.
fn restore_parent(
    stack: &mut [WalkDir],
    parent: usize,
    child: RawFd,
    lo: &mut usize,
) -> io::Result<()> {
    if stack[parent].fd.is_none() {
        stack[parent].fd = Some(reopen_parent_dir(child, stack[parent].id)?);
        *lo = parent;
    }
    *lo = (*lo).min(stack.len());
    Ok(())
}

/// What a cross-device move must know of an entry before it unlinks it:
/// its mode, its owner, and whether a file flag pins it in place.
#[derive(Clone, Copy, Debug)]
struct Node {
    mode: libc::mode_t,
    uid: libc::uid_t,
    pinned: bool,
}

impl Node {
    fn of(st: &libc::stat, pinned: bool) -> Node {
        Node {
            mode: st.st_mode,
            uid: st.st_uid,
            pinned,
        }
    }
}

/// Why this user could not unlink `entry` from the directory `dir`, past
/// the write and search permission an `access` check already covers, or
/// `None` when nothing stands in the way. An immutable or append-only
/// flag stops root too; the sticky bit does not.
fn unlink_blocker(dir: Node, entry: Node, euid: libc::uid_t) -> Option<&'static str> {
    if dir.pinned {
        return Some("its directory is immutable or append-only");
    }
    if entry.pinned {
        return Some("it is immutable or append-only");
    }
    let sticky = dir.mode & libc::S_ISVTX != 0;
    if sticky && euid != 0 && entry.uid != euid && dir.uid != euid {
        return Some("another user owns it in a sticky directory");
    }
    None
}

/// Whether the entry `name` in `dirfd` (`st`, not followed) is immutable
/// or append-only. Linux reads the statx attributes by syscall, since the
/// libc crate has no statx wrapper on every musl; the struct is 256
/// bytes, with `stx_attributes` the u64 at offset 8. A kernel without
/// statx answers no.
#[cfg(target_os = "linux")]
fn pinned_at(dirfd: RawFd, name: &CStr, _st: &libc::stat) -> bool {
    const STATX_TYPE: libc::c_uint = 0x1;
    const IMMUTABLE_OR_APPEND: u64 = 0x10 | 0x20;
    let mut buf = [0u64; 32];
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            dirfd,
            name.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            STATX_TYPE,
            buf.as_mut_ptr(),
        )
    };
    rc == 0 && buf[1] & IMMUTABLE_OR_APPEND != 0
}

/// Whether `st` carries a user or system immutable or append-only flag.
#[cfg(target_os = "macos")]
fn pinned_at(_dirfd: RawFd, _name: &CStr, st: &libc::stat) -> bool {
    let flags = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
    st.st_flags & flags != 0
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pinned_at(_dirfd: RawFd, _name: &CStr, _st: &libc::stat) -> bool {
    false
}

/// A permission error for the entry `name` that `why` stops.
fn blocked(name: &OsStr, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "cannot remove '{}': {why}",
            crate::util::term_text(&name.to_string_lossy())
        ),
    )
}

/// The [`Node`] of `path` once this user may unlink it from its
/// directory: the directory lets it write and search, and
/// [`unlink_blocker`] finds nothing. Checked before a copy, since a
/// rename across devices fails with EXDEV before any permission check
/// and the copy would then leave a whole original behind, or a half one.
fn entry_removable(path: &Path) -> io::Result<Node> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent_c = path_cstr(parent)?;
    if unsafe { libc::access(parent_c.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let dir = open_dir(parent)?;
    let dirfd = dir.as_raw_fd();
    let mut dst: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dirfd, &mut dst) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let dir_node = Node::of(&dst, pinned_at(dirfd, c".", &dst));
    let name_c = name_cstr(name)?;
    let st = fstatat_nofollow(dirfd, &name_c)?;
    let node = Node::of(&st, pinned_at(dirfd, &name_c, &st));
    if let Some(why) = unlink_blocker(dir_node, node, unsafe { libc::geteuid() }) {
        return Err(blocked(name, why));
    }
    Ok(node)
}

/// Ok when this user may unlink `path` from its directory and every
/// entry under it, as a copy across devices must before it starts: each
/// directory lets it write and search, and [`unlink_blocker`] passes each
/// entry. The walk keeps its own stack: a chain of any depth stays off
/// the thread stack, and paths past `PATH_MAX` are reached by descriptor.
fn tree_removable(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let item = entry_removable(path)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let euid = unsafe { libc::geteuid() };
    let c = path_cstr(path)?;
    if unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let root = open_dir_nofollow(path)?;
    let root_dev = fd_dev_ino(root.as_raw_fd())?.0;
    let entries = read_names(root.as_raw_fd())?;
    let mut stack = vec![WalkDir {
        fd: Some(root),
        id: (0, 0),
        entries,
    }];
    // The node of each frame's directory, in step with `stack`.
    let mut nodes = vec![item];
    // Frames below `lo` have their descriptors closed; the root never does.
    let mut lo = 1usize;
    loop {
        let top = stack.len() - 1;
        let Some(name) = stack[top].entries.pop() else {
            if top == 0 {
                return Ok(());
            }
            let Some(done) = stack.pop() else {
                return Ok(());
            };
            nodes.pop();
            let parent = top - 1;
            restore_parent(&mut stack, parent, walk_fd(&done), &mut lo)?;
            continue;
        };
        let dirfd = walk_fd(&stack[top]);
        let name_c = name_cstr(&name)?;
        let st = fstatat_nofollow(dirfd, &name_c)?;
        let node = Node::of(&st, pinned_at(dirfd, &name_c, &st));
        if let Some(why) = unlink_blocker(nodes[top], node, euid) {
            return Err(blocked(&name, why));
        }
        // A symlink is not a directory, even when its target is one.
        if !is_type(&st, libc::S_IFDIR) {
            continue;
        }
        if st.st_dev as u64 != root_dev {
            return Err(io::Error::other(
                "refusing to enter a directory on another device",
            ));
        }
        if unsafe { libc::faccessat(dirfd, name_c.as_ptr(), libc::W_OK | libc::X_OK, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let child = openat_dir(dirfd, &name_c)?;
        let entries = read_names(child.as_raw_fd())?;
        stack.push(WalkDir {
            fd: Some(child),
            id: (0, 0),
            entries,
        });
        nodes.push(node);
        trim_walk(&mut stack, &mut lo)?;
    }
}

/// Give the owner write access to every directory under `path`, so a
/// half-made copy of a read-only tree can be removed again. Same walk as
/// [`tree_removable`]: no recursion, and no path long enough to fail.
/// Production cleanup now chmods through the directory descriptor.
#[cfg(test)]
fn make_tree_writable(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    }
    let Ok(root) = open_dir_nofollow(path) else {
        return;
    };
    let Ok(entries) = read_names(root.as_raw_fd()) else {
        return;
    };
    let mut stack = vec![WalkDir {
        fd: Some(root),
        id: (0, 0),
        entries,
    }];
    let mut lo = 1usize;
    loop {
        let top = stack.len() - 1;
        let Some(name) = stack[top].entries.pop() else {
            if top == 0 {
                return;
            }
            let done = stack.pop().expect("child frame");
            let parent = top - 1;
            if restore_parent(&mut stack, parent, walk_fd(&done), &mut lo).is_err() {
                return;
            }
            continue;
        };
        let dirfd = walk_fd(&stack[top]);
        let Ok(name_c) = name_cstr(&name) else {
            continue;
        };
        let Ok(st) = fstatat_nofollow(dirfd, &name_c) else {
            continue;
        };
        if !is_type(&st, libc::S_IFDIR) {
            continue;
        }
        let Ok(child) = openat_dir(dirfd, &name_c) else {
            continue;
        };
        chmod_dir_fd(child.as_raw_fd());
        let Ok(entries) = read_names(child.as_raw_fd()) else {
            continue;
        };
        stack.push(WalkDir {
            fd: Some(child),
            id: (0, 0),
            entries,
        });
        if trim_walk(&mut stack, &mut lo).is_err() {
            return;
        }
    }
}

fn chmod_dir_fd(fd: RawFd) {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return;
    }
    let mode = st.st_mode;
    if (mode & 0o700) == 0o700 {
        return;
    }
    unsafe { libc::fchmod(fd, (mode & 0o7777) | 0o700) };
}

/// Remove a path whatever it is; used by empty, restore force-overwrite, and error cleanup.
/// The descriptor walk unlinks it (and a btrfs subvolume root is destroyed first).
pub fn remove_any_path(path: &Path) -> io::Result<()> {
    // scratch: the primitive; permanent_guard::remove gates user data.
    crate::fastdelete::remove_path(path)
}

/// Whether `path` is a regular file, not followed if it is a link: the
/// only thing a `.trashinfo` record can be. A folder, link, fifo or
/// socket by that name is something else, and no record removal takes it.
pub fn is_record_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Remove the `.trashinfo` record at `path`, and only a record: anything
/// [`is_record_file`] does not take is refused and left in place. The
/// removal is one unlink, which cannot take a folder even if one replaces
/// the file after the look, and takes only the link itself if a link
/// does. Callers that delete for good go through
/// [`crate::permanent_guard::remove_record`].
pub fn remove_record(path: &Path) -> io::Result<()> {
    if !is_record_file(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file, so not a record; left in place",
        ));
    }
    if let Some(root) = path.parent().and_then(|info| info.parent()) {
        crate::catalog_cache::invalidate_root(root);
    }
    fs::remove_file(path)
}

/// Move `src` to `dest`, falling back to copy+delete across devices (EXDEV).
/// Used by restore when the trash entry lives on a different filesystem than
/// the original path (e.g. home-trash fallback after a volume was full).
pub fn relocate(src: &Path, dest: &Path) -> io::Result<()> {
    relocate_with(src, dest, true)
}

/// [`relocate`] without the free space check, for putting a payload back
/// where it was after a failed restore.
pub fn relocate_back(src: &Path, dest: &Path) -> io::Result<()> {
    relocate_with(src, dest, false)
}

fn relocate_with(src: &Path, dest: &Path, check_space: bool) -> io::Result<()> {
    match rename_exclusive(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            let meta = fs::symlink_metadata(src)?;
            tree_removable(src, &meta)?;
            if check_space {
                let parent = dest.parent().filter(|p| !p.as_os_str().is_empty());
                crate::space::guard_copy(src, &meta, parent.unwrap_or(Path::new(".")))?;
            }
            move_by_copy(src, dest, &meta)
        }
        Err(e) => Err(e),
    }
}

/// The error of a [`move_by_copy`] that failed after its copy was whole:
/// the copy at `dest` is complete, and part of the source may be gone.
/// `kept` is where that remainder still is. The source was renamed aside
/// before the copy, so a removal that stops partway leaves it there.
#[derive(Debug)]
pub struct SourceLeft {
    pub dest: PathBuf,
    /// Where the rest of the source still is.
    pub kept: PathBuf,
    pub err: io::Error,
}

impl std::fmt::Display for SourceLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the copy at '{}' is whole, but removing the source failed: {}; \
             the rest remains at '{}'",
            crate::util::err_path(&self.dest),
            self.err,
            crate::util::err_path(&self.kept),
        )
    }
}

impl std::error::Error for SourceLeft {}

/// The [`SourceLeft`] inside `e`, when there is one: the copy is whole,
/// so the caller must keep it.
pub fn source_left(e: &io::Error) -> Option<&SourceLeft> {
    e.get_ref()?.downcast_ref::<SourceLeft>()
}

/// Move `src` to `dest` by copying it there and then removing it, the one
/// place that does both (put into a trash on another device, restore out
/// of one). The source is renamed, without replacing anything, to a private
/// name on its own file system first, so the object removed later is the
/// one that was copied. The copy is written under a private name beside
/// `dest`, checked, synced, and published by a rename that also refuses to
/// replace. The staged source is removed only when the file descriptors
/// opened for that check still match. A failure renames the staged source
/// back unless that path was recreated, in which case the staged source
/// stays at the path the error names. A partial copy is removed, or, when
/// that removal fails, left at a named path ([`PartialKept`]). Once the
/// copy is published, a removal of the staged source that stops partway
/// keeps the copy and returns a [`SourceLeft`] (trash-cli #429).
///
/// Callers ask [`tree_removable`] first, so that removal rarely fails.
fn move_by_copy(src: &Path, dest: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if !crate::util::is_gone(dest) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination exists",
        ));
    }
    let stage_src = match move_to_private(src, parent_dir(src), "src") {
        Ok(path) => path,
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "could not stage '{}': {e}; nothing was moved",
                    crate::util::err_path(src)
                ),
            ));
        }
    };
    if let Err(e) = sync_after_stage(parent_dir(&stage_src)) {
        return restore_staged(src, &stage_src, stage_sync_error(src, e));
    }
    match publish_staged(&stage_src, dest, meta) {
        Ok(()) => {
            let parent = parent_dir(&stage_src).to_path_buf();
            remove_any(&stage_src, meta).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    SourceLeft {
                        dest: dest.to_path_buf(),
                        kept: stage_src,
                        err,
                    },
                )
            })?;
            sync_after_unlink(&parent).map_err(|err| {
                published_kept(
                    dest,
                    format!("the source was removed, but syncing its directory failed: {err}"),
                )
            })
        }
        Err((cause, stage_dst)) => undo_publish(src, &stage_src, dest, cause, &stage_dst),
    }
}

fn stage_sync_error(src: &Path, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "could not sync the source directory after staging '{}': {err}; \
             nothing was published",
            crate::util::err_path(src)
        ),
    )
}

fn undo_publish(
    src: &Path,
    stage_src: &Path,
    _dest: &Path,
    cause: io::Error,
    stage_dst: &OwnedDir,
) -> io::Result<()> {
    if source_changed(&cause).is_some() {
        // The copy is already at `dest`. The changed source stays at its
        // private name, which the error names. The empty staging directory
        // goes only when it is still the one this move created.
        let _ = take_back_owned(stage_dst);
        return Err(cause);
    }
    let cause = if as_published(&cause).is_some() {
        let _ = take_back_owned(stage_dst);
        cause
    } else {
        match take_back_owned(stage_dst) {
            Ok(()) => cause,
            Err(rm) => {
                let err = leftover_error(&stage_dst.inner(), &stage_dst.path, cause, rm);
                // The copy now sits under a private name, not at `dest`.
                // Drop the wrapper only once that copy has left it.
                if crate::util::is_gone(&stage_dst.inner()) {
                    drop_empty_stage(stage_dst);
                }
                err
            }
        }
    };
    restore_staged(src, stage_src, cause)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn next_private(parent: &Path, kind: &str) -> PathBuf {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".rtrash-{kind}-{}-{n}", std::process::id()))
}

/// Rename `src` onto a fresh private name under `parent`. A name that
/// appeared between the choice and the rename is left alone and another
/// name is tried. The rename never replaces.
fn move_to_private(src: &Path, parent: &Path, kind: &str) -> io::Result<PathBuf> {
    let mut last = None;
    for _ in 0..64 {
        let path = next_private(parent, kind);
        plant_collider(&path);
        match rename_exclusive(src, &path) {
            Ok(()) => return Ok(path),
            Err(e) if name_taken(&e) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("could not choose a private staging name")))
}

/// A directory this move created with `mkdirat` on `parent`. `fd` is that
/// directory. A secret marker written through `fd` has to be visible at
/// `path` before the directory is owned, so an empty directory swapped
/// onto the name is not adopted. Cleanup removes it only through a
/// directory descriptor, after that descriptor's device and inode are
/// read again.
struct OwnedDir {
    path: PathBuf,
    fd: Option<OwnedFd>,
    parent: Option<OwnedFd>,
    dev: u64,
    ino: u64,
}

impl OwnedDir {
    fn none() -> Self {
        Self {
            path: PathBuf::new(),
            fd: None,
            parent: None,
            dev: 0,
            ino: 0,
        }
    }

    fn inner(&self) -> PathBuf {
        self.path.join("copy")
    }

    /// The open directory, when its device and inode are still the ones
    /// recorded at `mkdir` and the path still names that directory.
    fn is_ours(&self) -> bool {
        let Some(fd) = self.fd.as_ref() else {
            return false;
        };
        let Ok((dev, ino)) = fd_dev_ino(fd.as_raw_fd()) else {
            return false;
        };
        if dev != self.dev || ino != self.ino || self.path.as_os_str().is_empty() {
            return false;
        }
        fs::symlink_metadata(&self.path)
            .ok()
            .is_some_and(|meta| meta.dev() == dev && meta.ino() == ino)
    }
}

/// `mkdir` a fresh mode-0700 directory. A name taken between the choice
/// and the call is left in place and another name is tried.
fn reserve_dir(parent: &Path, kind: &str) -> io::Result<OwnedDir> {
    let mut last = None;
    for _ in 0..64 {
        let path = next_private(parent, kind);
        collide_dest(&path);
        match mkdir_owned(&path) {
            Ok(dir) => return Ok(dir),
            Err(e) if name_taken(&e) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("could not choose a private staging name")))
}

/// Name of the secret file `mkdir_owned` writes through the directory
/// descriptor. The path is owned only when this file is readable there
/// with the same bytes.
const ID_MARKER: &str = ".rtrash-id";

fn mkdir_owned(path: &Path) -> io::Result<OwnedDir> {
    let parent_path = parent_dir(path);
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a staging directory needs a name",
        )
    })?;
    let parent = open_dir(parent_path)?;
    let name_c = name_cstr(name)?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let secret = identity_secret();
    // `mkdirat` does not return a descriptor, so the open is a second call.
    // An empty directory swapped onto the name in between has no entries and
    // cannot be told from the directory just created. Writing the marker
    // there does not remove a file that was already inside it, and a later
    // cleanup may remove that empty directory. A directory that already has
    // an entry is not ours: leave it, and do not write the marker into it.
    seam_before_open(path);
    {
        let planted = openat_dir(parent.as_raw_fd(), &name_c)?;
        if !read_names(planted.as_raw_fd())?.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the staging directory was not empty when it was opened",
            ));
        }
        write_id_marker(planted.as_raw_fd(), &secret)?;
    }
    seam_after_mkdir(path);
    let fd = openat_dir(parent.as_raw_fd(), &name_c)?;
    if !id_marker_on_fd(fd.as_raw_fd(), &secret) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the staging directory was replaced before it was identified",
        ));
    }
    let _ = unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) };
    let _ = unlink_at_name(fd.as_raw_fd(), OsStr::new(ID_MARKER), false);
    let (dev, ino) = fd_dev_ino(fd.as_raw_fd())?;
    let st = fstatat_nofollow(parent.as_raw_fd(), &name_c)?;
    if file_id(&st) != (dev, ino) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the staging directory was replaced before it was identified",
        ));
    }
    Ok(OwnedDir {
        path: path.to_path_buf(),
        fd: Some(fd),
        parent: Some(parent),
        dev,
        ino,
    })
}

fn identity_secret() -> [u8; 16] {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed) as u128;
    let mixed = tick ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (std::process::id() as u128) << 32;
    let mut secret = [0u8; 16];
    secret[..8].copy_from_slice(&mixed.to_le_bytes()[..8]);
    secret[8..].copy_from_slice(&mixed.rotate_left(17).to_le_bytes()[..8]);
    secret
}

fn write_id_marker(dirfd: RawFd, secret: &[u8]) -> io::Result<()> {
    let name = name_cstr(OsStr::new(ID_MARKER))?;
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    file.write_all(secret)?;
    file.sync_all()?;
    Ok(())
}

fn id_marker_on_fd(dirfd: RawFd, secret: &[u8]) -> bool {
    let Ok(name) = name_cstr(OsStr::new(ID_MARKER)) else {
        return false;
    };
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let mut got = Vec::new();
    match std::io::Read::read_to_end(&mut file, &mut got) {
        Ok(_) => got == secret,
        Err(_) => false,
    }
}

fn seam_before_open(path: &Path) {
    #[cfg(test)]
    if SWAP_BEFORE_OPEN.with(|c| c.replace(false)) {
        let marker = !SWAP_EMPTY.with(|c| c.replace(false));
        swap_in_foreign(path, marker);
    }
    #[cfg(not(test))]
    let _ = path;
}

fn seam_after_mkdir(path: &Path) {
    #[cfg(test)]
    if SWAP_AFTER_MKDIR.with(|c| c.replace(false)) {
        let marker = !SWAP_EMPTY.with(|c| c.replace(false));
        swap_in_foreign(path, marker);
    }
    #[cfg(not(test))]
    let _ = path;
}

fn seam_before_remove(path: &Path) {
    #[cfg(test)]
    if SWAP_BEFORE_REMOVE.with(|c| c.replace(false)) {
        let marker = !SWAP_EMPTY.with(|c| c.replace(false));
        swap_in_foreign(path, marker);
    }
    #[cfg(not(test))]
    let _ = path;
}

/// Move `path` aside and put another directory at the name. With
/// `marker`, that directory holds a file named `marker` containing
/// `foreign`, so a recursive delete is visible. Without it the directory
/// is empty, so a plain `remove_dir` would take it.
#[cfg(test)]
fn swap_in_foreign(path: &Path, marker: bool) {
    let Some(name) = path.file_name() else {
        return;
    };
    let mut aside = name.to_os_string();
    aside.push(".aside");
    let aside = path.with_file_name(aside);
    if fs::rename(path, &aside).is_err() {
        return;
    }
    #[cfg(test)]
    SWAPPED_AT.with(|c| *c.borrow_mut() = Some(path.to_path_buf()));
    if fs::DirBuilder::new().mode(0o700).create(path).is_err() || !marker {
        return;
    }
    if let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path.join("marker"))
    {
        let _ = file.write_all(b"foreign");
    }
}

fn name_taken(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EEXIST | libc::ENOTDIR | libc::EISDIR)
    ) || err.kind() == io::ErrorKind::AlreadyExists
}

fn collide_dest(path: &Path) {
    #[cfg(test)]
    if COLLIDE_DEST.with(|c| c.replace(false)) && fs::create_dir(path).is_ok() {
        if let Ok(mut marker) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path.join("marker"))
        {
            let _ = marker.write_all(b"dest-collider");
        }
    }
    #[cfg(not(test))]
    let _ = path;
}

fn plant_collider(path: &Path) {
    #[cfg(test)]
    if COLLIDE_STAGE.with(|c| c.replace(false)) && fs::create_dir(path).is_ok() {
        if let Ok(mut marker) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path.join("marker"))
        {
            let _ = marker.write_all(b"collider");
        }
    }
    #[cfg(not(test))]
    let _ = path;
}

/// Copy `src` into a directory this move created beside `dest`, check it,
/// sync it, and rename that copy onto `dest`. The `Err` directory is
/// removed only when it is still the one `mkdir` created.
fn publish_staged(
    src: &Path,
    dest: &Path,
    meta: &fs::Metadata,
) -> Result<(), (io::Error, OwnedDir)> {
    let parent = parent_dir(dest);
    let owned = match reserve_dir(parent, "dst") {
        Ok(dir) => dir,
        Err(e) => return Err((e, OwnedDir::none())),
    };
    let stage = owned.inner();
    if let Err(e) = write_checked_copy(src, dest, parent, &stage, meta) {
        return Err((e, owned));
    }
    let _ = take_back_owned(&owned);
    Ok(())
}

fn write_checked_copy(
    src: &Path,
    dest: &Path,
    parent: &Path,
    stage: &Path,
    meta: &fs::Metadata,
) -> io::Result<()> {
    copy_recursive(src, stage, meta)?;
    spoil_for_test(stage);
    verify_tree(src, stage)?;
    // A change made after the names and bytes were read has to fail this
    // second check. The staged source is then restored, not unlinked.
    poke_after_verify(src, stage);
    verify_tree(src, stage)?;
    let watch = arm_files(src)?;
    sync_tree(stage)?;
    sync_dir(parent)?;
    rename_exclusive(stage, dest)?;
    if let Err(e) = sync_after_publish(parent) {
        return Err(published_kept(
            dest,
            format!("syncing its directory failed: {e}; the original was kept"),
        ));
    }
    if let Err(e) = recheck_source(src, dest, &watch) {
        return Err(changed_source(dest, src, e));
    }
    Ok(())
}

/// Remove `dir` only when the entry renamed aside from its path is still
/// the directory `mkdir` opened. A path exchanged after that check is
/// renamed back, or left under the quarantine name, and is not deleted.
/// `Ok` when there is nothing of ours to remove.
fn take_back_owned(dir: &OwnedDir) -> io::Result<()> {
    if !dir.is_ours() {
        return Ok(());
    }
    seam_before_remove(&dir.path);
    if cleanup_refused() {
        return Err(io::Error::other("test cleanup failed"));
    }
    retire_owned(dir)
}

/// Remove a staging directory that is still ours and now empty. A
/// directory that still holds the copy, or that is not ours, stays.
fn drop_empty_stage(dir: &OwnedDir) {
    if !dir.is_ours() {
        return;
    }
    seam_before_remove(&dir.path);
    let _ = retire_owned(dir);
}

/// A name held through its parent descriptor. `holder` is the private
/// directory this move created around the quarantine, when the rename
/// into it succeeded.
struct Quarantine {
    parent: OwnedFd,
    name: OsString,
    path: PathBuf,
    holder: Option<Holder>,
}

struct Holder {
    parent: OwnedFd,
    name: OsString,
    dev: u64,
    ino: u64,
}

/// Clear `dir` through its descriptor and `unlinkat` it only while the
/// quarantined name still has that device and inode. A name that does not
/// match is left where it is and is never renamed onto `dir.path`.
fn retire_owned(dir: &OwnedDir) -> io::Result<()> {
    let Some(fd) = dir.fd.as_ref() else {
        return Ok(());
    };
    let (dev, ino) = fd_dev_ino(fd.as_raw_fd())?;
    let Some(q) = claim_for_delete(dir, dev, ino)? else {
        return Ok(());
    };
    seam_before_quar_rmdir(&q.path);
    if !quarantine_matches(&q, dev, ino) {
        return Ok(());
    }
    if let Err(e) = clear_dir_fd(fd.as_raw_fd()) {
        restore_matching(&q, dir, dev, ino);
        // `q` is back at `dir.path` when the rename worked, and the holder
        // is empty. A holder that still contains `q` is left in place.
        drop_holder(&q);
        return Err(e);
    }
    if !quarantine_matches(&q, dev, ino) {
        return Ok(());
    }
    if let Err(e) = unlink_at_name(q.parent.as_raw_fd(), &q.name, true) {
        restore_matching(&q, dir, dev, ino);
        drop_holder(&q);
        return Err(e);
    }
    drop_holder(&q);
    Ok(())
}

fn quarantine_matches(q: &Quarantine, dev: u64, ino: u64) -> bool {
    let Ok(name) = name_cstr(&q.name) else {
        return false;
    };
    fstatat_nofollow(q.parent.as_raw_fd(), &name)
        .ok()
        .is_some_and(|st| file_id(&st) == (dev, ino))
}

/// Put the quarantine back at `dir.path` only when it is still `dir`'s
/// inode. A different entry stays at the quarantine name.
fn restore_matching(q: &Quarantine, dir: &OwnedDir, dev: u64, ino: u64) {
    if q.path == dir.path || !quarantine_matches(q, dev, ino) {
        return;
    }
    let _ = rename_exclusive_os(&q.path, &dir.path);
}

fn drop_holder(q: &Quarantine) {
    let Some(holder) = &q.holder else {
        return;
    };
    let Ok(name) = name_cstr(&holder.name) else {
        return;
    };
    let Ok(st) = fstatat_nofollow(holder.parent.as_raw_fd(), &name) else {
        return;
    };
    if file_id(&st) != (holder.dev, holder.ino) {
        return;
    }
    let _ = unlink_at_name(holder.parent.as_raw_fd(), &holder.name, true);
}

/// `Ok(Some(_))` is a name whose device and inode are `dir`'s open
/// directory, either inside a private directory this move created or, when
/// that rename is not available, the original name. `Ok(None)` means the
/// path was not that directory. Nothing was deleted.
fn claim_for_delete(dir: &OwnedDir, dev: u64, ino: u64) -> io::Result<Option<Quarantine>> {
    let Some(parent) = dir.parent.as_ref() else {
        return Ok(None);
    };
    let Some(name) = dir.path.file_name() else {
        return Ok(None);
    };
    let name_c = name_cstr(name)?;
    match fstatat_nofollow(parent.as_raw_fd(), &name_c) {
        Ok(st) if file_id(&st) == (dev, ino) => {}
        Ok(_) => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) => return Err(e),
    }
    let holder_path = next_private(parent_dir(&dir.path), "qdir");
    if let Ok(holder) = mkdir_owned(&holder_path) {
        let qpath = holder.path.join("q");
        seam_vanish_claimed(&dir.path);
        match rename_exclusive_os(&dir.path, &qpath) {
            Ok(()) => {
                if path_id(&qpath) == Some((dev, ino)) {
                    return Ok(Some(held_quarantine(holder, qpath)?));
                }
                // The renamed entry is not our directory. Leave it in the
                // private directory. Do not move it onto `dir.path`.
                return Ok(None);
            }
            Err(e) if exclusive_unavailable(&e) => {
                let _ = unlink_empty_owned(&holder);
            }
            // The name went away after the check above. The holder is still
            // empty. Remove it and report that there is nothing to delete.
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                let _ = unlink_empty_owned(&holder);
                return Ok(None);
            }
            Err(e) => {
                let _ = unlink_empty_owned(&holder);
                return Err(e);
            }
        }
    }
    let parent = dup_fd(parent)?;
    Ok(Some(Quarantine {
        parent,
        name: name.to_os_string(),
        path: dir.path.clone(),
        holder: None,
    }))
}

fn held_quarantine(holder: OwnedDir, qpath: PathBuf) -> io::Result<Quarantine> {
    let name = holder
        .path
        .file_name()
        .unwrap_or(OsStr::new("qdir"))
        .to_os_string();
    let parent = holder
        .fd
        .ok_or_else(|| io::Error::other("missing holder directory descriptor"))?;
    Ok(Quarantine {
        parent,
        name: OsString::from("q"),
        path: qpath,
        holder: holder.parent.map(|parent| Holder {
            parent,
            name,
            dev: holder.dev,
            ino: holder.ino,
        }),
    })
}

fn path_id(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

fn dup_fd(fd: &OwnedFd) -> io::Result<OwnedFd> {
    let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }
}

/// Remove an empty directory this move just created and identified.
fn unlink_empty_owned(dir: &OwnedDir) -> io::Result<()> {
    let (Some(fd), Some(parent), Some(name)) =
        (dir.fd.as_ref(), dir.parent.as_ref(), dir.path.file_name())
    else {
        return Ok(());
    };
    let (dev, ino) = fd_dev_ino(fd.as_raw_fd())?;
    let name_c = name_cstr(name)?;
    let st = fstatat_nofollow(parent.as_raw_fd(), &name_c)?;
    if file_id(&st) != (dev, ino) {
        return Ok(());
    }
    unlink_at_name(parent.as_raw_fd(), name, true)
}

fn seam_vanish_claimed(path: &Path) {
    #[cfg(test)]
    if VANISH_CLAIMED.with(|c| c.replace(false)) {
        if let (Some(name), Ok(parent)) = (path.file_name(), open_dir(parent_dir(path))) {
            let _ = unlink_at_name(parent.as_raw_fd(), name, true);
        }
    }
    #[cfg(not(test))]
    let _ = path;
}

fn seam_before_quar_rmdir(path: &Path) {
    #[cfg(test)]
    if SWAP_BEFORE_QUAR.with(|c| c.replace(false)) {
        let marker = !SWAP_EMPTY.with(|c| c.replace(false));
        swap_in_foreign(path, marker);
    }
    #[cfg(not(test))]
    let _ = path;
}

struct ClearFrame {
    fd: OwnedFd,
    entries: Vec<OsString>,
    name: Option<OsString>,
}

/// Unlink every entry of the directory `root` already refers to. The
/// directory itself stays. Names are unlinked through the directory
/// descriptor, not through a path that another process can exchange.
fn clear_dir_fd(root: RawFd) -> io::Result<()> {
    let dup = unsafe { libc::fcntl(root, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    let root_fd = unsafe { OwnedFd::from_raw_fd(dup) };
    let entries = read_names(root_fd.as_raw_fd())?;
    let mut stack = vec![ClearFrame {
        fd: root_fd,
        entries,
        name: None,
    }];
    loop {
        let Some(top) = stack.last_mut() else {
            return Ok(());
        };
        let Some(name) = top.entries.pop() else {
            let Some(done) = stack.pop() else {
                return Ok(());
            };
            if let Some(name) = done.name {
                if let Some(parent) = stack.last() {
                    let parent_fd = parent.fd.as_raw_fd();
                    drop(done.fd);
                    unlink_at_name(parent_fd, &name, true)?;
                }
            }
            continue;
        };
        let dirfd = top.fd.as_raw_fd();
        let name_c = name_cstr(&name)?;
        let st = fstatat_nofollow(dirfd, &name_c)?;
        if is_type(&st, libc::S_IFDIR) {
            let child = openat_dir(dirfd, &name_c)?;
            chmod_dir_fd(child.as_raw_fd());
            let entries = read_names(child.as_raw_fd())?;
            stack.push(ClearFrame {
                fd: child,
                entries,
                name: Some(name),
            });
        } else {
            unlink_at_name(dirfd, &name, false)?;
        }
    }
}

fn unlink_at_name(dirfd: RawFd, name: &OsStr, dir: bool) -> io::Result<()> {
    let name_c = name_cstr(name)?;
    let flags = if dir { libc::AT_REMOVEDIR } else { 0 };
    if unsafe { libc::unlinkat(dirfd, name_c.as_ptr(), flags) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The partial copy at `stage` could not be removed. Leave it under a
/// private name beside `stage_dir`, never at the reserved destination.
/// A spoiled or failed copy is not published there.
fn leftover_error(stage: &Path, stage_dir: &Path, cause: io::Error, rm: io::Error) -> io::Error {
    let kept = match move_to_private(stage, parent_dir(stage_dir), "keep") {
        Ok(path) => path,
        Err(_) => stage.to_path_buf(),
    };
    io::Error::new(
        cause.kind(),
        PartialKept {
            path: kept,
            cause: cause.to_string(),
            cleanup: rm.to_string(),
        },
    )
}

/// A partial copy that could not be removed, and the path where it remains.
#[derive(Debug)]
struct PartialKept {
    path: PathBuf,
    cause: String,
    cleanup: String,
}

impl std::fmt::Display for PartialKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; the partial copy could not be removed ({}) and was left at '{}'",
            self.cause,
            self.cleanup,
            crate::util::err_path(&self.path),
        )
    }
}

impl std::error::Error for PartialKept {}

fn partial_kept(e: &io::Error) -> Option<&PartialKept> {
    find_payload(e)
}

/// The copy at `dest` is already the public name. The trash record has to
/// stay: removing it would leave an unrecorded payload in `files/`.
#[derive(Debug)]
struct PublishedKept {
    dest: PathBuf,
    detail: String,
}

impl std::fmt::Display for PublishedKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the copy at '{}' was published, but {}; the trash record was kept",
            crate::util::err_path(&self.dest),
            self.detail,
        )
    }
}

impl std::error::Error for PublishedKept {}

fn published_kept(dest: &Path, detail: impl Into<String>) -> io::Error {
    io::Error::other(PublishedKept {
        dest: dest.to_path_buf(),
        detail: detail.into(),
    })
}

fn as_published(e: &io::Error) -> Option<&PublishedKept> {
    find_payload(e)
}

/// The published copy does not account for bytes written through a
/// descriptor that was already open. `kept` is the staged source.
#[derive(Debug)]
struct SourceChanged {
    dest: PathBuf,
    kept: PathBuf,
    err: String,
}

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the copy at '{}' was published, but {} (this check is best-effort \
             and cannot see every write from a descriptor that was already open); \
             the source was kept at '{}'",
            crate::util::err_path(&self.dest),
            self.err,
            crate::util::err_path(&self.kept),
        )
    }
}

impl std::error::Error for SourceChanged {}

fn changed_source(dest: &Path, kept: &Path, err: io::Error) -> io::Error {
    io::Error::other(SourceChanged {
        dest: dest.to_path_buf(),
        kept: kept.to_path_buf(),
        err: err.to_string(),
    })
}

fn source_changed(e: &io::Error) -> Option<&SourceChanged> {
    find_payload(e)
}

/// Paths a failed [`move_by_copy`] or [`relocate`] may have left behind.
/// `published` is a copy that already has its final name. `source` is the
/// original, or the private name it was staged to. `partial` is a copy
/// that could not be removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveRemain {
    pub published: Option<PathBuf>,
    pub source: Option<PathBuf>,
    pub partial: Option<PathBuf>,
}

/// The surviving paths named by `err`, including one wrapped in the
/// restore failure that tried to put the source back.
pub fn move_remain(err: &io::Error) -> MoveRemain {
    let mut out = MoveRemain::default();
    if let Some(published) = as_published(err) {
        out.published = Some(published.dest.clone());
    }
    if let Some(changed) = source_changed(err) {
        out.published = Some(changed.dest.clone());
        out.source = Some(changed.kept.clone());
    }
    if let Some(left) = source_left(err) {
        out.published = Some(left.dest.clone());
        out.source = Some(left.kept.clone());
    }
    if let Some(partial) = partial_kept(err) {
        out.partial = Some(partial.path.clone());
    }
    if let Some(failed) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<RestoreFailed>())
    {
        if out.source.is_none() {
            out.source = Some(failed.kept.clone());
        }
    }
    out
}

/// `payload` is the trash name a record still points at. When it is
/// missing, put the retained body back there. The returned text names
/// every path that still has bytes and is not `payload`.
pub fn salvage(payload: &Path, err: &io::Error) -> String {
    salvage_with(payload, err, None)
}

/// [`salvage`] for a move whose published copy, at `dest`, is the result
/// the caller asked for: that copy stays where it is.
pub fn salvage_keeping(payload: &Path, err: &io::Error, dest: &Path) -> String {
    salvage_with(payload, err, Some(dest))
}

fn salvage_with(payload: &Path, err: &io::Error, keep: Option<&Path>) -> String {
    let remain = move_remain(err);
    let mut notes = Vec::new();
    if crate::util::is_gone(payload) {
        let published = remain
            .published
            .clone()
            .filter(|path| Some(path.as_path()) != keep);
        let from = remain
            .source
            .clone()
            .or(remain.partial.clone())
            .or(published);
        if let Some(from) = from.filter(|path| path != payload) {
            match rename_exclusive(&from, payload) {
                Ok(()) => notes.push(format!(
                    "the payload is back at '{}'",
                    crate::util::err_path(payload)
                )),
                Err(e) => notes.push(format!(
                    "could not put '{}' back at '{}': {e}",
                    crate::util::err_path(&from),
                    crate::util::err_path(payload)
                )),
            }
        }
    }
    for (label, path) in [
        ("published copy", &remain.published),
        ("retained source", &remain.source),
        ("partial copy", &remain.partial),
    ] {
        let Some(path) = path else { continue };
        if path != payload && path.exists() {
            notes.push(format!(
                "the {label} remains at '{}'",
                crate::util::err_path(path)
            ));
        }
    }
    notes.join("; ")
}

/// Rename `src` onto `dest` only when `dest` is absent.
pub fn publish_exclusive(src: &Path, dest: &Path) -> io::Result<()> {
    rename_exclusive(src, dest)
}

/// `err` is from an exclusive rename that found the destination taken.
pub fn replace_refused(err: &io::Error) -> bool {
    name_taken(err)
}

fn record_stays(e: &io::Error) -> bool {
    partial_kept(e).is_some() || as_published(e).is_some() || source_changed(e).is_some()
}

/// Restoring the staged source failed, or its directory could not be
/// synced afterwards. `cause` is the error that made us restore, kept
/// intact so a [`PartialKept`] or [`PublishedKept`] inside it is still
/// visible.
#[derive(Debug)]
struct RestoreFailed {
    cause: io::Error,
    problem: io::Error,
    original: PathBuf,
    kept: PathBuf,
}

impl std::fmt::Display for RestoreFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.kept == self.original {
            write!(
                f,
                "{}; the source is back at '{}', but syncing its directory failed: {}",
                self.cause,
                crate::util::err_path(&self.original),
                self.problem,
            )
        } else {
            write!(
                f,
                "{}; the original could not be restored to '{}' ({}) and remains at '{}'",
                self.cause,
                crate::util::err_path(&self.original),
                self.problem,
                crate::util::err_path(&self.kept),
            )
        }
    }
}

impl std::error::Error for RestoreFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.get_ref().map(|inner| inner as _)
    }
}

fn find_payload<T: std::error::Error + 'static>(err: &io::Error) -> Option<&T> {
    if let Some(found) = err.get_ref().and_then(|inner| inner.downcast_ref::<T>()) {
        return Some(found);
    }
    let wrapped = err.get_ref()?.downcast_ref::<RestoreFailed>()?;
    find_payload(&wrapped.cause)
}

fn restore_staged(src: &Path, stage: &Path, err: io::Error) -> io::Result<()> {
    occupy_for_test(src);
    match rename_exclusive(stage, src) {
        Ok(()) => match sync_after_restore(parent_dir(src)) {
            Ok(()) => Err(err),
            Err(sync_err) => Err(restore_problem(err, sync_err, src, src)),
        },
        Err(re) => Err(restore_problem(err, re, src, stage)),
    }
}

fn restore_problem(
    cause: io::Error,
    problem: io::Error,
    original: &Path,
    kept: &Path,
) -> io::Error {
    io::Error::new(
        cause.kind(),
        RestoreFailed {
            cause,
            problem,
            original: original.to_path_buf(),
            kept: kept.to_path_buf(),
        },
    )
}

fn occupy_for_test(src: &Path) {
    #[cfg(test)]
    if OCCUPY_ORIGINAL.with(|c| c.replace(false)) {
        if let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(src)
        {
            let _ = file.write_all(b"occupied");
        }
    }
    #[cfg(not(test))]
    let _ = src;
}

/// Flush a copied tree after its metadata is in place: each regular file,
/// then each directory from the leaves up. The caller syncs the destination
/// parent after this, and again after publishing the name.
fn sync_tree(root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Ok(());
    }
    if kind.is_file() {
        return sync_copied_file(root);
    }
    if !kind.is_dir() {
        return Ok(());
    }
    let fd = open_dir_nofollow(root)?;
    let entries = read_names(fd.as_raw_fd())?;
    let mut stack = vec![WalkDir {
        fd: Some(fd),
        id: (0, 0),
        entries,
    }];
    let mut lo = 1usize;
    loop {
        let top = stack.len() - 1;
        if let Some(name) = stack[top].entries.pop() {
            sync_child(&mut stack, &mut lo, &name)?;
            continue;
        }
        fsync_dir_fd(walk_fd(&stack[top]))?;
        if top == 0 {
            return Ok(());
        }
        let Some(done) = stack.pop() else {
            return Ok(());
        };
        restore_parent(&mut stack, top - 1, walk_fd(&done), &mut lo)?;
    }
}

fn sync_child(stack: &mut Vec<WalkDir>, lo: &mut usize, name: &OsStr) -> io::Result<()> {
    let name_c = name_cstr(name)?;
    let Some(top) = stack.last() else {
        return Ok(());
    };
    let dirfd = walk_fd(top);
    let st = fstatat_nofollow(dirfd, &name_c)?;
    if is_type(&st, libc::S_IFDIR) {
        let child = openat_dir(dirfd, &name_c)?;
        let entries = read_names(child.as_raw_fd())?;
        stack.push(WalkDir {
            fd: Some(child),
            id: (0, 0),
            entries,
        });
        return trim_walk(stack, lo);
    }
    if is_type(&st, libc::S_IFREG) {
        refuse_file_sync()?;
        let file = open_nofollow(dirfd, &name_c)?;
        file.sync_all()?;
    }
    Ok(())
}

fn sync_copied_file(path: &Path) -> io::Result<()> {
    refuse_file_sync()?;
    let file = fs::File::open(path)?;
    file.sync_all()
}

fn fsync_dir_fd(fd: RawFd) -> io::Result<()> {
    refuse_dir_sync()?;
    if unsafe { libc::fsync(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn refuse_file_sync() -> io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.with(|c| c.get()) == SyncSeam::File {
        FAIL_SYNC.with(|c| c.set(SyncSeam::Off));
        return Err(io::Error::other("test file sync failed"));
    }
    Ok(())
}

fn refuse_dir_sync() -> io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.with(|c| c.get()) == SyncSeam::Dir {
        FAIL_SYNC.with(|c| c.set(SyncSeam::Off));
        return Err(io::Error::other("test directory sync failed"));
    }
    Ok(())
}

/// Size and timestamps of one source inode, taken from the descriptor
/// that stays open until the copy has been published.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

struct Watched {
    file: fs::File,
    stamp: Stamp,
}

enum SourceWatch {
    /// Every regular file is open. The recheck fstats these descriptors.
    Held(Vec<Watched>),
    /// More regular files than the process can hold open. The recheck
    /// reads the tree again instead of fstat'ing a held descriptor.
    Wide,
}

fn watch_budget() -> usize {
    let mut lim = libc::rlimit {
        rlim_cur: 256,
        rlim_max: 256,
    };
    let cur = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
        lim.rlim_cur as usize
    } else {
        256
    };
    cur.saturating_sub(64).clamp(32, 4096)
}

/// Open every regular file under `root` and remember its size and
/// timestamps. A descriptor that was already open is not stopped: this
/// look is best-effort, and a write lease is not taken.
fn arm_files(root: &Path) -> io::Result<SourceWatch> {
    let meta = fs::symlink_metadata(root)?;
    let kind = meta.file_type();
    if kind.is_symlink() || !(kind.is_file() || kind.is_dir()) {
        return Ok(SourceWatch::Held(Vec::new()));
    }
    let mut nodes = Vec::new();
    if kind.is_file() {
        push_watched(&mut nodes, open_read(root)?)?;
        return Ok(SourceWatch::Held(nodes));
    }
    watch_dir(root, &mut nodes)?;
    if nodes.len() > watch_budget() {
        return Ok(SourceWatch::Wide);
    }
    Ok(SourceWatch::Held(nodes))
}

fn watch_dir(root: &Path, nodes: &mut Vec<Watched>) -> io::Result<()> {
    let fd = open_dir_nofollow(root)?;
    let entries = read_names(fd.as_raw_fd())?;
    let mut stack = vec![WalkDir {
        fd: Some(fd),
        id: (0, 0),
        entries,
    }];
    let mut lo = 1usize;
    loop {
        crate::interrupt::check()?;
        if nodes.len() > watch_budget() {
            return Ok(());
        }
        let top = stack.len() - 1;
        if let Some(name) = stack[top].entries.pop() {
            watch_child(&mut stack, &mut lo, &name, nodes)?;
            continue;
        }
        if top == 0 {
            return Ok(());
        }
        let Some(done) = stack.pop() else {
            return Ok(());
        };
        restore_parent(&mut stack, top - 1, walk_fd(&done), &mut lo)?;
    }
}

fn watch_child(
    stack: &mut Vec<WalkDir>,
    lo: &mut usize,
    name: &OsStr,
    nodes: &mut Vec<Watched>,
) -> io::Result<()> {
    let name_c = name_cstr(name)?;
    let Some(top) = stack.last() else {
        return Ok(());
    };
    let dirfd = walk_fd(top);
    let st = fstatat_nofollow(dirfd, &name_c)?;
    if is_type(&st, libc::S_IFDIR) {
        let child = openat_dir(dirfd, &name_c)?;
        let entries = read_names(child.as_raw_fd())?;
        stack.push(WalkDir {
            fd: Some(child),
            id: (0, 0),
            entries,
        });
        return trim_walk(stack, lo);
    }
    if is_type(&st, libc::S_IFREG) {
        push_watched(nodes, open_read_at(dirfd, &name_c)?)?;
    }
    Ok(())
}

fn push_watched(nodes: &mut Vec<Watched>, file: fs::File) -> io::Result<()> {
    let stamp = stamp_of_fd(file.as_raw_fd())?;
    nodes.push(Watched { file, stamp });
    Ok(())
}

fn open_read(path: &Path) -> io::Result<fs::File> {
    let c = path_cstr(path)?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    owned_file(fd)
}

fn open_read_at(dirfd: RawFd, name: &CStr) -> io::Result<fs::File> {
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    owned_file(fd)
}

fn owned_file(fd: RawFd) -> io::Result<fs::File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

fn stamp_of_fd(fd: RawFd) -> io::Result<Stamp> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stamp_from(&st))
}

fn stamp_from(st: &libc::stat) -> Stamp {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    {
        Stamp {
            size: st.st_size as _,
            mtime_sec: st.st_mtime as _,
            mtime_nsec: st.st_mtime_nsec as _,
            ctime_sec: st.st_ctime as _,
            ctime_nsec: st.st_ctime_nsec as _,
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        Stamp {
            size: st.st_size as _,
            mtime_sec: st.st_mtime as _,
            mtime_nsec: 0,
            ctime_sec: st.st_ctime as _,
            ctime_nsec: 0,
        }
    }
}

/// After the copy is public: a write through an already-open descriptor
/// shows up as a new size or timestamp on the descriptor this move held.
/// That look is best-effort. A same-length write in the same timestamp
/// granule, after the last `fstat` and before the source is removed, is
/// not visible, and a descriptor that was already open is not stopped.
fn recheck_source(src: &Path, dest: &Path, watch: &SourceWatch) -> io::Result<()> {
    poke_after_publish();
    stamps_hold(watch)?;
    verify_tree(src, dest)?;
    // Once more, immediately before the caller unlinks. A write in
    // between still lands in the best-effort window.
    stamps_hold(watch)
}

fn stamps_hold(watch: &SourceWatch) -> io::Result<()> {
    let SourceWatch::Held(nodes) = watch else {
        return Ok(());
    };
    for node in nodes {
        let now = stamp_of_fd(node.file.as_raw_fd())?;
        note_fstat_recheck();
        if now != node.stamp {
            return Err(io::Error::other(
                "the source changed after the copy was published",
            ));
        }
    }
    Ok(())
}

fn note_fstat_recheck() {
    #[cfg(test)]
    FSTAT_RECHECKS.with(|c| c.set(c.get().saturating_add(1)));
}

fn poke_after_publish() {
    #[cfg(test)]
    if MUTATE_HELD.with(|c| c.replace(false)) {
        let fd = HELD_FD.with(|c| c.get());
        if fd >= 0 {
            let buf = b"\nheld-write";
            unsafe {
                libc::lseek(fd, 0, libc::SEEK_END);
                let _ = libc::write(fd, buf.as_ptr().cast(), buf.len());
            }
        }
    }
}

/// Why a put will not copy `src` onto the directory `dest_dir`: the two
/// devices, and how many bytes the copy would write.
pub(crate) fn refuse_cross_device(src: &Path, dest_dir: &Path, meta: &fs::Metadata) -> io::Error {
    let bytes = match crate::space::tree_need(src, meta) {
        Ok((n, _)) => format!("{n} bytes ({})", crate::util::format_bytes(n)),
        Err(_) => "an unknown number of bytes".to_string(),
    };
    io::Error::new(
        io::ErrorKind::CrossesDevices,
        format!(
            "refusing to copy {bytes} from {} onto {}; \
             pass --allow-cross-device to copy and then remove the original",
            device_place(src),
            device_place(dest_dir),
        ),
    )
}

/// Where `path` lives: the mount's device, its mount point and the
/// `st_dev` number. Without a mount table, the number alone.
fn device_place(path: &Path) -> String {
    let dev = fs::symlink_metadata(path).ok().map(|m| m.dev());
    let anchor = match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => path.to_path_buf(),
        _ => path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/")),
    };
    let canon = fs::canonicalize(&anchor).unwrap_or(anchor);
    let mounted = read_mount_table()
        .ok()
        .and_then(|table| mount_holding(&table, &canon));
    match (mounted, dev) {
        (Some((src, mp)), Some(d)) => {
            format!("{src} ({}, device {d})", crate::util::err_path(&mp))
        }
        (Some((src, mp)), None) => format!("{src} ({})", crate::util::err_path(&mp)),
        (None, Some(d)) => format!("device {d}"),
        (None, None) => "unknown device".to_string(),
    }
}

/// The mount in `table` that holds `path`: its device field and mount
/// point. The longest mount point wins. `None` when none covers `path`.
fn mount_holding(table: &str, path: &Path) -> Option<(String, PathBuf)> {
    let mut best: Option<(usize, String, PathBuf)> = None;
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(dev), Some(mp)) = (fields.next(), fields.next()) else {
            continue;
        };
        let mp = unescape_mount(mp);
        if mp.as_os_str().is_empty() || !path.starts_with(&mp) {
            continue;
        }
        let n = mp.components().count();
        if best.as_ref().is_none_or(|(bn, _, _)| n > *bn) {
            let dev = unescape_mount(dev).to_string_lossy().into_owned();
            best = Some((n, dev, mp));
        }
    }
    best.map(|(_, dev, mp)| (dev, mp))
}

/// The copy at `dst` matches `src`: the same names, and for each file
/// the same size and the same bytes. Two names of one source file must
/// be two names of one destination file, and two destination names must
/// not join source files that were separate. A symlink is its target,
/// not the file it names. Directories are walked by descriptor, the same
/// way [`copy_dir_iter`] copies a tree past `PATH_MAX`.
fn verify_tree(src: &Path, dst: &Path) -> io::Result<()> {
    crate::interrupt::check()?;
    let sm = fs::symlink_metadata(src)?;
    let dm = fs::symlink_metadata(dst).map_err(|e| missing_copy(src, e))?;
    let st = sm.file_type();
    let dt = dm.file_type();
    if st.is_symlink() {
        if !dt.is_symlink() {
            return Err(copy_mismatch(src, "not a symlink"));
        }
        if fs::read_link(src)? != fs::read_link(dst)? {
            return Err(copy_mismatch(src, "symlink target differs"));
        }
        return Ok(());
    }
    if st.is_dir() {
        if !dt.is_dir() {
            return Err(copy_mismatch(src, "not a directory"));
        }
        return verify_dir(src, dst);
    }
    if st.is_file() {
        if !dt.is_file() {
            return Err(copy_mismatch(src, "not a file"));
        }
        if sm.len() != dm.len() {
            return Err(copy_mismatch(src, "size differs"));
        }
        if !file_bytes_match(src, dst)? {
            return Err(copy_mismatch(src, "contents differ"));
        }
        return Ok(());
    }
    if st != dt {
        return Err(copy_mismatch(src, "file type differs"));
    }
    Ok(())
}

/// One directory on [`verify_dir`]'s heap stack. Both sides stay open
/// together, and frames past [`WALK_FD_BUDGET`] close and reopen through
/// `..`, as the copy does.
struct VerifyFrame {
    src: Option<OwnedFd>,
    dst: Option<OwnedFd>,
    src_id: (u64, u64),
    dst_id: (u64, u64),
    entries: Vec<OsString>,
    /// This directory, for messages. The walk never hands it to a
    /// syscall: a tree past `PATH_MAX` is read by descriptor.
    path: PathBuf,
}

fn verify_dir(src: &Path, dst: &Path) -> io::Result<()> {
    let sfd = open_dir_nofollow(src)?;
    let dfd = open_dir_nofollow(dst)?;
    let entries = same_dir_names(sfd.as_raw_fd(), dfd.as_raw_fd(), src)?;
    let mut stack = vec![VerifyFrame {
        src: Some(sfd),
        dst: Some(dfd),
        src_id: (0, 0),
        dst_id: (0, 0),
        entries,
        path: src.to_path_buf(),
    }];
    let mut lo = 1usize;
    let mut links = LinkClasses::default();
    loop {
        let top = stack.len() - 1;
        let Some(name) = stack[top].entries.pop() else {
            if top == 0 {
                return Ok(());
            }
            finish_verify_frame(&mut stack, &mut lo)?;
            continue;
        };
        crate::interrupt::check()?;
        let child = stack[top].path.join(&name);
        let src_fd = dir_fd(&stack[top].src)?;
        let dst_fd = dir_fd(&stack[top].dst)?;
        verify_entry(
            src_fd, dst_fd, &name, &child, &mut stack, &mut lo, &mut links,
        )?;
    }
}

/// Source (device, inode) paired with the destination (device, inode)
/// that stands for it. A second sighting of either side must agree.
#[derive(Default)]
struct LinkClasses {
    src_to_dst: HashMap<(u64, u64), (u64, u64)>,
    dst_to_src: HashMap<(u64, u64), (u64, u64)>,
}

fn same_hard_link(
    classes: &mut LinkClasses,
    child: &Path,
    src: &libc::stat,
    dst: &libc::stat,
) -> io::Result<()> {
    let s = file_id(src);
    let d = file_id(dst);
    if let Some(prev) = classes.src_to_dst.get(&s) {
        if *prev != d {
            return Err(copy_mismatch(child, "hard link was copied as a new file"));
        }
        return Ok(());
    }
    if let Some(prev) = classes.dst_to_src.get(&d) {
        if *prev != s {
            return Err(copy_mismatch(
                child,
                "hard link joins files that differ in the source",
            ));
        }
        return Ok(());
    }
    classes.src_to_dst.insert(s, d);
    classes.dst_to_src.insert(d, s);
    Ok(())
}

fn finish_verify_frame(stack: &mut Vec<VerifyFrame>, lo: &mut usize) -> io::Result<()> {
    let Some(done) = stack.pop() else {
        return Ok(());
    };
    let Some(parent) = stack.len().checked_sub(1) else {
        return Ok(());
    };
    if stack[parent].src.is_none() || stack[parent].dst.is_none() {
        let src = reopen_parent_dir(dir_fd(&done.src)?, stack[parent].src_id)?;
        let dst = reopen_parent_dir(dir_fd(&done.dst)?, stack[parent].dst_id)?;
        stack[parent].src = Some(src);
        stack[parent].dst = Some(dst);
        *lo = parent;
    }
    *lo = (*lo).min(stack.len());
    Ok(())
}

fn trim_verify(stack: &mut [VerifyFrame], lo: &mut usize) -> io::Result<()> {
    if stack.len() - *lo <= WALK_FD_BUDGET {
        return Ok(());
    }
    let f = &mut stack[*lo];
    if let Some(old) = f.src.take() {
        f.src_id = fd_dev_ino(old.as_raw_fd())?;
    }
    if let Some(old) = f.dst.take() {
        f.dst_id = fd_dev_ino(old.as_raw_fd())?;
    }
    *lo += 1;
    Ok(())
}

fn same_dir_names(src: RawFd, dst: RawFd, dir: &Path) -> io::Result<Vec<OsString>> {
    let mut a = read_names(src)?;
    let mut b = read_names(dst)?;
    a.sort();
    b.sort();
    if a != b {
        return Err(copy_mismatch(dir, "directory entries differ"));
    }
    Ok(a)
}

fn verify_entry(
    src_fd: RawFd,
    dst_fd: RawFd,
    name: &OsStr,
    child: &Path,
    stack: &mut Vec<VerifyFrame>,
    lo: &mut usize,
    links: &mut LinkClasses,
) -> io::Result<()> {
    let name_c = name_cstr(name)?;
    let ss = fstatat_nofollow(src_fd, &name_c)?;
    let ds = fstatat_nofollow(dst_fd, &name_c).map_err(|e| missing_copy(child, e))?;
    let sk = ss.st_mode & libc::S_IFMT;
    let dk = ds.st_mode & libc::S_IFMT;
    if sk != dk {
        return Err(copy_mismatch(child, "file type differs"));
    }
    if sk == libc::S_IFLNK {
        let a = link_target_at(src_fd, &name_c)?;
        let b = link_target_at(dst_fd, &name_c)?;
        if a != b {
            return Err(copy_mismatch(child, "symlink target differs"));
        }
        return Ok(());
    }
    if sk == libc::S_IFDIR {
        let child_src = openat_dir(src_fd, &name_c)?;
        let child_dst = openat_dir(dst_fd, &name_c).map_err(|e| missing_copy(child, e))?;
        let entries = same_dir_names(child_src.as_raw_fd(), child_dst.as_raw_fd(), child)?;
        stack.push(VerifyFrame {
            src: Some(child_src),
            dst: Some(child_dst),
            src_id: (0, 0),
            dst_id: (0, 0),
            entries,
            path: child.to_path_buf(),
        });
        return trim_verify(stack, lo);
    }
    if sk == libc::S_IFREG {
        if ss.st_size != ds.st_size {
            return Err(copy_mismatch(child, "size differs"));
        }
        if !file_bytes_match_at(src_fd, dst_fd, &name_c)? {
            return Err(copy_mismatch(child, "contents differ"));
        }
        same_hard_link(links, child, &ss, &ds)?;
    }
    Ok(())
}

fn missing_copy(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "the copy is missing '{}': {err}; the original was kept",
            crate::util::err_path(path)
        ),
    )
}

fn copy_mismatch(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the copy of '{}' does not match the source ({why}); the original was kept",
            crate::util::err_path(path)
        ),
    )
}

fn link_target_at(dirfd: RawFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 256];
    loop {
        // SAFETY: `name` is NUL-terminated and `buf` is writable for `buf.len()`.
        let n =
            unsafe { libc::readlinkat(dirfd, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        buf.resize(buf.len().saturating_mul(2), 0);
    }
}

/// The bytes of two regular files, read in chunks. False when they differ.
fn file_bytes_match(a: &Path, b: &Path) -> io::Result<bool> {
    let mut fa = fs::File::open(a)?;
    let mut fb = fs::File::open(b)?;
    bytes_match(&mut fa, &mut fb)
}

fn file_bytes_match_at(src_dir: RawFd, dst_dir: RawFd, name: &CStr) -> io::Result<bool> {
    let mut fa = open_nofollow(src_dir, name)?;
    let mut fb = open_nofollow(dst_dir, name)?;
    bytes_match(&mut fa, &mut fb)
}

fn open_nofollow(dirfd: RawFd, name: &CStr) -> io::Result<fs::File> {
    // SAFETY: `name` is NUL-terminated. The descriptor is owned by the File.
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

fn bytes_match(a: &mut fs::File, b: &mut fs::File) -> io::Result<bool> {
    let mut ba = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
    loop {
        crate::interrupt::check()?;
        let na = read_chunk(a, &mut ba)?;
        let nb = read_chunk(b, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn read_chunk(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match io::Read::read(file, &mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

// Set from a unit test so the next `move_by_copy` on this thread
// changes the copy after it is written and before it is checked.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncSeam {
    Off,
    File,
    Dir,
    Publish,
    SrcStage,
    SrcUnlink,
    SrcRestore,
}

#[cfg(test)]
thread_local! {
    static SPOIL_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MUTATE_SRC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MUTATE_DST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SYNC: std::cell::Cell<SyncSeam> = const { std::cell::Cell::new(SyncSeam::Off) };
    static FAIL_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static COLLIDE_STAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static COLLIDE_DEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAP_BEFORE_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAP_AFTER_MKDIR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAP_BEFORE_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAP_BEFORE_QUAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAP_EMPTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWAPPED_AT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static FORCE_EXCLUSIVE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    static UNLINK_FAILS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static REPLACE_LINK_SRC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REPLACE_LINK_DEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REUSE_LINK_SRC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MATCH_LINK_ID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VANISH_CLAIMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static OCCUPY_ORIGINAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MUTATE_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HELD_FD: std::cell::Cell<RawFd> = const { std::cell::Cell::new(-1) };
    static FSTAT_RECHECKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The next sync of the source directory, after its staged copy was
/// removed, fails on this thread.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn fail_next_unlink_sync() {
    FAIL_SYNC.with(|c| c.set(SyncSeam::SrcUnlink));
}

fn spoil_for_test(dest: &Path) {
    #[cfg(test)]
    if SPOIL_COPY.with(|c| c.get()) {
        spoil_one(dest);
    }
    #[cfg(not(test))]
    let _ = dest;
}

/// After the first check of a staged copy: a test may add a file to the
/// staged source, or change the destination, so the second check sees it.
fn poke_after_verify(src: &Path, dst: &Path) {
    #[cfg(test)]
    {
        if MUTATE_SRC.with(|c| c.replace(false)) {
            let _ = add_late_file(src);
        }
        if MUTATE_DST.with(|c| c.replace(false)) {
            spoil_one(dst);
        }
    }
    #[cfg(not(test))]
    let _ = (src, dst);
}

#[cfg(test)]
fn add_late_file(dir: &Path) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join("late-src"))?;
    file.write_all(b"late")
}

fn cleanup_refused() -> bool {
    #[cfg(test)]
    {
        FAIL_CLEANUP.with(|c| c.replace(false))
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[cfg(test)]
fn spoil_one(dest: &Path) {
    let mut stack = vec![dest.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            if let Ok(mut file) = fs::File::options().write(true).open(&path) {
                let _ = file.write_all(b"X");
            }
            return;
        }
        if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(&path) {
                for entry in rd.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}

/// Cross-device fallback, shared by put (EXDEV into trash) and restore
/// ([`relocate`]). It keeps what a rename would have kept, as far as the
/// target file system allows:
///
/// - bytes, holes in sparse files, and a reflink when both sides share a
///   btrfs or XFS file system (a rename across btrfs subvolumes fails with
///   EXDEV, yet a clone works there)
/// - mode, owner (best effort), times and extended attributes, which carry
///   ACLs, file capabilities and macOS Finder data
/// - symlinks as links, named pipes as pipes, and device nodes when the
///   caller may create them
/// - hard links inside the tree, as links to one copy
///
/// A socket can't be copied, so moving one fails and leaves the source in
/// place. A directory gets its mode only after its children, so a
/// read-only tree copies too.
pub fn copy_recursive(src: &Path, dst: &Path, meta: &fs::Metadata) -> io::Result<()> {
    copy_node(src, dst, meta, &mut HashMap::new())
}

/// Copies made so far of files with more than one link, by (device, inode).
/// A path is enough while both names fit in `PATH_MAX`. Past that, the
/// first destination is a directory descriptor and a name, so a later
/// name can be created with `linkat` without building the long path.
enum LinkDest {
    Path(PathBuf),
    At { dir: OwnedFd, name: CString },
}

type LinkMap = HashMap<(u64, u64), LinkDest>;

fn link_at(olddir: RawFd, old: &CStr, newdir: RawFd, new: &CStr) -> io::Result<()> {
    if unsafe { libc::linkat(olddir, old.as_ptr(), newdir, new.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn link_slot_to(slot: &LinkDest, dst: &Path) -> io::Result<()> {
    match slot {
        LinkDest::Path(first) => fs::hard_link(first, dst),
        LinkDest::At { dir, name } => {
            let created = path_cstr(dst)?;
            link_at(dir.as_raw_fd(), name, libc::AT_FDCWD, &created)
        }
    }
}

fn link_slot_at(slot: &LinkDest, dst_dir: RawFd, name: &CStr) -> io::Result<()> {
    match slot {
        LinkDest::Path(first) => {
            let old = path_cstr(first)?;
            link_at(libc::AT_FDCWD, &old, dst_dir, name)
        }
        LinkDest::At { dir, name: old } => link_at(dir.as_raw_fd(), old, dst_dir, name),
    }
}

fn dup_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    let n = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(n) })
    }
}

fn copy_node(src: &Path, dst: &Path, meta: &fs::Metadata, links: &mut LinkMap) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let ftype = meta.file_type();
    if ftype.is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(&target, dst)?;
        let _ = std::os::unix::fs::lchown(dst, Some(meta.uid()), Some(meta.gid()));
        copy_xattrs(src, dst);
        // Symlink mtime: best-effort via utimensat AT_SYMLINK_NOFOLLOW.
        let _ = set_times_nofollow(dst, meta);
        return Ok(());
    }
    if ftype.is_dir() {
        return copy_dir_iter(src, dst, meta, links);
    }
    if ftype.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot copy a socket to another file system",
        ));
    }
    let key = (meta.dev(), meta.ino());
    let linked = meta.nlink() > 1;
    if linked {
        if let Some(first) = links.get(&key) {
            return link_slot_to(first, dst);
        }
    }
    if ftype.is_fifo() || ftype.is_char_device() || ftype.is_block_device() {
        make_node(dst, meta)?;
    } else {
        copy_file_data(src, dst, meta)?;
    }
    finish_meta(src, dst, meta)?;
    set_times(dst, meta)?;
    if linked {
        links.insert(key, LinkDest::Path(dst.to_path_buf()));
    }
    Ok(())
}

/// One directory in [`copy_dir_iter`]'s heap stack.
struct DirCopy {
    src: Option<OwnedFd>,
    dst: Option<OwnedFd>,
    name: OsString,
    src_id: (u64, u64),
    dst_id: (u64, u64),
    entries: Vec<OsString>,
    /// The path of this directory still fits in `PATH_MAX`, so its metadata
    /// can be applied with the same calls a shallow tree uses.
    by_path: bool,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    atime: libc::timespec,
    mtime: libc::timespec,
}

/// Copy the directory `src` onto `dst` without recursion. Children whose
/// paths still fit in `PATH_MAX` use [`copy_node`]; deeper ones are copied
/// by descriptor. At most [`WALK_FD_BUDGET`] directories stay open on each
/// side.
fn copy_dir_iter(
    src: &Path,
    dst: &Path,
    meta: &fs::Metadata,
    links: &mut LinkMap,
) -> io::Result<()> {
    fs::create_dir(dst)?;
    // macOS accepts `/var/...` and then measures `/private/var/...`. The
    // length that has to stay under PATH_MAX is the resolved one.
    let ends = CopyEnds {
        src,
        dst,
        src_len: resolve_existing(src).as_os_str().len(),
        dst_len: resolve_existing(dst).as_os_str().len(),
    };
    let sfd = open_dir_nofollow(src)?;
    let dfd = open_dir_nofollow(dst)?;
    let entries = read_names(sfd.as_raw_fd())?;
    let mut stack = vec![blank_dir(sfd, dfd, entries)];
    let mut lo = 1usize;
    loop {
        let top = stack.len() - 1;
        if let Some(name) = stack[top].entries.pop() {
            crate::interrupt::check()?;
            copy_one_entry(&ends, links, &mut stack, &mut lo, &name)?;
            continue;
        }
        if top == 0 {
            break;
        }
        finish_child_dir(&ends, &mut stack, &mut lo)?;
    }
    finish_meta(src, dst, meta)?;
    set_times(dst, meta)
}

fn blank_dir(src: OwnedFd, dst: OwnedFd, entries: Vec<OsString>) -> DirCopy {
    DirCopy {
        src: Some(src),
        dst: Some(dst),
        name: OsString::new(),
        src_id: (0, 0),
        dst_id: (0, 0),
        entries,
        by_path: true,
        mode: 0,
        uid: 0,
        gid: 0,
        atime: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        mtime: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
    }
}

/// The two roots of a copy, with the lengths the kernel will measure.
struct CopyEnds<'a> {
    src: &'a Path,
    dst: &'a Path,
    src_len: usize,
    dst_len: usize,
}

fn copy_one_entry(
    ends: &CopyEnds<'_>,
    links: &mut LinkMap,
    stack: &mut Vec<DirCopy>,
    lo: &mut usize,
    name: &OsStr,
) -> io::Result<()> {
    let top = stack.len() - 1;
    let name_c = name_cstr(name)?;
    let src_fd = dir_fd(&stack[top].src)?;
    let dst_fd = dir_fd(&stack[top].dst)?;
    let st = fstatat_nofollow(src_fd, &name_c)?;
    if is_type(&st, libc::S_IFSOCK) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot copy a socket to another file system",
        ));
    }
    let by_path = path_fits(ends.src_len, stack, name) && path_fits(ends.dst_len, stack, name);
    if is_type(&st, libc::S_IFDIR) {
        return push_child_dir(ends.dst, stack, lo, (src_fd, dst_fd), name, &st, by_path);
    }
    if by_path {
        let sp = joined(ends.src, stack, name);
        let dp = joined(ends.dst, stack, name);
        let emeta = fs::symlink_metadata(&sp)?;
        return copy_node(&sp, &dp, &emeta, links);
    }
    copy_entry_deep(src_fd, dst_fd, &name_c, &st, links)
}

fn dir_fd(fd: &Option<OwnedFd>) -> io::Result<RawFd> {
    fd.as_ref()
        .map(|f| f.as_raw_fd())
        .ok_or_else(|| io::Error::other("directory descriptor closed"))
}

fn push_child_dir(
    dst_root: &Path,
    stack: &mut Vec<DirCopy>,
    lo: &mut usize,
    fds: (RawFd, RawFd),
    name: &OsStr,
    st: &libc::stat,
    by_path: bool,
) -> io::Result<()> {
    let (src_fd, dst_fd) = fds;
    let name_c = name_cstr(name)?;
    if by_path {
        fs::create_dir(joined(dst_root, stack, name))?;
    } else if unsafe { libc::mkdirat(dst_fd, name_c.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let child_src = openat_dir(src_fd, &name_c)?;
    let child_dst = openat_dir(dst_fd, &name_c)?;
    let entries = read_names(child_src.as_raw_fd())?;
    let (atime, mtime) = stat_times(st);
    stack.push(DirCopy {
        src: Some(child_src),
        dst: Some(child_dst),
        name: name.to_os_string(),
        src_id: (0, 0),
        dst_id: (0, 0),
        entries,
        by_path,
        mode: st.st_mode,
        uid: st.st_uid,
        gid: st.st_gid,
        atime,
        mtime,
    });
    trim_dir_copy(stack, lo)
}

fn trim_dir_copy(stack: &mut [DirCopy], lo: &mut usize) -> io::Result<()> {
    if stack.len() - *lo <= WALK_FD_BUDGET {
        return Ok(());
    }
    let f = &mut stack[*lo];
    if let Some(old) = f.src.take() {
        f.src_id = fd_dev_ino(old.as_raw_fd())?;
    }
    if let Some(old) = f.dst.take() {
        f.dst_id = fd_dev_ino(old.as_raw_fd())?;
    }
    *lo += 1;
    Ok(())
}

fn finish_child_dir(
    ends: &CopyEnds<'_>,
    stack: &mut Vec<DirCopy>,
    lo: &mut usize,
) -> io::Result<()> {
    let Some(done) = stack.pop() else {
        return Ok(());
    };
    let Some(parent) = stack.len().checked_sub(1) else {
        return Ok(());
    };
    if stack[parent].src.is_none() || stack[parent].dst.is_none() {
        let src = reopen_parent_dir(dir_fd(&done.src)?, stack[parent].src_id)?;
        let dst = reopen_parent_dir(dir_fd(&done.dst)?, stack[parent].dst_id)?;
        stack[parent].src = Some(src);
        stack[parent].dst = Some(dst);
        *lo = parent;
    }
    *lo = (*lo).min(stack.len());
    if done.by_path {
        let sp = joined(ends.src, stack, &done.name);
        let dp = joined(ends.dst, stack, &done.name);
        let sm = fs::symlink_metadata(&sp)?;
        finish_meta(&sp, &dp, &sm)?;
        return set_times(&dp, &sm);
    }
    apply_fd_meta(
        dir_fd(&done.src)?,
        dir_fd(&done.dst)?,
        done.mode,
        done.uid,
        done.gid,
        done.atime,
        done.mtime,
    )
}

fn joined(root: &Path, stack: &[DirCopy], name: &OsStr) -> PathBuf {
    let mut p = root.to_path_buf();
    for f in stack.iter().skip(1) {
        p.push(&f.name);
    }
    if !name.is_empty() {
        p.push(name);
    }
    p
}

fn joined_len(root_len: usize, stack: &[DirCopy], name: &OsStr) -> usize {
    let mut n = root_len;
    for f in stack.iter().skip(1) {
        n = n.saturating_add(1).saturating_add(f.name.len());
    }
    if !name.is_empty() {
        n = n.saturating_add(1).saturating_add(name.len());
    }
    n
}

/// Bytes kept free under `PATH_MAX`. The syscall buffer includes a trailing
/// NUL, and a resolved path can still grow after it is measured.
const PATH_HEADROOM: usize = 256;

/// True when a path call can carry `name`. `root_len` is the resolved length.
fn path_fits(root_len: usize, stack: &[DirCopy], name: &OsStr) -> bool {
    joined_len(root_len, stack, name).saturating_add(PATH_HEADROOM) < libc::PATH_MAX as usize
}

fn stat_times(st: &libc::stat) -> (libc::timespec, libc::timespec) {
    // libc 0.2 keeps seconds and nanoseconds as separate fields on Linux and
    // on macOS. It does not expose `st_atimespec` / `st_mtimespec`.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    {
        (
            libc::timespec {
                tv_sec: st.st_atime as _,
                tv_nsec: st.st_atime_nsec as _,
            },
            libc::timespec {
                tv_sec: st.st_mtime as _,
                tv_nsec: st.st_mtime_nsec as _,
            },
        )
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        (
            libc::timespec {
                tv_sec: st.st_atime as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: st.st_mtime as _,
                tv_nsec: 0,
            },
        )
    }
}

fn apply_fd_meta(
    src: RawFd,
    dst: RawFd,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    atime: libc::timespec,
    mtime: libc::timespec,
) -> io::Result<()> {
    unsafe { libc::fchown(dst, uid, gid) };
    copy_xattrs_fd(src, dst);
    if unsafe { libc::fchmod(dst, mode & 0o7777) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let times = [atime, mtime];
    if unsafe { libc::futimens(dst, times.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `mkfifoat`. libc 0.2.186 does not declare that on Android, where
/// `mknodat` with `S_IFIFO` is the same call.
fn fifo_at(dirfd: RawFd, name: &CStr) -> libc::c_int {
    #[cfg(not(target_os = "android"))]
    {
        unsafe { libc::mkfifoat(dirfd, name.as_ptr(), 0o600) }
    }
    #[cfg(target_os = "android")]
    {
        unsafe {
            libc::mknodat(
                dirfd,
                name.as_ptr(),
                libc::S_IFIFO | (0o600 as libc::mode_t),
                0,
            )
        }
    }
}

/// A non-directory whose path does not fit in `PATH_MAX`. A regular file
/// that already has a copy in `links` is a new name for that copy.
fn copy_entry_deep(
    src_dir: RawFd,
    dst_dir: RawFd,
    name: &CStr,
    st: &libc::stat,
    links: &mut LinkMap,
) -> io::Result<()> {
    if is_type(st, libc::S_IFLNK) {
        return copy_symlink_at(src_dir, dst_dir, name, st);
    }
    if is_type(st, libc::S_IFIFO) {
        if fifo_at(dst_dir, name) != 0 {
            return Err(io::Error::last_os_error());
        }
        return finish_node_at(dst_dir, name, st);
    }
    if is_type(st, libc::S_IFCHR) || is_type(st, libc::S_IFBLK) {
        if unsafe { libc::mknodat(dst_dir, name.as_ptr(), st.st_mode, st.st_rdev) } != 0 {
            return Err(io::Error::last_os_error());
        }
        return finish_node_at(dst_dir, name, st);
    }
    copy_regular_at(src_dir, dst_dir, name, st, links)
}

fn copy_regular_at(
    src_dir: RawFd,
    dst_dir: RawFd,
    name: &CStr,
    st: &libc::stat,
    links: &mut LinkMap,
) -> io::Result<()> {
    let key = file_id(st);
    if st.st_nlink > 1 {
        if let Some(slot) = links.get(&key) {
            return link_slot_at(slot, dst_dir, name);
        }
    }
    copy_file_at(src_dir, dst_dir, name, st)?;
    if st.st_nlink > 1 {
        let dir = dup_cloexec(dst_dir)?;
        links.insert(
            key,
            LinkDest::At {
                dir,
                name: name.to_owned(),
            },
        );
    }
    Ok(())
}

fn finish_node_at(dirfd: RawFd, name: &CStr, st: &libc::stat) -> io::Result<()> {
    unsafe { libc::fchownat(dirfd, name.as_ptr(), st.st_uid, st.st_gid, 0) };
    if unsafe { libc::fchmodat(dirfd, name.as_ptr(), st.st_mode & 0o7777, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (atime, mtime) = stat_times(st);
    let times = [atime, mtime];
    if unsafe { libc::utimensat(dirfd, name.as_ptr(), times.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn copy_symlink_at(src_dir: RawFd, dst_dir: RawFd, name: &CStr, st: &libc::stat) -> io::Result<()> {
    let mut buf = vec![0u8; (st.st_size as usize).saturating_add(1).max(64)];
    let target = loop {
        let n =
            unsafe { libc::readlinkat(src_dir, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            break buf;
        }
        buf.resize(buf.len().saturating_mul(2).max(n.saturating_add(1)), 0);
    };
    let target =
        CString::new(target).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if unsafe { libc::symlinkat(target.as_ptr(), dst_dir, name.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        libc::fchownat(
            dst_dir,
            name.as_ptr(),
            st.st_uid,
            st.st_gid,
            libc::AT_SYMLINK_NOFOLLOW,
        );
    }
    let (atime, mtime) = stat_times(st);
    let times = [atime, mtime];
    if unsafe {
        libc::utimensat(
            dst_dir,
            name.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn copy_file_at(src_dir: RawFd, dst_dir: RawFd, name: &CStr, st: &libc::stat) -> io::Result<()> {
    let sfd = unsafe {
        libc::openat(
            src_dir,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if sfd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dfd = unsafe {
        libc::openat(
            dst_dir,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if dfd < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(sfd) };
        return Err(e);
    }
    let mut from = unsafe { fs::File::from_raw_fd(sfd) };
    let mut to = unsafe { fs::File::from_raw_fd(dfd) };
    copy_opened(&mut from, &mut to, st.st_size as u64, st.st_blocks as u64)?;
    unsafe { libc::fchown(to.as_raw_fd(), st.st_uid, st.st_gid) };
    copy_xattrs_fd(from.as_raw_fd(), to.as_raw_fd());
    if unsafe { libc::fchmod(to.as_raw_fd(), st.st_mode & 0o7777) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (atime, mtime) = stat_times(st);
    let times = [atime, mtime];
    if unsafe { libc::futimens(to.as_raw_fd(), times.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Owner, extended attributes and mode, in that order: a chown clears
/// set-id bits, and the mode then trims an ACL mask the way chmod does.
fn finish_meta(src: &Path, dst: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let _ = std::os::unix::fs::lchown(dst, Some(meta.uid()), Some(meta.gid()));
    copy_xattrs(src, dst);
    fs::set_permissions(dst, meta.permissions())
}

/// A named pipe or device node like `meta`. Device nodes need privilege,
/// so an unprivileged move of one fails and leaves the source alone.
fn make_node(dst: &Path, meta: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let c = path_cstr(dst)?;
    let rc = if meta.file_type().is_fifo() {
        unsafe { libc::mkfifo(c.as_ptr(), 0o600) }
    } else {
        unsafe { libc::mknod(c.as_ptr(), meta.mode() as libc::mode_t, meta.rdev() as _) }
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn path_cstr(p: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// The bytes of a regular file. Linux tries a reflink, then copies only
/// the data runs of a sparse file, then falls back to the kernel copy
/// (`copy_file_range` or `sendfile`) that `io::copy` uses. Elsewhere
/// `fs::copy` already clones where it can (macOS `fclonefileat`).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_file_data(src: &Path, dst: &Path, meta: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut from = fs::File::open(src)?;
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    copy_opened(&mut from, &mut to, meta.len(), meta.blocks())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn copy_file_data(src: &Path, dst: &Path, _meta: &fs::Metadata) -> io::Result<()> {
    fs::copy(src, dst).map(crate::interrupt::copied)
}

/// Bytes from `from` into `to`, keeping a reflink or holes on Linux.
fn copy_opened(from: &mut fs::File, to: &mut fs::File, len: u64, blocks: u64) -> io::Result<()> {
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = (len, blocks);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } == 0 {
            crate::interrupt::copied(len);
            return Ok(());
        }
        if blocks.saturating_mul(512) < len {
            if copy_sparse(from, to, len).is_ok() {
                return Ok(());
            }
            // A failed sparse copy may have written part of the file: start
            // over. Only here: truncating on ext4 makes close flush the file.
            to.set_len(0)?;
            // SEEK_DATA moved the read offset; pwrite left the write one at 0.
            io::Seek::rewind(from)?;
        }
    }
    // In chunks, so a Ctrl-C or a watch ends a long copy inside
    // `abortable`, and a progress line moves within one file.
    const CHUNK: u64 = 64 << 20;
    loop {
        crate::interrupt::check()?;
        match io::copy(&mut io::Read::take(&mut *from, CHUNK), to)? {
            0 => return Ok(()),
            n => crate::interrupt::copied(n),
        }
    }
}

/// Copy the data runs SEEK_DATA and SEEK_HOLE report, leave the holes
/// unwritten and set the length, so a mostly empty disk image stays small.
/// The bytes count as they go, so a sparse copy that fails and starts
/// over counts its first part twice; only a progress line reads them.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_sparse(from: &fs::File, to: &fs::File, len: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    let fd_in = from.as_raw_fd();
    let mut buf = vec![0u8; 1 << 20];
    let mut pos: u64 = 0;
    while pos < len {
        crate::interrupt::check()?;
        let data = unsafe { libc::lseek(fd_in, pos as libc::off_t, libc::SEEK_DATA) };
        if data < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENXIO) {
                break; // only a hole is left
            }
            return Err(e);
        }
        let data = data as u64;
        let hole = unsafe { libc::lseek(fd_in, data as libc::off_t, libc::SEEK_HOLE) };
        if hole < 0 {
            return Err(io::Error::last_os_error());
        }
        let hole = (hole as u64).min(len);
        let mut at = data;
        while at < hole {
            let want = ((hole - at) as usize).min(buf.len());
            let n = from.read_at(&mut buf[..want], at)?;
            if n == 0 {
                break; // the file shrank under us
            }
            to.write_all_at(&buf[..n], at)?;
            crate::interrupt::copied(n as u64);
            at += n as u64;
        }
        pos = hole.max(data + 1);
    }
    to.set_len(len)
}

/// Extended attributes, best effort: a target file system without them,
/// or a `security.*` name this user may not set, drops that attribute.
/// On macOS the access control list comes along too.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn copy_xattrs(src: &Path, dst: &Path) {
    let (Ok(s), Ok(d)) = (path_cstr(src), path_cstr(dst)) else {
        return;
    };
    #[cfg(target_os = "macos")]
    mac_acl::copy_path(&s, &d);
    let Some(names) = xattr_list(&s) else { return };
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = std::ffi::CString::new(name) else {
            continue;
        };
        if let Some(value) = xattr_get(&s, &name) {
            xattr_set(&d, &name, &value);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn copy_xattrs(_src: &Path, _dst: &Path) {}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_xattrs_fd(src: RawFd, dst: RawFd) {
    let Some(names) = xattr_buf(|b, n| unsafe { libc::flistxattr(src, b.cast(), n) }) else {
        return;
    };
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = CString::new(name) else {
            continue;
        };
        if let Some(value) = xattr_buf(|b, n| unsafe { libc::fgetxattr(src, name.as_ptr(), b, n) })
        {
            unsafe { libc::fsetxattr(dst, name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
        }
    }
}

/// macOS keeps access control lists apart from extended attributes, so the
/// attribute copy misses them; libSystem's `acl_*_np` calls copy them.
#[cfg(target_os = "macos")]
mod mac_acl {
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::os::fd::RawFd;

    /// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`, the only type macOS uses.
    const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;

    extern "C" {
        fn acl_get_fd_np(fd: c_int, ty: c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, acl: *mut c_void, ty: c_int) -> c_int;
        fn acl_get_link_np(path: *const c_char, ty: c_int) -> *mut c_void;
        fn acl_set_link_np(path: *const c_char, ty: c_int, acl: *mut c_void) -> c_int;
        fn acl_free(obj: *mut c_void) -> c_int;
    }

    /// Best effort: a source without an ACL, or a target that refuses one,
    /// leaves the target as it is.
    pub fn copy_fd(src: RawFd, dst: RawFd) {
        unsafe {
            let acl = acl_get_fd_np(src, ACL_TYPE_EXTENDED);
            if !acl.is_null() {
                acl_set_fd_np(dst, acl, ACL_TYPE_EXTENDED);
                acl_free(acl);
            }
        }
    }

    /// [`copy_fd`] by path, not following a final symlink.
    pub fn copy_path(src: &CStr, dst: &CStr) {
        unsafe {
            let acl = acl_get_link_np(src.as_ptr(), ACL_TYPE_EXTENDED);
            if !acl.is_null() {
                acl_set_link_np(dst.as_ptr(), ACL_TYPE_EXTENDED, acl);
                acl_free(acl);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn copy_xattrs_fd(src: RawFd, dst: RawFd) {
    mac_acl::copy_fd(src, dst);
    let Some(names) = xattr_buf(|b, n| unsafe { libc::flistxattr(src, b.cast(), n, 0) }) else {
        return;
    };
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = CString::new(name) else {
            continue;
        };
        if let Some(value) =
            xattr_buf(|b, n| unsafe { libc::fgetxattr(src, name.as_ptr(), b, n, 0, 0) })
        {
            unsafe {
                libc::fsetxattr(dst, name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0);
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn copy_xattrs_fd(_src: RawFd, _dst: RawFd) {}

/// Call `f` with a growing buffer until the value fits; `f(null, 0)` sizes it.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn xattr_buf(f: impl Fn(*mut libc::c_void, usize) -> isize) -> Option<Vec<u8>> {
    for _ in 0..4 {
        let n = f(std::ptr::null_mut(), 0);
        if n <= 0 {
            return (n == 0).then(Vec::new);
        }
        let mut buf = vec![0u8; n as usize];
        let got = f(buf.as_mut_ptr().cast(), buf.len());
        if got >= 0 {
            buf.truncate(got as usize);
            return Some(buf);
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            return None;
        }
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn xattr_list(p: &std::ffi::CStr) -> Option<Vec<u8>> {
    xattr_buf(|b, n| unsafe { libc::llistxattr(p.as_ptr(), b.cast(), n) })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn xattr_get(p: &std::ffi::CStr, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    xattr_buf(|b, n| unsafe { libc::lgetxattr(p.as_ptr(), name.as_ptr(), b, n) })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn xattr_set(p: &std::ffi::CStr, name: &std::ffi::CStr, v: &[u8]) {
    unsafe { libc::lsetxattr(p.as_ptr(), name.as_ptr(), v.as_ptr().cast(), v.len(), 0) };
}

#[cfg(target_os = "macos")]
fn xattr_list(p: &std::ffi::CStr) -> Option<Vec<u8>> {
    xattr_buf(|b, n| unsafe { libc::listxattr(p.as_ptr(), b.cast(), n, libc::XATTR_NOFOLLOW) })
}

#[cfg(target_os = "macos")]
fn xattr_get(p: &std::ffi::CStr, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    xattr_buf(|b, n| unsafe {
        libc::getxattr(p.as_ptr(), name.as_ptr(), b, n, 0, libc::XATTR_NOFOLLOW)
    })
}

#[cfg(target_os = "macos")]
fn xattr_set(p: &std::ffi::CStr, name: &std::ffi::CStr, v: &[u8]) {
    unsafe {
        libc::setxattr(
            p.as_ptr(),
            name.as_ptr(),
            v.as_ptr().cast(),
            v.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
}

fn set_times(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let modified = meta.modified()?;
    let accessed = meta.accessed().unwrap_or(modified);
    // Opening a pipe for writing would wait for a reader: only regular
    // files go through a file handle.
    if !meta.is_file() {
        return set_times_path(path, accessed, modified, false);
    }
    match fs::OpenOptions::new().write(true).open(path) {
        Ok(f) => {
            let times = fs::FileTimes::new()
                .set_accessed(accessed)
                .set_modified(modified);
            f.set_times(times)
        }
        Err(_) => set_times_path(path, accessed, modified, false),
    }
}

fn set_times_nofollow(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let modified = meta.modified()?;
    let accessed = meta.accessed().unwrap_or(modified);
    set_times_path(path, accessed, modified, true)
}

fn set_times_path(
    path: &Path,
    accessed: std::time::SystemTime,
    modified: std::time::SystemTime,
    nofollow: bool,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::time::UNIX_EPOCH;
    let to_timespec = |t: std::time::SystemTime| -> libc::timespec {
        let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
        libc::timespec {
            // `as _` takes the field's own width: libc deprecates naming
            // `time_t` on musl, where it widens to 64 bits in musl 1.2.
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        }
    };
    let times = [to_timespec(accessed), to_timespec(modified)];
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let flags = if nofollow {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    thread_local! {
        /// Set by a test: link(2) of a record fails with EPERM on this
        /// thread, as on a file system with no hard links.
        pub(super) static NO_HARD_LINKS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Set by a test: run once on this thread after `record_dir_size`
        /// has sized the item and before it takes the trash lock.
        pub(super) static AFTER_WALK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A trash under the temp dir for one put test, fresh.
    fn put_trash(tag: &str) -> (PathBuf, TrashDir) {
        let root = std::env::temp_dir().join(format!("rtrash-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let td = TrashDir {
            root: root.join("Trash"),
            topdir: None,
        };
        td.ensure().unwrap();
        (root, td)
    }

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// `mount:[inode]` of this process, or empty when it cannot be read.
    #[cfg(target_os = "linux")]
    fn mount_namespace_id() -> String {
        fs::read_link("/proc/self/ns/mnt")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Marker on the bind child's argv. An environment variable would have
    /// to be listed in the man page; the word is only a test filter.
    #[cfg(target_os = "linux")]
    const BIND_CHILD: &str = "rtrash_bind_child";

    /// `rtrash_bind_ns=` plus the caller's mount namespace id.
    #[cfg(target_os = "linux")]
    const BIND_NS_PREFIX: &str = "rtrash_bind_ns=";

    /// The caller's mount namespace id when this process is the bind child.
    #[cfg(target_os = "linux")]
    fn bind_child_caller_ns() -> Option<String> {
        let mut child = false;
        let mut ns = String::new();
        for arg in std::env::args().skip(1) {
            if arg == BIND_CHILD {
                child = true;
            } else if let Some(id) = arg.strip_prefix(BIND_NS_PREFIX) {
                ns = id.to_string();
            }
        }
        child.then_some(ns)
    }

    /// Two pins of one directory, reached by different paths, are one
    /// trash. A bind mount keeps the paths distinct after `resolve_parent`
    /// and still shares the device and inode `resolve_dirs` dedups on.
    /// Linux only: `unshare` and `mount --bind` are not on macOS, where
    /// this module still builds.
    ///
    /// The bind runs only in a private mount namespace. The parent always
    /// re-executes under `unshare -rm` and passes `BIND_CHILD` plus its
    /// mount namespace id on the child's argv. The child bind-mounts only
    /// when that id differs and `/` is private. When the namespace cannot
    /// be made, the test skips. The parent requires the child's stdout to
    /// show this test's name with `ok`: a filter that matches nothing
    /// also exits 0.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bind_mounted_trash_is_pinned_once() {
        if let Some(caller_ns) = bind_child_caller_ns() {
            let mine = mount_namespace_id();
            assert!(
                !caller_ns.is_empty() && mine != caller_ns,
                "refusing to bind-mount in the caller's mount namespace \
                 (this {mine}, caller {caller_ns})"
            );
            let private = std::process::Command::new("mount")
                .args(["--make-rprivate", "/"])
                .status()
                .expect("mount --make-rprivate");
            assert!(
                private.success(),
                "a private mount namespace could not be made; refusing to bind"
            );
            bind_mounted_pins_collapse();
            return;
        }
        let exe = std::env::current_exe().expect("test binary");
        let name = "trashdir::tests::a_bind_mounted_trash_is_pinned_once";
        let spawned = std::process::Command::new("unshare")
            .args(["-rm", "--"])
            .arg(&exe)
            .arg(name)
            .arg(BIND_CHILD)
            .arg(format!("{BIND_NS_PREFIX}{}", mount_namespace_id()))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .output();
        let out = match spawned {
            Ok(out) => out,
            Err(e) => {
                eprintln!(
                    "a_bind_mounted_trash_is_pinned_once: a private mount namespace could not be \
                     made ({e}); skipping the bind check"
                );
                return;
            }
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let ok_line = format!("test {name} ... ok");
        if out.status.success() && stdout.contains(&ok_line) {
            return;
        }
        // The harness never started, so `unshare` could not make the namespace.
        // A filter that matches nothing still prints `running 0 tests` and
        // exits 0; that is a failure, not a skip.
        if !stdout.contains("running ") {
            let why = stderr.trim().replace('\n', " ");
            let why = if why.is_empty() {
                format!("status {}", out.status)
            } else {
                why
            };
            eprintln!(
                "a_bind_mounted_trash_is_pinned_once: a private mount namespace could not be \
                 made ({why}); skipping the bind check"
            );
            return;
        }
        panic!("bind child did not run {name} to ok\n{stdout}{stderr}");
    }

    #[cfg(target_os = "linux")]
    fn bind_mounted_pins_collapse() {
        let root = std::env::temp_dir().join(format!("rtrash-bindpin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let real = root.join("real");
        let bind = root.join("bind");
        struct Unmount {
            bind: PathBuf,
            root: PathBuf,
        }
        impl Drop for Unmount {
            fn drop(&mut self) {
                let _ = std::process::Command::new("umount")
                    .arg(&self.bind)
                    .status();
                let _ = fs::remove_dir_all(&self.root);
            }
        }
        let _guard = Unmount {
            bind: bind.clone(),
            root: root.clone(),
        };
        fs::create_dir_all(real.join("Trash/files")).unwrap();
        fs::create_dir_all(real.join("Trash/info")).unwrap();
        fs::create_dir_all(&bind).unwrap();
        let mounted = std::process::Command::new("mount")
            .arg("--bind")
            .arg(&real)
            .arg(&bind)
            .status()
            .expect("mount");
        assert!(mounted.success(), "mount --bind");
        let a = fs::canonicalize(real.join("Trash")).unwrap();
        let b = fs::canonicalize(bind.join("Trash")).unwrap();
        assert_ne!(a, b);
        let id = |p: &Path| {
            use std::os::unix::fs::MetadataExt;
            let m = fs::metadata(p).unwrap();
            (m.dev(), m.ino())
        };
        assert_eq!(id(&a), id(&b));
        assert_eq!(resolve_dirs(&[a.clone(), b.clone()]).len(), 1);
        assert_eq!(resolve_dirs(&[b, a]).len(), 1);
    }

    /// A temporary a crashed put left is not the file the next put writes.
    #[test]
    fn a_leftover_put_temporary_is_not_reused() {
        let (root, td) = put_trash("puttemp");
        let stale = td
            .info()
            .join(format!("{PUT_TEMP_PREFIX}{}.0", std::process::id()));
        fs::write(&stale, b"stale").unwrap();
        let (temp, file) = create_put_temp(&td.info()).unwrap();
        drop(file);
        assert_ne!(temp, stale);
        assert_eq!(fs::read(&stale).unwrap(), b"stale");
        let _ = fs::remove_dir_all(&root);
    }

    /// Only the errors of a file system with no hard links take the
    /// in-place record path. A real I/O error does not.
    #[test]
    fn only_a_missing_hard_link_feature_is_that_error() {
        assert!(hard_links_unsupported(&io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(!hard_links_unsupported(&io::Error::from_raw_os_error(
            libc::EIO
        )));
    }

    /// A line of exactly the cap is a line. One byte more is ignored.
    #[test]
    fn a_directorysizes_line_of_exactly_the_cap_is_kept() {
        let prefix = b"1 2 ";
        let mut line = prefix.to_vec();
        line.resize(SIZE_LINE_MAX, b'a');
        let parsed = directorysizes_parse_line(&line).unwrap();
        assert_eq!(parsed.size, 1);
        assert_eq!(parsed.name.len(), SIZE_LINE_MAX - prefix.len());
        line.push(b'a');
        assert!(directorysizes_parse_line(&line).is_none());
    }

    /// The volume of a real path is the mount that actually holds it.
    /// `/` alone is that volume only when nothing deeper does.
    #[test]
    fn a_real_path_has_a_volume_top() {
        let path = std::env::temp_dir();
        // macOS reaches temp through /var, a symlink to /private/var.
        let path = fs::canonicalize(&path).unwrap_or(path);
        let top = volume_top_of_path(&path).expect("volume");
        assert!(top.is_absolute(), "{top:?}");
        assert!(path.starts_with(&top), "{path:?} {top:?}");
        let expect = expected_volume_top(&path);
        assert_eq!(Some(top.as_path()), expect.as_deref(), "{path:?}");
        if expect.as_ref().is_some_and(|p| p != Path::new("/")) {
            assert_ne!(
                top.as_path(),
                Path::new("/"),
                "{path:?} is under {expect:?}"
            );
        }
        #[cfg(target_os = "linux")]
        if let Some(deeper) = deeper_mount_probe() {
            let got = volume_top_of_path(&deeper);
            let expect = expected_volume_top(&deeper);
            assert_eq!(got.as_deref(), expect.as_deref(), "{deeper:?}");
            assert_ne!(
                got.as_deref(),
                Some(Path::new("/")),
                "{deeper:?} is under {expect:?}"
            );
        }
    }

    /// What [`volume_top_of_path`] should report for `path`, from the
    /// mount table when this build uses it, otherwise from the device walk.
    fn expected_volume_top(path: &Path) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        if crate::platform::volume_trash_discovery() {
            if let Ok(table) = read_mount_table() {
                return top_from_rows(path, &mount_table(&table));
            }
        }
        Some(device_top(path))
    }

    /// Deepest row of `rows` that contains `path`, or `/` when none does.
    /// A pseudo file system there is not a volume.
    #[cfg(target_os = "linux")]
    fn top_from_rows(path: &Path, rows: &[(PathBuf, String)]) -> Option<PathBuf> {
        let mut best: Option<&Path> = None;
        for (mount, _) in rows {
            if !path.starts_with(mount) {
                continue;
            }
            let better = match best {
                None => true,
                Some(have) => {
                    let n = mount.components().count();
                    let h = have.components().count();
                    n > h || (n == h && mount.as_os_str().len() > have.as_os_str().len())
                }
            };
            if better {
                best = Some(mount);
            }
        }
        let top = best.unwrap_or(Path::new("/")).to_path_buf();
        match rows.iter().find(|(mount, _)| *mount == top) {
            Some((_, kind)) if is_pseudo_fs(kind) => None,
            _ => Some(top),
        }
    }

    /// Highest ancestor of `path` on the same device. Independent of the
    /// mount table, which is what the non-Linux walk uses.
    fn device_top(start: &Path) -> PathBuf {
        use std::os::unix::fs::MetadataExt;
        let dev = fs::symlink_metadata(start).unwrap().dev();
        let mut cur = start.to_path_buf();
        while let Some(parent) = cur.parent() {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.dev() == dev => cur = parent.to_path_buf(),
                _ => break,
            }
        }
        cur
    }

    /// A path under a real mount deeper than `/`, when the table has one.
    #[cfg(target_os = "linux")]
    fn deeper_mount_probe() -> Option<PathBuf> {
        if !crate::platform::volume_trash_discovery() {
            return None;
        }
        let table = read_mount_table().ok()?;
        let rows = mount_table(&table);
        let (mount, _) = rows
            .iter()
            .find(|(mount, kind)| mount != Path::new("/") && !is_pseudo_fs(kind))?;
        Some(mount.join("rtrash-volume-top-probe"))
    }

    /// An empty directory this user cannot write is not wholly removable.
    /// The access check is what says so: nothing inside it is blocked.
    #[test]
    fn an_empty_unwritable_directory_cannot_be_removed() {
        let root = std::env::temp_dir().join(format!("rtrash-ro-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let d = root.join("d");
        fs::create_dir_all(&d).unwrap();
        let _restore = crate::file_replace::RestoreWritable::new(&d, &root);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        if crate::file_replace::skip_when_0555_write_succeeds(
            "an_empty_unwritable_directory_cannot_be_removed",
            &d,
        ) {
            return;
        }
        let err = tree_removable(&d, &fs::symlink_metadata(&d).unwrap()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    /// A put writes its record under a temporary name and links it into
    /// place: the trash then has the record alone, with one link, and a
    /// clash takes the next name the same way.
    #[test]
    fn a_put_links_its_whole_record_into_place_and_leaves_no_temporary() {
        let (root, td) = put_trash("putlink");
        fs::write(td.info().join("a.txt.trashinfo"), b"[Trash Info]\n").unwrap();
        for n in ["a.txt", "b.txt"] {
            let item = root.join(n);
            fs::write(&item, n).unwrap();
            let meta = fs::symlink_metadata(&item).unwrap();
            trash_move_locked(&item, &meta, &td, true).unwrap();
        }
        assert_eq!(names(&td.files()), ["a.txt.2", "b.txt"]);
        assert_eq!(
            names(&td.info()),
            ["a.txt.2.trashinfo", "a.txt.trashinfo", "b.txt.trashinfo"]
        );
        for (name, file) in [("a.txt.2", "a.txt"), ("b.txt", "b.txt")] {
            let record = join_info(&td.info(), name);
            assert_eq!(fs::metadata(&record).unwrap().nlink(), 1, "{name}");
            let body = fs::read_to_string(&record).unwrap();
            let path = format!("Path={}\n", root.join(file).display());
            assert!(body.starts_with("[Trash Info]\n"), "{body}");
            assert!(
                body.contains(&path) && body.contains("DeletionDate="),
                "{body}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// Where link(2) fails as on FAT, a put makes its record in place
    /// with O_EXCL, still takes the next name on a clash, and leaves no
    /// temporary either.
    #[test]
    fn a_put_without_hard_links_makes_its_record_in_place() {
        let (root, td) = put_trash("putnolink");
        fs::write(td.info().join("a.txt.trashinfo"), b"[Trash Info]\n").unwrap();
        let item = root.join("a.txt");
        fs::write(&item, b"a").unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        NO_HARD_LINKS.with(|n| n.set(true));
        let name = trash_move_locked(&item, &meta, &td, true);
        NO_HARD_LINKS.with(|n| n.set(false));
        assert_eq!(name.unwrap(), "a.txt.2");
        assert_eq!(names(&td.files()), ["a.txt.2"]);
        assert_eq!(names(&td.info()), ["a.txt.2.trashinfo", "a.txt.trashinfo"]);
        let body = fs::read_to_string(join_info(&td.info(), "a.txt.2")).unwrap();
        assert!(
            body.contains("Path=") && body.contains("DeletionDate="),
            "{body}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_read_only_files_dir_in_an_owned_volume_trash_falls_back() {
        if uid() == 0 {
            return;
        }
        let top = std::env::temp_dir().join(format!("rtrash-rofiles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let td = select_on_volume(&top, uid()).expect("a fresh trash");
        fs::set_permissions(td.files(), fs::Permissions::from_mode(0o500)).unwrap();
        assert!(select_on_volume(&top, uid()).is_none());
        fs::set_permissions(td.files(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(select_on_volume(&top, uid()).is_some());
        let _ = fs::remove_dir_all(&top);
    }

    #[test]
    fn a_volume_top_the_user_cannot_write_falls_back() {
        // Root ignores the mode, so the check means nothing there.
        if uid() == 0 {
            return;
        }
        let top = std::env::temp_dir().join(format!("rtrash-rotop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        fs::set_permissions(&top, fs::Permissions::from_mode(0o500)).unwrap();
        // A fresh partition whose root the user cannot write: no trash
        // there, a warning, and the caller falls back to the home trash.
        assert!(select_on_volume(&top, uid()).is_none());
        fs::set_permissions(&top, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&top);
    }

    #[test]
    fn volume_trash_must_be_the_users_own_real_directory() {
        let top = std::env::temp_dir().join(format!("rtrash-voltop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let me = uid();
        let own = top.join(format!(".Trash-{me}"));
        // Missing: made as `.Trash-$uid`, mode 0700, when there is no
        // shared `.Trash`.
        let td = select_on_volume(&top, me).unwrap();
        assert_eq!(td.root, own);
        assert_eq!(
            fs::metadata(&own).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(td.files().is_dir() && td.info().is_dir());
        assert_eq!(volume_trashes_of(&top, me), std::slice::from_ref(&own));
        // A directory that belongs to someone else: the scan as uid + 1
        // finds the one it makes owned by this user instead.
        assert!(select_on_volume(&top, me + 1).is_none());
        assert!(volume_trashes_of(&top, me + 1).is_empty());
        // A symlink is refused even when it leads to a directory of ours.
        fs::remove_dir_all(&own).unwrap();
        let elsewhere = top.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &own).unwrap();
        assert!(select_on_volume(&top, me).is_none());
        assert!(volume_trashes_of(&top, me).is_empty());
        assert!(!elsewhere.join("files").exists());
        // A sticky shared `.Trash` gets the uid directory inside it.
        fs::remove_file(&own).unwrap();
        let shared = top.join(".Trash");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let td = select_on_volume(&top, me).unwrap();
        assert_eq!(td.root, shared.join(me.to_string()));
        assert_eq!(volume_trashes_of(&top, me), std::slice::from_ref(&td.root));
        // Without the sticky bit the shared one is neither used nor listed.
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(volume_trashes_of(&top, me).is_empty());
        assert_eq!(select_on_volume(&top, me).unwrap().root, own);
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn shared_trash_problem_names_each_failed_check() {
        let root = std::env::temp_dir().join(format!("rtrash-shared-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let plain = root.join("plain");
        fs::create_dir(&plain).unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o777)).unwrap();
        let sticky = root.join("sticky");
        fs::create_dir(&sticky).unwrap();
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).unwrap();
        let file = root.join("file");
        fs::write(&file, b"x").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&sticky, &link).unwrap();
        let check = |p: &Path| shared_trash_problem(&fs::symlink_metadata(p).unwrap());
        assert_eq!(check(&plain), Some("lacks the sticky bit"));
        assert_eq!(check(&sticky), None);
        assert_eq!(check(&file), Some("is not a directory"));
        assert_eq!(check(&link), Some("is a symbolic link"));
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn relocate_same_fs_moves_file() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-relocate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::write(&src, b"payload").unwrap();
        relocate(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"payload");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn infer_topdir_trash_dash_uid() {
        let root = PathBuf::from("/mnt/usb/.Trash-1000");
        assert_eq!(infer_topdir(&root).as_deref(), Some(Path::new("/mnt/usb")));
    }

    #[test]
    fn infer_topdir_shared_trash_uid() {
        let root = PathBuf::from("/mnt/usb/.Trash/1000");
        assert_eq!(infer_topdir(&root).as_deref(), Some(Path::new("/mnt/usb")));
    }

    #[test]
    fn infer_topdir_home_style_is_none() {
        assert!(infer_topdir(Path::new("/home/u/.local/share/Trash")).is_none());
        assert!(infer_topdir(Path::new("/tmp/xdg/Trash")).is_none());
    }

    #[test]
    fn resolve_dirs_pin_sets_topdir_for_volume_layout() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-pin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        // Pins come back resolved (macOS reaches temp_dir through /var).
        let root = fs::canonicalize(&root).unwrap();
        let pin = root.join("vol/.Trash-42");
        fs::create_dir_all(pin.join("files")).unwrap();
        fs::create_dir_all(pin.join("info")).unwrap();
        let dirs = resolve_dirs(std::slice::from_ref(&pin));
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].root, pin);
        assert_eq!(dirs[0].topdir.as_deref(), Some(root.join("vol").as_path()));
        let abs = dirs[0].resolve_original(Path::new("docs/x.txt"));
        assert_eq!(abs, root.join("vol/docs/x.txt"));
        assert!(resolve_original_escape_rejected());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_existing_and_from_root_follow_symlinked_parents() {
        let base = std::env::temp_dir().join(format!(
            "rtrash-resolve-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(base.join("real/vol")).unwrap();
        let real = fs::canonicalize(base.join("real")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // The existing part resolves; the missing tail stays as written.
        assert_eq!(
            resolve_existing(&link.join("vol/new/x")),
            real.join("vol/new/x")
        );

        // A home-style root resolves its parent but keeps its own name.
        let td = TrashDir::from_root(&link.join("xdg/Trash")).unwrap();
        assert_eq!(td.root, real.join("xdg/Trash"));
        assert!(td.topdir.is_none());

        // Volume roots resolve the topdir, so Path= stays topdir-relative.
        for rest in [".Trash-7", ".Trash/7"] {
            let td = TrashDir::from_root(&link.join("vol").join(rest)).unwrap();
            assert_eq!(td.topdir.as_deref(), Some(real.join("vol").as_path()));
            assert_eq!(td.root, real.join("vol").join(rest));
        }
        let _ = fs::remove_dir_all(&base);
    }

    fn resolve_original_escape_rejected() -> bool {
        let td = TrashDir {
            root: PathBuf::from("/mnt/usb/.Trash-1"),
            topdir: Some(PathBuf::from("/mnt/usb")),
        };
        td.resolve_original_checked(Path::new("../../../etc/passwd"))
            .is_err()
    }

    #[test]
    fn a_volume_trash_other_users_can_write_to_is_refused() {
        let top = std::env::temp_dir().join(format!("rtrash-volmode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let me = uid();
        let own = top.join(format!(".Trash-{me}"));
        fs::create_dir_all(own.join("files")).unwrap();
        fs::create_dir_all(own.join("info")).unwrap();
        fs::write(own.join("files/kept"), b"kept").unwrap();
        for mode in [0o777, 0o770, 0o702] {
            fs::set_permissions(&own, fs::Permissions::from_mode(mode)).unwrap();
            let meta = fs::symlink_metadata(&own).unwrap();
            assert_eq!(
                user_trash_problem(&meta, me),
                Some("is writable by other users"),
                "mode {mode:o}"
            );
            // Neither listed nor put into: put falls back past it.
            assert!(volume_trashes_of(&top, me).is_empty(), "mode {mode:o}");
            assert!(select_on_volume(&top, me).is_none(), "mode {mode:o}");
        }
        // Readable by others is fine; only write access lets them plant.
        for mode in [0o700, 0o750, 0o755] {
            fs::set_permissions(&own, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                volume_trashes_of(&top, me),
                std::slice::from_ref(&own),
                "mode {mode:o}"
            );
        }
        assert_eq!(fs::read(own.join("files/kept")).unwrap(), b"kept");
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_volume_trash_another_uid_owns_is_skipped() {
        // A real other owner needs chown: root does it directly, anyone
        // else through passwordless sudo, as on CI.
        let top = std::env::temp_dir().join(format!("rtrash-volowner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let me = uid();
        let theirs = top.join(format!(".Trash-{me}"));
        fs::create_dir(&theirs).unwrap();
        let mut chown = if me == 0 {
            std::process::Command::new("chown")
        } else {
            let mut c = std::process::Command::new("sudo");
            c.arg("-n").arg("chown");
            c
        };
        let owned = chown
            .arg("65534")
            .arg(&theirs)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !owned {
            crate::test_skip::skip(
                "note: chown to uid 65534 unavailable; foreign owner check skipped",
            );
            let _ = fs::remove_dir_all(&top);
            return;
        }
        let meta = fs::symlink_metadata(&theirs).unwrap();
        assert_eq!(meta.uid(), 65534);
        assert_eq!(
            user_trash_problem(&meta, me),
            Some("belongs to another user")
        );
        assert!(volume_trashes_of(&top, me).is_empty());
        assert!(select_on_volume(&top, me).is_none());
        // It refuses before it makes anything inside.
        assert!(!theirs.join("files").exists());
        // Empty, so this user can remove it from its own top directory.
        fs::remove_dir(&theirs).unwrap();
        fs::remove_dir_all(&top).unwrap();
    }

    /// A volume trash takes an absolute Path= only inside its volume, as
    /// trash-cli 0.26.9's restore does; the home trash takes any, and on
    /// the root volume every path is inside.
    #[test]
    fn volume_trash_refuses_an_absolute_path_outside_its_volume() {
        let usb = TrashDir {
            root: PathBuf::from("/mnt/usb/.Trash-1"),
            topdir: Some(PathBuf::from("/mnt/usb")),
        };
        let ok = |td: &TrashDir, p: &str| td.resolve_original_checked(Path::new(p)).ok();
        assert_eq!(
            ok(&usb, "/mnt/usb/a.txt"),
            Some(PathBuf::from("/mnt/usb/a.txt"))
        );
        assert_eq!(
            ok(&usb, "docs/a.txt"),
            Some(PathBuf::from("/mnt/usb/docs/a.txt"))
        );
        for bad in [
            "/home/u/.bashrc",
            "/mnt/usbx/a.txt",
            "/mnt/usb/../etc/passwd",
            "/mnt/usb/a/../../x",
            "/mnt",
        ] {
            assert_eq!(ok(&usb, bad), None, "{bad}");
        }
        // The soft form still shows the record as written.
        assert_eq!(
            usb.resolve_original(Path::new("/home/u/.bashrc")),
            PathBuf::from("/home/u/.bashrc")
        );
        let root = TrashDir {
            root: PathBuf::from("/.Trash-1"),
            topdir: Some(PathBuf::from("/")),
        };
        assert_eq!(ok(&root, "/etc/x"), Some(PathBuf::from("/etc/x")));
        let home = TrashDir {
            root: PathBuf::from("/home/u/.local/share/Trash"),
            topdir: None,
        };
        assert_eq!(
            ok(&home, "/mnt/usb/a.txt"),
            Some(PathBuf::from("/mnt/usb/a.txt"))
        );
    }

    #[test]
    fn longest_mount_prefix_prefers_nested_over_root() {
        // btrfs: / and /home share one st_dev; longest prefix must win.
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/home"),
            PathBuf::from("/mnt/data"),
        ];
        assert_eq!(
            longest_mount_prefix(Path::new("/home/u/file"), &mounts),
            Path::new("/home")
        );
        assert_eq!(
            longest_mount_prefix(Path::new("/mnt/data/x"), &mounts),
            Path::new("/mnt/data")
        );
        assert_eq!(
            longest_mount_prefix(Path::new("/opt/x"), &mounts),
            Path::new("/")
        );
    }

    #[test]
    fn a_file_on_a_skipped_mount_gets_no_volume_trash_around_it() {
        let table = "\
/dev/sda1 / ext4 rw 0 0
tmpfs /run/user/1000 tmpfs rw 0 0
portal /run/user/1000/doc fuse.portal rw 0 0
/dev/sdb1 /mnt/x ext4 rw 0 0
/dev/loop0 /mnt/x squashfs ro 0 0
/dev/loop1 /mnt/y squashfs ro 0 0
/dev/sdc1 /mnt/y ext4 rw 0 0
";
        let top = |p: &str| volume_top_from_table(Path::new(p), table);
        // The portal is another device than the tmpfs around it, so its
        // files go to the home trash, not to /run/user/1000/.Trash-$uid.
        assert_eq!(top("/run/user/1000/doc/abc/f"), None);
        assert_eq!(
            top("/run/user/1000/f"),
            Some(PathBuf::from("/run/user/1000"))
        );
        // The last mount on a point is the one in view.
        assert_eq!(top("/mnt/x/f"), None);
        assert_eq!(top("/mnt/y/f"), Some(PathBuf::from("/mnt/y")));
        assert_eq!(top("/opt/f"), Some(PathBuf::from("/")));
        let listed = mount_points_from_table(table);
        assert!(!listed.iter().any(|m| m == Path::new("/mnt/x")));
        assert!(listed.iter().any(|m| m == Path::new("/mnt/y")));
        assert!(!listed.iter().any(|m| m == Path::new("/run/user/1000/doc")));
    }

    #[test]
    fn discovery_lists_vm_container_and_network_mounts() {
        let listed = [
            "virtiofs",
            "9p",
            "fuse.sshfs",
            "fuse.rclone",
            "overlay",
            "nfs4",
            "cifs",
            "tmpfs",
            "ramfs",
            "zfs",
            "btrfs",
            "xfs",
            "ext4",
            "vfat",
        ];
        let skipped = [
            "proc",
            "sysfs",
            "selinuxfs",
            "nfsd",
            "fuse.lxcfs",
            "fuse.portal",
            "fuse.gvfsd-fuse",
            "squashfs",
            "fuse.snapfuse",
            "cgroup2",
        ];
        let mut table = String::from("/dev/sda1 / ext4 rw 0 0\n");
        for (i, t) in listed.iter().chain(skipped.iter()).enumerate() {
            table.push_str(&format!("src{i} /m/{i} {t} rw 0 0\n"));
        }
        let mps = mount_points_from_table(&table);
        for (i, t) in listed.iter().enumerate() {
            let mp = PathBuf::from(format!("/m/{i}"));
            assert!(mps.contains(&mp), "{t} is listed");
            assert_eq!(
                volume_top_from_table(&mp.join("f"), &table),
                Some(mp),
                "{t} keeps its files in its own trash"
            );
        }
        for (j, t) in skipped.iter().enumerate() {
            let mp = PathBuf::from(format!("/m/{}", listed.len() + j));
            assert!(!mps.contains(&mp), "{t} is skipped");
            assert_eq!(volume_top_from_table(&mp.join("f"), &table), None, "{t}");
        }
    }

    #[test]
    fn mount_points_from_table_includes_root_and_btrfs_subs() {
        let table = "\
/dev/sda1 / btrfs rw 0 0
/dev/sda1 /home btrfs rw,subvol=@home 0 0
/dev/sdb1 /mnt/usb ext4 rw 0 0
proc /proc proc rw 0 0
";
        let mps = mount_points_from_table(table);
        assert!(mps.iter().any(|p| p == Path::new("/")));
        assert!(mps.iter().any(|p| p == Path::new("/home")));
        assert!(mps.iter().any(|p| p == Path::new("/mnt/usb")));
        assert!(!mps.iter().any(|p| p == Path::new("/proc")));
    }

    /// Levels for the deep copy. macOS CI hung past 25 minutes at 20,000,
    /// so that runner stops at 1,000. Elsewhere 4096 is still past
    /// `PATH_MAX` and past the old 2 MiB stack.
    #[cfg(unix)]
    const DEEP_COPY: usize = if cfg!(target_os = "macos") {
        1_000
    } else {
        4_096
    };

    /// A chain of `levels` directories named `d` under `root`, with `leaf`
    /// written at the bottom. Built with `mkdirat`: the path passes `PATH_MAX`.
    #[cfg(unix)]
    fn deep_chain(root: &Path, levels: usize) {
        let c = path_cstr(root).unwrap();
        // SAFETY: descriptor calls on NUL-terminated names; each descriptor
        // is closed once the next one is open.
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            for _ in 0..levels {
                assert_eq!(libc::mkdirat(fd, c"d".as_ptr(), 0o755), 0);
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                assert!(next >= 0, "{}", io::Error::last_os_error());
                libc::close(fd);
                fd = next;
            }
            let f = libc::openat(
                fd,
                c"leaf".as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                0o644,
            );
            assert!(f >= 0, "{}", io::Error::last_os_error());
            assert_eq!(libc::write(f, b"leaf".as_ptr().cast(), 4), 4);
            libc::close(f);
            libc::close(fd);
        }
    }

    /// Read `leaf` at the bottom of a `deep_chain` by descriptor.
    #[cfg(unix)]
    fn read_deep_leaf(root: &Path, levels: usize) -> Vec<u8> {
        let c = path_cstr(root).unwrap();
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0);
            for _ in 0..levels {
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                libc::close(fd);
                fd = next;
                assert!(fd >= 0);
            }
            let f = libc::openat(fd, c"leaf".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            libc::close(fd);
            assert!(f >= 0);
            let mut buf = [0u8; 8];
            let n = libc::read(f, buf.as_mut_ptr().cast(), buf.len());
            libc::close(f);
            assert!(n >= 0);
            buf[..n as usize].to_vec()
        }
    }

    /// `deep_chain`, plus a second name `also` for `leaf`, made with `linkat`.
    #[cfg(unix)]
    fn deep_two_links(root: &Path, levels: usize) {
        deep_chain(root, levels);
        let c = path_cstr(root).unwrap();
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            for _ in 0..levels {
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                libc::close(fd);
                fd = next;
                assert!(fd >= 0, "{}", io::Error::last_os_error());
            }
            let rc = libc::linkat(fd, c"leaf".as_ptr(), fd, c"also".as_ptr(), 0);
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            libc::close(fd);
        }
    }

    /// Device and inode of `leaf` and `also` at the bottom of `deep_two_links`.
    #[cfg(unix)]
    fn deep_two_ids(root: &Path, levels: usize) -> ((u64, u64), (u64, u64), u64) {
        let c = path_cstr(root).unwrap();
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0);
            for _ in 0..levels {
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                libc::close(fd);
                fd = next;
                assert!(fd >= 0);
            }
            let one = fstatat_nofollow(fd, c"leaf").unwrap();
            let two = fstatat_nofollow(fd, c"also").unwrap();
            libc::close(fd);
            (
                (one.st_dev as u64, one.st_ino as u64),
                (two.st_dev as u64, two.st_ino as u64),
                one.st_nlink as u64,
            )
        }
    }

    #[test]
    fn path_copy_stops_short_of_path_max() {
        let limit = libc::PATH_MAX as usize;
        let name = OsStr::new("d");
        assert!(!path_fits(limit - PATH_HEADROOM, &[], name));
        assert!(path_fits(8, &[], name));
    }

    /// A short symlink prefix hides a long directory. Measuring the path as
    /// written would keep using `mkdir` after the resolved path is past the
    /// limit, which is the macOS "File name too long" failure.
    ///
    /// Long names fill the hidden part to a few hundred bytes short of the
    /// limit, so the copy crosses it within some hundred levels. With one
    /// 180-byte name, the chain took about 2000 levels on Linux, each copied
    /// by a path call that walks every level above it: 4 to 8 seconds.
    #[test]
    fn copy_through_a_symlink_prefix_past_the_resolved_limit() {
        let base = std::env::temp_dir().join(format!("rtrash-resolv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let limit = libc::PATH_MAX as usize;
        // Stop when one more name would leave less than 300 bytes of room
        // for `/src` and the first levels copied by path.
        let mut hidden = resolve_existing(&base).join("h");
        while hidden.as_os_str().len() + 201 + 300 < limit {
            hidden.push("L".repeat(200));
        }
        fs::create_dir_all(&hidden).unwrap();
        let short = base.join("s");
        std::os::unix::fs::symlink(&hidden, &short).unwrap();
        let src = short.join("src");
        fs::create_dir(&src).unwrap();
        let literal = src.as_os_str().len();
        let resolved = resolve_existing(&src).as_os_str().len();
        assert!(
            resolved >= literal + 100,
            "resolved {resolved} literal {literal}"
        );
        // Deep enough that the resolved path is past the limit, while the
        // path as written is still under it.
        let depth = (limit - resolved) / 2 + 2;
        let literal_at_depth = literal + depth * 2;
        assert!(
            literal_at_depth < limit,
            "literal {literal_at_depth} is already past PATH_MAX"
        );
        assert!(resolved + depth * 2 >= limit);
        // Some levels go by path and the rest by descriptor, and the
        // chain stays short.
        assert!(resolved + PATH_HEADROOM + 8 < limit, "resolved {resolved}");
        assert!(depth < 400, "depth {depth}");
        deep_chain(&src, depth);
        let meta = fs::symlink_metadata(&src).unwrap();
        let dst = short.join("dst");
        copy_recursive(&src, &dst, &meta).unwrap();
        assert_eq!(read_deep_leaf(&dst, depth), b"leaf");
        remove_any_path(&src).unwrap();
        remove_any_path(&dst).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_and_delete_a_tree_deeper_than_the_stack() {
        // A put across devices checks the tree, copies it, and deletes the
        // original. Recursing on any of those three overflowed the stack,
        // and paths this deep no longer fit in PATH_MAX.
        let root = std::env::temp_dir().join(format!(
            "rtrash-deepcopy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        deep_chain(&src, DEEP_COPY);
        let meta = fs::symlink_metadata(&src).unwrap();
        tree_removable(&src, &meta).unwrap();
        let dst = root.join("dst");
        copy_recursive(&src, &dst, &meta).unwrap();
        assert_eq!(read_deep_leaf(&dst, DEEP_COPY), b"leaf");
        // Cleanup of a partial copy takes the same walk.
        make_tree_writable(&dst);
        remove_any_path(&src).unwrap();
        remove_any_path(&dst).unwrap();
        assert!(!src.exists());
        assert!(!dst.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// A tree deeper than `PATH_MAX`, copied onto another device, is kept.
    /// The copy reaches those names by descriptor. A check that opened
    /// them by path would fail, delete the copy and leave the original.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_deep_copy_across_devices_matches_and_is_kept() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!(
            "rtrash-deepx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let shm = Path::new("/dev/shm");
        let dev = fs::metadata(&root).unwrap().dev();
        if !fs::metadata(shm).is_ok_and(|m| m.dev() != dev) {
            let _ = fs::remove_dir_all(&root);
            crate::test_skip::skip("no second file system here; skipping");
            return;
        }
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let resolved = resolve_existing(&src).as_os_str().len();
        let limit = libc::PATH_MAX as usize;
        // "/d" is two bytes. A few levels past the limit, so a path open
        // of the leaf fails even with the copy's headroom.
        let depth = limit.saturating_sub(resolved) / 2 + 8;
        deep_chain(&src, depth);
        let mut leaf = src.clone();
        for _ in 0..depth {
            leaf.push("d");
        }
        leaf.push("leaf");
        let open_err = fs::File::open(&leaf).unwrap_err();
        assert_eq!(
            open_err.raw_os_error(),
            Some(libc::ENAMETOOLONG),
            "leaf {} bytes opened: {open_err}",
            leaf.as_os_str().len()
        );
        assert_eq!(read_deep_leaf(&src, depth), b"leaf");
        let dest = shm.join(format!("rtrash-deepx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dest);
        assert_ne!(
            fs::metadata(shm).unwrap().dev(),
            fs::metadata(&src).unwrap().dev()
        );
        let meta = fs::symlink_metadata(&src).unwrap();
        move_by_copy(&src, &dest, &meta).unwrap();
        assert!(!src.exists(), "a matching copy removes the source");
        assert_eq!(read_deep_leaf(&dest, depth), b"leaf");
        let _ = fs::remove_dir_all(&dest);
        let _ = fs::remove_dir_all(&root);
    }

    /// Two names of one file, both past `PATH_MAX`, stay one file. The
    /// copy reaches them by descriptor, so the link is made with `linkat`.
    #[cfg(unix)]
    #[test]
    fn a_deep_hard_link_stays_one_file_past_path_max() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!(
            "rtrash-deeplink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let resolved = resolve_existing(&src).as_os_str().len();
        let limit = libc::PATH_MAX as usize;
        let depth = limit.saturating_sub(resolved) / 2 + 8;
        deep_two_links(&src, depth);
        let mut leaf = src.clone();
        for _ in 0..depth {
            leaf.push("d");
        }
        leaf.push("leaf");
        let open_err = fs::File::open(&leaf).unwrap_err();
        assert_eq!(
            open_err.raw_os_error(),
            Some(libc::ENAMETOOLONG),
            "{open_err}"
        );
        let (a, b, nlink) = deep_two_ids(&src, depth);
        assert_eq!(a, b, "the source names are one file");
        assert!(nlink >= 2, "{nlink}");
        let shm = Path::new("/dev/shm");
        let dev = fs::metadata(&root).unwrap().dev();
        let dest_root = if fs::metadata(shm).is_ok_and(|m| m.dev() != dev) {
            shm.to_path_buf()
        } else {
            root.clone()
        };
        let dest = dest_root.join(format!("rtrash-deeplink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dest);
        let meta = fs::symlink_metadata(&src).unwrap();
        move_by_copy(&src, &dest, &meta).unwrap();
        assert!(!src.exists(), "a matching copy removes the source");
        let (da, db, dn) = deep_two_ids(&dest, depth);
        assert_eq!(da, db, "the deep copy kept one inode");
        assert!(dn >= 2, "{dn}");
        let _ = fs::remove_dir_all(&dest);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    #[test]
    fn copy_recursive_keeps_pipes_links_holes_xattrs_and_read_only_dirs() {
        use std::os::unix::fs::FileTypeExt;
        let root = std::env::temp_dir().join(format!("rtrash-copy2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(src.join("ro")).unwrap();
        // A named pipe: fs::copy used to block on it forever.
        let fifo = path_cstr(&src.join("pipe")).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        // Two names for one file, one of them in a subdirectory.
        fs::write(src.join("a"), b"shared").unwrap();
        fs::hard_link(src.join("a"), src.join("ro/b")).unwrap();
        // A sparse file: 8 MiB with 4 KiB of data at the end.
        let sparse = src.join("sparse");
        {
            use std::os::unix::fs::FileExt;
            let f = fs::File::create(&sparse).unwrap();
            f.set_len(8 << 20).unwrap();
            f.write_all_at(&[7u8; 4096], (8 << 20) - 4096).unwrap();
        }
        // A user xattr, when this file system takes one.
        let xname = std::ffi::CString::new("user.rtrash.test").unwrap();
        let src_c = path_cstr(&src.join("a")).unwrap();
        xattr_set(&src_c, &xname, b"v1");
        let has_xattr = xattr_get(&src_c, &xname).as_deref() == Some(&b"v1"[..]);
        // Read-only directory with a child: its mode lands after the child.
        fs::set_permissions(src.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

        let dst = root.join("dst");
        let meta = fs::symlink_metadata(&src).unwrap();
        copy_recursive(&src, &dst, &meta).unwrap();

        assert!(fs::symlink_metadata(dst.join("pipe"))
            .unwrap()
            .file_type()
            .is_fifo());
        assert_eq!(
            fs::symlink_metadata(dst.join("pipe")).unwrap().mode() & 0o777,
            0o644
        );
        let (a, b) = (
            fs::metadata(dst.join("a")).unwrap(),
            fs::metadata(dst.join("ro/b")).unwrap(),
        );
        assert_eq!(a.ino(), b.ino(), "hard links stay one file");
        assert_eq!(a.nlink(), 2);
        assert_eq!(fs::read(dst.join("ro/b")).unwrap(), b"shared");
        assert_eq!(fs::metadata(dst.join("ro")).unwrap().mode() & 0o777, 0o555);
        let (sm, dm) = (
            fs::metadata(&sparse).unwrap(),
            fs::metadata(dst.join("sparse")).unwrap(),
        );
        assert_eq!(dm.len(), 8 << 20);
        assert_eq!(
            fs::read(dst.join("sparse")).unwrap(),
            fs::read(&sparse).unwrap()
        );
        // Elsewhere fs::copy decides; Linux copies data runs itself.
        if cfg!(target_os = "linux") && sm.blocks() * 512 < sm.len() {
            assert!(
                dm.blocks() <= sm.blocks() + 128,
                "holes kept: {} vs {} blocks",
                dm.blocks(),
                sm.blocks()
            );
        }
        if has_xattr {
            let dst_c = path_cstr(&dst.join("a")).unwrap();
            assert_eq!(xattr_get(&dst_c, &xname).as_deref(), Some(&b"v1"[..]));
        }
        fs::set_permissions(src.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dst.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn volume_user_trashes_finds_numeric_uid_dirs_only() {
        let mp = std::env::temp_dir().join(format!("rtrash-vol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&mp);
        for d in [
            ".Trash/1000",
            ".Trash/abc",
            ".Trash-1001",
            ".Trash-x",
            ".Trash-",
            "other",
        ] {
            fs::create_dir_all(mp.join(d)).unwrap();
        }
        assert_eq!(
            volume_user_trashes(&mp),
            [mp.join(".Trash/1000"), mp.join(".Trash-1001")]
        );
        assert!(!owner_name(&mp).is_empty());
        let _ = fs::remove_dir_all(&mp);
    }

    #[test]
    fn tree_removable_stops_at_another_device() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-xdev-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let tree = root.join("t");
        let mnt = tree.join("mnt");
        fs::create_dir_all(&mnt).unwrap();
        let mounted = std::process::Command::new("sudo")
            .args(["-n", "mount", "-t", "tmpfs", "tmpfs"])
            .arg(&mnt)
            .status()
            .is_ok_and(|s| s.success());
        if !mounted {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        struct Umount<'a>(&'a Path);
        impl Drop for Umount<'_> {
            fn drop(&mut self) {
                let _ = std::process::Command::new("sudo")
                    .args(["-n", "umount"])
                    .arg(self.0)
                    .status();
            }
        }
        let _umount = Umount(&mnt);
        fs::write(mnt.join("precious"), b"keep").unwrap();
        let err = tree_removable(&tree, &fs::symlink_metadata(&tree).unwrap()).unwrap_err();
        assert_eq!(fs::read(mnt.join("precious")).unwrap(), b"keep");
        drop(_umount);
        assert!(
            err.to_string().contains("another device"),
            "refused the mount: {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_removable_spots_a_read_only_directory() {
        let root = std::env::temp_dir().join(format!("rtrash-ro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("t/ro")).unwrap();
        fs::write(root.join("t/ro/f"), "x").unwrap();
        let t = root.join("t");
        assert!(tree_removable(&t, &fs::metadata(&t).unwrap()).is_ok());
        fs::set_permissions(root.join("t/ro"), fs::Permissions::from_mode(0o555)).unwrap();
        // Root may write anywhere, so only an ordinary user sees the refusal.
        if unsafe { libc::geteuid() } != 0 {
            let err = tree_removable(&t, &fs::metadata(&t).unwrap()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
        make_tree_writable(&t);
        assert_eq!(
            fs::metadata(root.join("t/ro")).unwrap().mode() & 0o700,
            0o700
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unlink_blocker_reads_the_sticky_bit_and_the_file_flags() {
        let node = |mode: libc::mode_t, uid: libc::uid_t, pinned: bool| Node { mode, uid, pinned };
        let (me, other) = (1000, 2000);
        let plain = node(0o40755, me, false);
        let sticky_mine = node(0o41777, me, false);
        let sticky_theirs = node(0o41777, other, false);
        let theirs = node(0o100644, other, false);
        let mine = node(0o100644, me, false);
        assert_eq!(unlink_blocker(plain, theirs, me), None);
        assert_eq!(unlink_blocker(sticky_mine, theirs, me), None);
        assert_eq!(unlink_blocker(sticky_theirs, mine, me), None);
        assert!(unlink_blocker(sticky_theirs, theirs, me).is_some());
        assert_eq!(
            unlink_blocker(sticky_theirs, theirs, 0),
            None,
            "root passes the sticky bit"
        );
        let flagged = node(0o100644, me, true);
        assert!(
            unlink_blocker(plain, flagged, 0).is_some(),
            "a flag binds root too"
        );
        assert!(unlink_blocker(node(0o40755, me, true), mine, me).is_some());
    }

    #[test]
    fn tree_removable_spots_a_parent_that_does_not_allow_deleting() {
        let root = std::env::temp_dir().join(format!("rtrash-ro-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("p/d")).unwrap();
        fs::write(root.join("p/d/f"), "x").unwrap();
        fs::write(root.join("p/x"), "x").unwrap();
        let (d, x) = (root.join("p/d"), root.join("p/x"));
        assert!(tree_removable(&d, &fs::symlink_metadata(&d).unwrap()).is_ok());
        assert!(tree_removable(&x, &fs::symlink_metadata(&x).unwrap()).is_ok());
        fs::set_permissions(root.join("p"), fs::Permissions::from_mode(0o555)).unwrap();
        // Root may write anywhere, so only an ordinary user sees the refusal.
        if unsafe { libc::geteuid() } != 0 {
            for item in [&d, &x] {
                let err = tree_removable(item, &fs::symlink_metadata(item).unwrap()).unwrap_err();
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied,
                    "{}",
                    item.display()
                );
            }
        }
        fs::set_permissions(root.join("p"), fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    fn move_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rtrash-mbc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/a"), b"first").unwrap();
        fs::write(root.join("src/sub/b"), b"second").unwrap();
        root
    }

    /// A copy that fails partway takes back what it made, and the source
    /// stays whole; a path already at the destination is never touched.
    #[test]
    fn a_move_by_copy_that_fails_takes_back_its_partial_copy() {
        let root = move_root("partial");
        let (src, dest) = (root.join("src"), root.join("dest"));
        let _l = std::os::unix::net::UnixListener::bind(src.join("sub/s")).unwrap();
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(source_left(&err).is_none(), "{err}");
        assert!(dest.symlink_metadata().is_err(), "the partial copy went");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second");

        fs::write(&dest, b"theirs").unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"theirs");
        assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
    }

    /// trash-cli #429: once the copy is whole, a removal of the source
    /// that fails partway keeps the copy, and the error says so.
    #[test]
    fn a_move_by_copy_keeps_a_whole_copy_when_the_source_cannot_all_go() {
        let root = move_root("left");
        let (src, dest) = (root.join("src"), root.join("dest"));
        let stuck = OsStr::new("stuck-in-a-move-by-copy");
        fs::write(src.join("sub").join(stuck), b"third").unwrap();
        crate::fastdelete::refuse_in_tests(stuck);
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        let left = source_left(&err).expect("the copy is whole");
        assert_eq!(left.dest, dest);
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(dest.join("sub/b")).unwrap(), b"second");
        assert_eq!(fs::read(dest.join("sub").join(stuck)).unwrap(), b"third");
        assert!(
            left.kept.join("sub").join(stuck).exists(),
            "the refused entry stays at the staged source ({err})"
        );
        assert!(!src.exists(), "the path asked for was renamed aside");
        let _ = fs::remove_dir_all(&root);
    }

    /// A copy that does not match is not a move: the copy goes and the
    /// source stays, including every file the spoiler did not touch.
    #[test]
    fn a_spoiled_copy_is_removed_and_the_source_stays() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SPOIL_COPY.with(|c| c.set(false));
            }
        }
        let _reset = Reset;
        let root = move_root("spoil");
        let (src, dest) = (root.join("src"), root.join("dest"));
        SPOIL_COPY.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(source_left(&err).is_none(), "{err}");
        assert!(err.to_string().contains("does not match"), "{err}");
        assert!(dest.symlink_metadata().is_err(), "the bad copy went");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
    }

    struct ClearSeams;
    impl Drop for ClearSeams {
        fn drop(&mut self) {
            SPOIL_COPY.with(|c| c.set(false));
            MUTATE_SRC.with(|c| c.set(false));
            MUTATE_DST.with(|c| c.set(false));
            FAIL_SYNC.with(|c| c.set(SyncSeam::Off));
            FAIL_CLEANUP.with(|c| c.set(false));
            COLLIDE_STAGE.with(|c| c.set(false));
            COLLIDE_DEST.with(|c| c.set(false));
            SWAP_BEFORE_OPEN.with(|c| c.set(false));
            SWAP_AFTER_MKDIR.with(|c| c.set(false));
            SWAP_BEFORE_REMOVE.with(|c| c.set(false));
            SWAP_BEFORE_QUAR.with(|c| c.set(false));
            SWAP_EMPTY.with(|c| c.set(false));
            SWAPPED_AT.with(|c| *c.borrow_mut() = None);
            FORCE_EXCLUSIVE.with(|c| c.set(0));
            UNLINK_FAILS.with(|c| c.set(0));
            REPLACE_LINK_SRC.with(|c| c.set(false));
            REPLACE_LINK_DEST.with(|c| c.set(false));
            REUSE_LINK_SRC.with(|c| c.set(false));
            MATCH_LINK_ID.with(|c| c.set(false));
            VANISH_CLAIMED.with(|c| c.set(false));
            OCCUPY_ORIGINAL.with(|c| c.set(false));
            MUTATE_HELD.with(|c| c.set(false));
            HELD_FD.with(|c| c.set(-1));
            FSTAT_RECHECKS.with(|c| c.set(0));
        }
    }

    /// A file added after the source directory was checked is still there
    /// afterwards, and the destination was not published.
    #[test]
    fn a_file_added_after_the_source_scan_is_not_unlinked() {
        let _seams = ClearSeams;
        let root = move_root("late-src");
        let (src, dest) = (root.join("src"), root.join("dest"));
        MUTATE_SRC.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(
            err.to_string().contains("directory entries differ"),
            "{err}"
        );
        assert!(source_left(&err).is_none(), "{err}");
        assert!(partial_kept(&err).is_none(), "{err}");
        assert!(
            dest.symlink_metadata().is_err(),
            "the destination was not published"
        );
        assert_eq!(fs::read(src.join("late-src")).unwrap(), b"late");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
    }

    /// A destination changed after it was checked is not published, and
    /// the source bytes stay where they were.
    #[test]
    fn a_destination_changed_after_verification_is_not_published() {
        let _seams = ClearSeams;
        let root = move_root("late-dst");
        let (src, dest) = (root.join("src"), root.join("dest"));
        MUTATE_DST.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(err.to_string().contains("contents differ"), "{err}");
        assert!(dest.symlink_metadata().is_err(), "{err}");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
    }

    /// A file sync failure and a directory sync failure both stop before
    /// the staged source is removed.
    #[test]
    fn a_sync_failure_does_not_remove_the_source() {
        let _seams = ClearSeams;
        for (seam, needle) in [
            (SyncSeam::File, "test file sync failed"),
            (SyncSeam::Dir, "test directory sync failed"),
        ] {
            let root = move_root(needle);
            let (src, dest) = (root.join("src"), root.join("dest"));
            FAIL_SYNC.with(|c| c.set(seam));
            let meta = fs::symlink_metadata(&src).unwrap();
            let err = move_by_copy(&src, &dest, &meta).unwrap_err();
            assert!(err.to_string().contains(needle), "{err}");
            assert!(source_left(&err).is_none(), "{err}");
            assert!(dest.symlink_metadata().is_err(), "{err}");
            assert_eq!(fs::read(src.join("a")).unwrap(), b"first", "{needle}");
            assert_eq!(fs::read(src.join("sub/b")).unwrap(), b"second", "{needle}");
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// A descriptor opened before the move writes after the copy is
    /// published. The staged source stays at the path the error names,
    /// the published bytes are the ones that were checked, and the trash
    /// keeps the record.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_after_publish_keeps_the_staged_source() {
        let _seams = ClearSeams;
        let Some((root, td)) = shm_trash("held") else {
            return;
        };
        let src = root.join("src");
        fs::write(&src, b"before").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&src).unwrap();
        HELD_FD.with(|c| c.set(file.as_raw_fd()));
        MUTATE_HELD.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
        HELD_FD.with(|c| c.set(-1));
        drop(file);
        let changed = match source_changed(&err) {
            Some(changed) => changed,
            None => panic!("{err}"),
        };
        assert!(changed.kept.exists(), "{err}");
        assert_eq!(fs::read(&changed.kept).unwrap(), b"before\nheld-write");
        let payload = fs::read_dir(td.files()).unwrap().next().unwrap().unwrap();
        assert_eq!(fs::read(payload.path()).unwrap(), b"before");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{err}");
        assert!(!src.exists(), "{err}");
        assert!(err.to_string().contains("best-effort"), "{err}");
        assert!(FSTAT_RECHECKS.with(|c| c.get()) >= 1, "{err}");
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    /// The directory sync after the public rename fails. The payload and
    /// its record both stay, and the original is back where it was.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_publish_sync_failure_keeps_the_record() {
        let _seams = ClearSeams;
        let Some((root, td)) = shm_trash("pubsync") else {
            return;
        };
        let src = root.join("src");
        fs::write(&src, b"before").unwrap();
        FAIL_SYNC.with(|c| c.set(SyncSeam::Publish));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
        let kept = match as_published(&err) {
            Some(kept) => kept,
            None => panic!("{err}"),
        };
        assert!(
            err.to_string().contains("test publish sync failed"),
            "{err}"
        );
        assert!(err.to_string().contains("trash record was kept"), "{err}");
        assert_eq!(fs::read(&src).unwrap(), b"before");
        assert_eq!(fs::read(&kept.dest).unwrap(), b"before");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{err}");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 1, "{err}");
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_exclusive_rename_does_not_replace() {
        let root = std::env::temp_dir().join(format!("rtrash-excl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("src"), b"new").unwrap();
        fs::write(root.join("dest"), b"keep").unwrap();
        let err = rename_exclusive(&root.join("src"), &root.join("dest")).unwrap_err();
        assert!(name_taken(&err), "{err}");
        assert_eq!(fs::read(root.join("dest")).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("src")).unwrap(), b"new");
        fs::create_dir(root.join("sdir")).unwrap();
        fs::write(root.join("sdir/a"), b"a").unwrap();
        fs::create_dir(root.join("ddir")).unwrap();
        fs::write(root.join("ddir/b"), b"b").unwrap();
        let err = rename_exclusive(&root.join("sdir"), &root.join("ddir")).unwrap_err();
        assert!(name_taken(&err), "{err}");
        assert_eq!(fs::read(root.join("ddir/b")).unwrap(), b"b");
        assert_eq!(fs::read(root.join("sdir/a")).unwrap(), b"a");
        let _ = fs::remove_dir_all(&root);
    }

    /// Where `renameat2` / `renamex_np` is missing, a file is published by
    /// a hard link and a directory is refused. An existing destination is
    /// not replaced.
    #[test]
    fn the_rename_fallback_links_a_file_and_refuses_a_directory() {
        let root = std::env::temp_dir().join(format!("rtrash-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (src, dest) = (root.join("src"), root.join("dest"));
        fs::write(&src, b"new").unwrap();
        fs::write(&dest, b"keep").unwrap();
        let err =
            rename_exclusive_fallback(&src, &dest, io::Error::from_raw_os_error(libc::ENOSYS))
                .unwrap_err();
        assert!(name_taken(&err), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
        assert_eq!(fs::read(&src).unwrap(), b"new");
        fs::remove_file(&dest).unwrap();
        rename_exclusive_fallback(&src, &dest, io::Error::from_raw_os_error(libc::ENOSYS)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert!(
            src.symlink_metadata().is_err(),
            "the source name was unlinked"
        );
        fs::write(&src, b"new").unwrap();
        std::os::unix::fs::symlink("target-name", root.join("link")).unwrap();
        let link_dest = root.join("link-out");
        rename_exclusive_fallback(
            &root.join("link"),
            &link_dest,
            io::Error::from_raw_os_error(libc::EINVAL),
        )
        .unwrap();
        assert_eq!(fs::read_link(&link_dest).unwrap(), Path::new("target-name"));
        assert!(root.join("link").symlink_metadata().is_err());
        fs::create_dir(root.join("sdir")).unwrap();
        fs::write(root.join("sdir/a"), b"a").unwrap();
        fs::create_dir(root.join("ddir")).unwrap();
        fs::write(root.join("ddir/b"), b"b").unwrap();
        let err = rename_exclusive_fallback(
            &root.join("sdir"),
            &root.join("ddir"),
            io::Error::from_raw_os_error(libc::ENOSYS),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
        assert!(err.to_string().contains("directory"), "{err}");
        assert_eq!(fs::read(root.join("ddir/b")).unwrap(), b"b");
        assert_eq!(fs::read(root.join("sdir/a")).unwrap(), b"a");
        let _ = fs::remove_dir_all(&root);
    }

    /// An ordinary same-device put of a file or a symbolic link still
    /// publishes when the exclusive rename returns `ENOSYS` or `EINVAL`.
    /// A directory is refused and its record is not left behind.
    #[test]
    fn an_ordinary_put_links_when_exclusive_rename_is_unavailable() {
        let _seams = ClearSeams;
        for code in [libc::ENOSYS, libc::EINVAL] {
            let (root, td) = put_trash(&format!("nolink-{code}"));
            FORCE_EXCLUSIVE.with(|c| c.set(code));
            let item = root.join("note");
            fs::write(&item, b"body").unwrap();
            let meta = fs::symlink_metadata(&item).unwrap();
            let name = trash_move_locked(&item, &meta, &td, false).unwrap();
            assert!(item.symlink_metadata().is_err(), "{code}");
            assert_eq!(fs::read(td.files().join(&name)).unwrap(), b"body");
            assert!(td.info().join(format!("{name}.trashinfo")).is_file());
            std::os::unix::fs::symlink("elsewhere", root.join("link")).unwrap();
            let link = root.join("link");
            let meta = fs::symlink_metadata(&link).unwrap();
            let linked = trash_move_locked(&link, &meta, &td, false).unwrap();
            assert!(link.symlink_metadata().is_err(), "{code}");
            assert_eq!(
                fs::read_link(td.files().join(&linked)).unwrap(),
                Path::new("elsewhere")
            );
            fs::create_dir(root.join("dir")).unwrap();
            fs::write(root.join("dir/a"), b"a").unwrap();
            let dir = root.join("dir");
            let meta = fs::symlink_metadata(&dir).unwrap();
            let err = trash_move_locked(&dir, &meta, &td, false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
            assert!(err.to_string().contains("directory"), "{err}");
            assert_eq!(fs::read(dir.join("a")).unwrap(), b"a");
            assert!(
                fs::read_dir(td.info())
                    .unwrap()
                    .flatten()
                    .all(|e| !e.file_name().to_string_lossy().starts_with("dir")),
                "a refused directory left a record"
            );
            FORCE_EXCLUSIVE.with(|c| c.set(0));
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// The new link could not be removed after the source unlink failed.
    /// The payload stays in the trash and so does its record.
    #[test]
    fn a_link_that_cannot_be_rolled_back_keeps_the_record() {
        let _seams = ClearSeams;
        let (root, td) = put_trash("norollback");
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        UNLINK_FAILS.with(|c| c.set(2));
        let item = root.join("note");
        fs::write(&item, b"body").unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        assert!(as_published(&err).is_some(), "{err}");
        assert!(err.to_string().contains("trash record was kept"), "{err}");
        assert!(err.to_string().contains("extra hard link"), "{err}");
        assert_eq!(fs::read(&item).unwrap(), b"body");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 1, "{err}");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The same for a symbolic link: the source that stays is a second
    /// link to the same target, not a hard link of the published one.
    #[test]
    fn a_symlink_that_cannot_be_rolled_back_says_it_is_a_second_link() {
        let _seams = ClearSeams;
        let (root, td) = put_trash("norollback-link");
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        UNLINK_FAILS.with(|c| c.set(2));
        let item = root.join("link");
        std::os::unix::fs::symlink("elsewhere", &item).unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        let msg = err.to_string();
        assert!(as_published(&err).is_some(), "{msg}");
        assert!(msg.contains("trash record was kept"), "{msg}");
        assert!(!msg.contains("hard link"), "{msg}");
        assert!(
            msg.contains("is a second symbolic link to 'elsewhere'"),
            "{msg}"
        );
        assert_eq!(fs::read_link(&item).unwrap(), Path::new("elsewhere"));
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 1, "{msg}");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{msg}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The first private name is taken. The move tries another and leaves
    /// the taken name's bytes where they were.
    #[test]
    fn staging_retries_when_the_private_name_is_taken() {
        let _seams = ClearSeams;
        let root = move_root("collide");
        let (src, dest) = (root.join("src"), root.join("dest"));
        COLLIDE_STAGE.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        move_by_copy(&src, &dest, &meta).unwrap();
        let kept = fs::read_dir(&root).unwrap().flatten().find(|entry| {
            fs::read(entry.path().join("marker")).ok().as_deref() == Some(b"collider".as_slice())
        });
        assert!(kept.is_some(), "the colliding staging name was replaced");
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"first");
        assert!(!src.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// The first destination staging name is taken before `mkdir`. The
    /// move uses another directory and leaves the taken one in place.
    #[test]
    fn a_destination_collision_is_left_in_place() {
        let _seams = ClearSeams;
        let root = move_root("dest-collide");
        let (src, dest) = (root.join("src"), root.join("dest"));
        COLLIDE_DEST.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        move_by_copy(&src, &dest, &meta).unwrap();
        let kept = fs::read_dir(&root).unwrap().flatten().find(|entry| {
            fs::read(entry.path().join("marker")).ok().as_deref()
                == Some(b"dest-collider".as_slice())
        });
        assert!(kept.is_some(), "the destination staging name was removed");
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"first");
        assert!(!src.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Cleanup of a staging directory refuses a path whose inode is not
    /// the one this move created.
    #[test]
    fn cleanup_leaves_a_directory_it_did_not_create() {
        let root = std::env::temp_dir().join(format!("rtrash-notours-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let foreign = root.join("foreign");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("marker"), b"keep").unwrap();
        let claimed = OwnedDir {
            path: foreign.clone(),
            fd: None,
            parent: None,
            dev: 0,
            ino: 0,
        };
        take_back_owned(&claimed).unwrap();
        assert_eq!(fs::read(foreign.join("marker")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&root);
    }

    /// A directory swapped in after `mkdir` and before the first stat is
    /// not adopted, and a later cleanup does not delete its marker.
    #[test]
    fn a_directory_swapped_in_after_mkdir_is_not_removed() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-swap-mkdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        SWAP_AFTER_MKDIR.with(|c| c.set(true));
        let owned = mkdir_owned(&path);
        if let Ok(owned) = owned {
            let _ = take_back_owned(&owned);
        }
        assert_eq!(fs::read(path.join("marker")).unwrap(), b"foreign");
        let _ = fs::remove_dir_all(&root);
    }

    /// An empty mode-0700 directory swapped in after the marker is written
    /// and before the path is confirmed is not adopted, so a later drop
    /// does not delete it.
    #[test]
    fn an_empty_directory_swapped_in_after_mkdir_is_not_adopted() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-swap-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        SWAP_EMPTY.with(|c| c.set(true));
        SWAP_AFTER_MKDIR.with(|c| c.set(true));
        let owned = mkdir_owned(&path);
        let adopted = owned.is_ok();
        if let Ok(owned) = owned {
            drop_empty_stage(&owned);
        }
        assert!(
            !adopted,
            "an empty directory swapped in after mkdir was adopted"
        );
        assert!(
            path.is_dir(),
            "the empty directory swapped in after mkdir was deleted"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A non-empty directory swapped in between `mkdirat` and the first
    /// open is not marked and not adopted, so cleanup does not delete the
    /// file that was already in it.
    #[test]
    fn a_nonempty_directory_swapped_before_open_is_not_marked() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-swap-open-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        SWAP_BEFORE_OPEN.with(|c| c.set(true));
        let owned = mkdir_owned(&path);
        let adopted = owned.is_ok();
        if let Ok(owned) = owned {
            let _ = take_back_owned(&owned);
        }
        assert!(
            !adopted,
            "a non-empty directory swapped before open was adopted"
        );
        assert_eq!(fs::read(path.join("marker")).unwrap(), b"foreign");
        assert!(
            path.join(ID_MARKER).symlink_metadata().is_err(),
            "the foreign directory was marked"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The directory disappeared after it was checked and before it was
    /// quarantined. The empty holder is removed and the caller is told
    /// there was nothing to delete.
    #[test]
    fn a_vanished_directory_does_not_leave_its_quarantine_holder() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-vanish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        let owned = mkdir_owned(&path).unwrap();
        VANISH_CLAIMED.with(|c| c.set(true));
        let result = take_back_owned(&owned);
        let leaked = fs::read_dir(&root).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rtrash-qdir-")
        });
        assert!(!leaked, "the quarantine holder was left behind");
        result.unwrap();
        assert!(path.symlink_metadata().is_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// Replacing the quarantine name after it was checked does not delete
    /// that replacement, and does not move it onto the staging path.
    #[test]
    fn a_quarantine_replaced_before_removal_is_left_in_place() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-quar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        let owned = mkdir_owned(&path).unwrap();
        fs::write(path.join("copy"), b"ours").unwrap();
        SWAP_EMPTY.with(|c| c.set(true));
        SWAP_BEFORE_QUAR.with(|c| c.set(true));
        take_back_owned(&owned).unwrap();
        let swapped = SWAPPED_AT
            .with(|c| c.borrow().clone())
            .expect("quarantine seam");
        assert!(
            swapped.is_dir(),
            "the empty directory swapped in before removal was deleted"
        );

        let path = root.join("stage2");
        let owned = mkdir_owned(&path).unwrap();
        SWAP_BEFORE_QUAR.with(|c| c.set(true));
        take_back_owned(&owned).unwrap();
        let swapped = SWAPPED_AT
            .with(|c| c.borrow().clone())
            .expect("quarantine seam");
        if swapped != path {
            assert!(
                path.join("marker").symlink_metadata().is_err(),
                "a non-matching directory was moved onto the staging path"
            );
        }
        assert_eq!(fs::read(swapped.join("marker")).unwrap(), b"foreign");
        let _ = fs::remove_dir_all(&root);
    }

    /// A file swapped onto the source after `linkat` stays. The published
    /// name is removed and the trash record does not stay.
    #[test]
    fn a_file_replaced_during_the_link_fallback_is_not_unlinked() {
        let _seams = ClearSeams;
        let (root, td) = put_trash("replacesrc");
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        REPLACE_LINK_SRC.with(|c| c.set(true));
        let item = root.join("note");
        fs::write(&item, b"original-data").unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        assert_eq!(fs::read(&item).unwrap(), b"replacement-data", "{err}");
        assert!(as_published(&err).is_none(), "{err}");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Planted {
        Keep,
        Symlink,
        Directory,
    }

    thread_local! {
        /// Remove the replacement before it is classified, so the try is a
        /// missing path rather than a file system that kept another inode.
        static FORCE_MISSING_REPLACEMENT: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Count a regular file as another inode, so a file system that
        /// does reuse one still takes the skip.
        static FORCE_OTHER_INODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Plant a symlink or a directory where the regular replacement was.
        static PLANT_REPLACEMENT: std::cell::Cell<Planted> =
            const { std::cell::Cell::new(Planted::Keep) };
        /// When set, the skip line is this text instead of the platform sentence.
        static SKIP_NOTE: std::cell::RefCell<Option<&'static str>> =
            const { std::cell::RefCell::new(None) };
    }

    struct Flag {
        cell: &'static std::thread::LocalKey<std::cell::Cell<bool>>,
    }

    impl Flag {
        fn raise(cell: &'static std::thread::LocalKey<std::cell::Cell<bool>>) -> Self {
            cell.with(|c| c.set(true));
            Self { cell }
        }
    }

    impl Drop for Flag {
        fn drop(&mut self) {
            self.cell.with(|c| c.set(false));
        }
    }

    struct Plant;

    impl Plant {
        fn set(kind: Planted) -> Self {
            PLANT_REPLACEMENT.with(|c| c.set(kind));
            Self
        }
    }

    impl Drop for Plant {
        fn drop(&mut self) {
            PLANT_REPLACEMENT.with(|c| c.set(Planted::Keep));
        }
    }

    struct SkipNote;

    impl SkipNote {
        fn set(text: &'static str) -> Self {
            SKIP_NOTE.with(|c| *c.borrow_mut() = Some(text));
            Self
        }
    }

    impl Drop for SkipNote {
        fn drop(&mut self) {
            SKIP_NOTE.with(|c| *c.borrow_mut() = None);
        }
    }

    /// Point this thread's skip notes at `log`. The process environment
    /// is left alone, so another thread's skip still reaches
    /// `RTRASH_SKIP_LOG`. The race proof waits inside this guard, so a
    /// process-wide assignment of that variable would be visible to the
    /// real thread's skip.
    fn with_skip_log<T>(log: &Path, body: impl FnOnce() -> T) -> T {
        let _guard = crate::test_skip::override_log(log);
        body()
    }

    fn panic_text(err: Box<dyn std::any::Any + Send>) -> String {
        match err.downcast_ref::<String>() {
            Some(s) => s.clone(),
            None => match err.downcast_ref::<&str>() {
                Some(s) => (*s).to_string(),
                None => String::new(),
            },
        }
    }

    /// A symlink replaced by a regular file is not the file that was
    /// linked, whether or not that file was given the symlink's inode.
    /// The published name is removed and the trash record does not stay.
    /// The replacement is created beside the symlink and renamed over it,
    /// so the inode is new on every file system. A forced refusal still
    /// skips after the same bounded number of tries. A missing path, or
    /// anything that is not a regular file, means the setup never created
    /// that file, and fails.
    #[test]
    fn a_reused_symlink_inode_does_not_leave_an_unrecorded_payload() {
        reuse_tries("reuse-ino");
    }

    /// Removing the replacement is not a file system that refused the
    /// inode. The run fails, and it does not write a skip note.
    #[test]
    fn a_missing_replacement_fails_instead_of_skipping() {
        let log = std::env::temp_dir().join(format!("rtrash-skiplog-miss-{}", std::process::id()));
        let _ = fs::remove_file(&log);
        let _flag = Flag::raise(&FORCE_MISSING_REPLACEMENT);
        let caught = with_skip_log(&log, || {
            std::panic::catch_unwind(|| reuse_tries("reuse-miss"))
        });
        let msg = panic_text(caught.expect_err("a missing replacement skipped or passed"));
        assert!(
            msg.contains("replacement") && msg.contains("is missing"),
            "{msg}"
        );
        assert!(
            !msg.to_lowercase().contains("skipping"),
            "a missing replacement was skipped: {msg}"
        );
        let written = fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !written.contains("a_missing_replacement_fails_instead_of_skipping"),
            "a missing replacement was recorded as a skip: {written}"
        );
        let _ = fs::remove_file(&log);
    }

    /// A forced other inode takes the skip. The note is recorded on this
    /// thread's log, which stderr capture does not hide.
    #[test]
    fn a_forced_non_reuse_skips_and_writes_the_skip_log() {
        let log = std::env::temp_dir().join(format!("rtrash-skiplog-other-{}", std::process::id()));
        let _ = fs::remove_file(&log);
        let _flag = Flag::raise(&FORCE_OTHER_INODE);
        with_skip_log(&log, || reuse_tries("reuse-other"));
        let written = fs::read_to_string(&log).expect("skip log");
        assert!(
            written.contains("the platform did not reuse the symlink inode"),
            "{written}"
        );
        assert!(written.contains("skipping"), "{written}");
        assert!(
            written.contains("a_forced_non_reuse_skips_and_writes_the_skip_log"),
            "{written}"
        );
        let _ = fs::remove_file(&log);
    }

    /// A symlink or a directory in place of the replacement is not a file
    /// system that refused the inode. Each run fails and writes no skip.
    #[test]
    fn a_symlink_or_directory_replacement_fails_instead_of_skipping() {
        let cases = [
            (Planted::Symlink, "reuse-nonsym", "symlink"),
            (Planted::Directory, "reuse-nondir", "directory"),
        ];
        for (kind, tag, label) in cases {
            let log =
                std::env::temp_dir().join(format!("rtrash-skiplog-{tag}-{}", std::process::id()));
            let _ = fs::remove_file(&log);
            let _plant = Plant::set(kind);
            let caught = with_skip_log(&log, || std::panic::catch_unwind(|| reuse_tries(tag)));
            let msg = match caught {
                Err(err) => panic_text(err),
                Ok(()) => panic!("{label} replacement skipped or passed"),
            };
            assert!(msg.contains("is not a regular file"), "{label}: {msg}");
            assert!(
                !msg.to_lowercase().contains("skipping"),
                "{label} replacement was skipped: {msg}"
            );
            let written = fs::read_to_string(&log).unwrap_or_default();
            assert!(
                !written.contains("a_symlink_or_directory_replacement_fails_instead_of_skipping"),
                "{label} replacement was recorded as a skip: {written}"
            );
            let _ = fs::remove_file(&log);
        }
    }

    /// The real thread's note reaches the process log while both proof
    /// threads hold their own logs across that read and write. The note is
    /// a race marker, not the platform sentence. `RTRASH_SKIP_LOG` is never
    /// assigned: when CI has set it, the marker is checked there, and when
    /// it is unset the real thread uses a stand-in file of its own.
    #[test]
    fn a_real_skip_reaches_the_process_log_beside_the_proofs() {
        const MARKER: &str = "race-proof marker: process log stayed reachable";
        let pid = std::process::id();
        let real_name = format!("real-inode-race-{pid}");
        let from_env = std::env::var_os("RTRASH_SKIP_LOG").map(PathBuf::from);
        let own_log = from_env.is_none();
        let real_log = from_env.unwrap_or_else(|| {
            std::env::temp_dir().join(format!("rtrash-skiplog-race-real-{pid}"))
        });
        if own_log {
            let _ = fs::remove_file(&real_log);
        }
        let miss_log = std::env::temp_dir().join(format!("rtrash-skiplog-race-miss-{pid}"));
        let other_log = std::env::temp_dir().join(format!("rtrash-skiplog-race-other-{pid}"));
        let _ = fs::remove_file(&miss_log);
        let _ = fs::remove_file(&other_log);
        let hold = crate::test_skip::SkipHold::new(3);
        let real = {
            let hold = std::sync::Arc::clone(&hold);
            let real_log = real_log.clone();
            let name = real_name.clone();
            std::thread::Builder::new()
                .name(name)
                .spawn(move || {
                    let _fallback = own_log.then(|| crate::test_skip::log_when_unset(&real_log));
                    let _armed = crate::test_skip::arm_hold(hold);
                    let _flag = Flag::raise(&FORCE_OTHER_INODE);
                    let _note = SkipNote::set(MARKER);
                    reuse_tries("reuse-race-real");
                })
                .unwrap()
        };
        let miss = {
            let hold = std::sync::Arc::clone(&hold);
            let miss_log = miss_log.clone();
            std::thread::Builder::new()
                .name(format!("race-miss-skip-{pid}"))
                .spawn(move || {
                    let _flag = Flag::raise(&FORCE_MISSING_REPLACEMENT);
                    let caught = with_skip_log(&miss_log, || {
                        hold.wait_until_written();
                        std::panic::catch_unwind(|| reuse_tries("reuse-race-miss"))
                    });
                    let msg =
                        panic_text(caught.expect_err("a missing replacement skipped or passed"));
                    assert!(msg.contains("is missing"), "{msg}");
                    let written = fs::read_to_string(&miss_log).unwrap_or_default();
                    assert!(
                        !written.contains("race-miss-skip"),
                        "a missing replacement was recorded as a skip: {written}"
                    );
                })
                .unwrap()
        };
        let other = {
            let hold = std::sync::Arc::clone(&hold);
            let other_log = other_log.clone();
            std::thread::Builder::new()
                .name(format!("race-other-skip-{pid}"))
                .spawn(move || {
                    let _flag = Flag::raise(&FORCE_OTHER_INODE);
                    with_skip_log(&other_log, || {
                        hold.wait_until_written();
                        reuse_tries("reuse-race-other");
                    });
                    let written = fs::read_to_string(&other_log).unwrap_or_default();
                    assert!(
                        written.contains("race-other-skip") && written.contains("skipping"),
                        "{written}"
                    );
                })
                .unwrap()
        };
        real.join().unwrap();
        miss.join().unwrap();
        other.join().unwrap();
        let miss_written = fs::read_to_string(&miss_log).unwrap_or_default();
        let other_written = fs::read_to_string(&other_log).unwrap_or_default();
        assert!(
            !miss_written.contains(&real_name) && !other_written.contains(&real_name),
            "the real note was written to a proof log"
        );
        let _ = fs::remove_file(&miss_log);
        let _ = fs::remove_file(&other_log);
        let written = fs::read_to_string(&real_log).unwrap_or_default();
        let line = written
            .lines()
            .find(|line| line.contains(&real_name))
            .unwrap_or("");
        assert!(
            line.contains(MARKER),
            "real note missing from the process log: {written}"
        );
        assert!(
            !line.contains("did not reuse the symlink inode") && !line.contains("skipping"),
            "the race proof wrote the platform sentence: {line}"
        );
        assert!(
            !written.contains(&format!("race-miss-skip-{pid}"))
                && !written.contains(&format!("race-other-skip-{pid}")),
            "a proof note landed in the process log: {written}"
        );
        if own_log {
            let _ = fs::remove_file(&real_log);
        }
    }

    /// The skip writer, including the stand-in the race proof uses when
    /// `RTRASH_SKIP_LOG` is unset, opens that path with `O_NOFOLLOW`. A
    /// symlink there is not written through. A regular file still takes
    /// every line, so the open is not exclusive.
    #[test]
    fn a_skip_log_does_not_follow_a_symlink() {
        let dir =
            std::env::temp_dir().join(format!("rtrash-skiplog-nofollow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        fs::write(&target, b"SEED\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        {
            let _guard = crate::test_skip::override_log(&link);
            crate::test_skip::skip("nofollow probe");
        }
        assert_eq!(
            fs::read(&target).unwrap(),
            b"SEED\n",
            "the skip log followed a symlink"
        );
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let plain = dir.join("plain");
        {
            let _guard = crate::test_skip::override_log(&plain);
            crate::test_skip::skip("plain probe");
            crate::test_skip::skip("plain probe again");
        }
        let written = fs::read_to_string(&plain).expect("skip log");
        assert!(
            written.contains("a_skip_log_does_not_follow_a_symlink")
                && written.contains("plain probe again"),
            "{written}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn reuse_tries(tag: &str) {
        let _seams = ClearSeams;
        let (root, td) = put_trash(tag);
        let item = root.join("sym");
        // A forced refusal repeats, then skips. One fresh replacement is enough.
        const REUSE_TRIES: usize = 64;
        let mut proved = false;
        let mut saw_other = false;
        for _ in 0..REUSE_TRIES {
            let _ = fs::remove_file(&item);
            for dir in [td.files(), td.info()] {
                for entry in fs::read_dir(&dir).unwrap().flatten() {
                    let path = entry.path();
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_dir_all(&path);
                }
            }
            std::os::unix::fs::symlink("elsewhere", &item).unwrap();
            FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
            REUSE_LINK_SRC.with(|c| c.set(true));
            let meta = fs::symlink_metadata(&item).unwrap();
            let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
            if FORCE_MISSING_REPLACEMENT.with(|c| c.get()) {
                let _ = fs::remove_file(&item);
            }
            match PLANT_REPLACEMENT.with(|c| c.get()) {
                Planted::Keep => {}
                Planted::Symlink => {
                    fs::remove_file(&item).unwrap();
                    std::os::unix::fs::symlink("elsewhere", &item).unwrap();
                }
                Planted::Directory => {
                    fs::remove_file(&item).unwrap();
                    fs::create_dir(&item).unwrap();
                }
            }
            let now = match fs::symlink_metadata(&item) {
                Ok(meta) => meta,
                Err(e) => {
                    let _ = fs::remove_dir_all(&root);
                    if crate::util::is_missing(&e) {
                        panic!(
                            "the replacement '{}' is missing, so this is not a file system \
                             that refused to reuse the symlink inode ({e})",
                            item.display()
                        );
                    }
                    panic!(
                        "the replacement '{}' could not be read, so this is not a file system \
                         that refused to reuse the symlink inode ({e})",
                        item.display()
                    );
                }
            };
            if !now.is_file() {
                let _ = fs::remove_dir_all(&root);
                panic!(
                    "the replacement '{}' is not a regular file, so this is not a file system \
                     that refused to reuse the symlink inode",
                    item.display()
                );
            }
            // The seam leaves a new inode. A forced refusal is the skip the
            // proofs ask for; that fresh inode is the replacement itself.
            let refused = std::env::var_os("RTRASH_TEST_NO_INODE_REUSE").is_some()
                || FORCE_OTHER_INODE.with(|c| c.get());
            if refused {
                saw_other = true;
                continue;
            }
            assert_eq!(fs::read(&item).unwrap(), b"reused-inode", "{err}");
            assert!(as_published(&err).is_none(), "{err}");
            assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
            assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
            proved = true;
            break;
        }
        let _ = fs::remove_dir_all(&root);
        if proved {
            return;
        }
        assert!(
            saw_other,
            "the symlink inode test ended with no regular file of another inode"
        );
        let noted = SKIP_NOTE.with(|c| c.borrow().map(str::to_string));
        let why = match noted {
            Some(text) => text,
            None => format!(
                "the platform did not reuse the symlink inode in {REUSE_TRIES} tries; skipping"
            ),
        };
        crate::test_skip::skip(&why);
    }

    /// A symlink replaced by a regular file is unpublished even when that
    /// file's inode is new. ext4 recycles the freed symlink inode into the
    /// next create; APFS does not. The move must not need the recycle.
    #[test]
    fn a_replaced_symlink_needs_no_recycled_inode() {
        use std::os::unix::fs::MetadataExt;
        let _seams = ClearSeams;
        let (root, td) = put_trash("fresh-ino");
        let item = root.join("sym");
        let mut recycled = false;
        let mut kept_fresh = false;
        for _ in 0..64 {
            let _ = fs::remove_file(&item);
            for dir in [td.files(), td.info()] {
                for entry in fs::read_dir(&dir).unwrap().flatten() {
                    let path = entry.path();
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_dir_all(&path);
                }
            }
            std::os::unix::fs::symlink("elsewhere", &item).unwrap();
            let ino = fs::symlink_metadata(&item).unwrap().ino();
            FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
            REUSE_LINK_SRC.with(|c| c.set(true));
            let meta = fs::symlink_metadata(&item).unwrap();
            let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
            let Ok(now) = fs::symlink_metadata(&item) else {
                continue;
            };
            if !now.is_file() {
                continue;
            }
            assert_eq!(fs::read(&item).unwrap(), b"reused-inode", "{err}");
            assert!(as_published(&err).is_none(), "{err}");
            assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
            assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
            if now.ino() == ino {
                recycled = true;
                break;
            }
            kept_fresh = true;
            break;
        }
        assert!(
            !recycled,
            "the replacement took the symlink inode, so the move still depends on recycling"
        );
        assert!(
            kept_fresh,
            "the replacement file was not left in place under a new inode"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A regular file is not the symlink that was published, even when the
    /// check is given that symlink's device and inode. That is the recycle
    /// ext4 does and APFS does not, with no allocator involved.
    #[test]
    fn a_regular_file_bearing_the_published_inode_is_not_the_symlink() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("rtrash-plain-ino-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let plain = root.join("plain");
        fs::write(&plain, b"reused-inode").unwrap();
        let meta = fs::symlink_metadata(&plain).unwrap();
        let id = (meta.dev(), meta.ino());
        let same = same_linked_file(&plain, id, Some(Path::new("elsewhere"))).unwrap();
        assert!(
            !same,
            "a regular file with the published inode is not that symlink"
        );
        let link = root.join("sym");
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        let meta = fs::symlink_metadata(&link).unwrap();
        let id = (meta.dev(), meta.ino());
        assert!(same_linked_file(&link, id, Some(Path::new("elsewhere"))).unwrap());
        assert!(!same_linked_file(&link, id, Some(Path::new("other"))).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    /// Told that the replacement still has the published inode, the move
    /// removes the published name and keeps the file. That is the ext4
    /// recycle, forced so a filesystem that never recycles proves it too.
    #[test]
    fn a_matched_inode_on_a_replacement_file_is_not_published() {
        let _seams = ClearSeams;
        let (root, td) = put_trash("match-ino");
        let item = root.join("sym");
        std::os::unix::fs::symlink("elsewhere", &item).unwrap();
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        REUSE_LINK_SRC.with(|c| c.set(true));
        MATCH_LINK_ID.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        assert_eq!(fs::read(&item).unwrap(), b"reused-inode", "{err}");
        assert!(as_published(&err).is_none(), "{err}");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Turns `readlink` of a regular file under `rtrash-guard-pin` into
    /// `EIO`. A symlink is read as usual. The `EINVAL` branch in
    /// `same_linked_file` does not treat `EIO` as a different file, so only
    /// the `is_symlink` guard still reports the replacement as unpublished.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    const LINK_READ_EIO: &str = concat!(
        "#define _GNU_SOURCE\n",
        "#include <errno.h>\n",
        "#include <fcntl.h>\n",
        "#include <string.h>\n",
        "#include <sys/stat.h>\n",
        "#include <sys/syscall.h>\n",
        "#include <unistd.h>\n",
        "static int not_link(int dirfd, const char *path) {\n",
        "    if (path == 0 || strstr(path, \"rtrash-guard-pin\") == 0)\n",
        "        return 0;\n",
        "    struct stat st;\n",
        "    if (fstatat(dirfd, path, &st, AT_SYMLINK_NOFOLLOW) != 0)\n",
        "        return 0;\n",
        "    return !S_ISLNK(st.st_mode);\n",
        "}\n",
        "ssize_t readlinkat(int dirfd, const char *path, char *buf, size_t sz) {\n",
        "    if (not_link(dirfd, path)) {\n",
        "        errno = EIO;\n",
        "        return -1;\n",
        "    }\n",
        "    return syscall(SYS_readlinkat, dirfd, path, buf, sz);\n",
        "}\n",
        "ssize_t readlink(const char *path, char *buf, size_t sz) {\n",
        "    return readlinkat(AT_FDCWD, path, buf, sz);\n",
        "}\n",
    );

    /// A symlink replaced by a regular file stays out of the trash when
    /// reading that file as a link fails with `EIO`, not `EINVAL`. The
    /// guard returns before `read_link`, so the move still says the source
    /// is no longer the linked file and drops the published name.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_replacement_whose_link_read_fails_is_still_not_published() {
        const CHILD: &str = "TRASHDIR_GUARD_PIN_CHILD";
        const NAME: &str = concat!(
            "trashdir::tests::",
            "a_replacement_whose_link_read_fails_is_still_not_published"
        );
        if std::env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("rtrash-link-eio-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let src = dir.join("readlink_eio.c");
            let so = dir.join("readlink_eio.so");
            fs::write(&src, LINK_READ_EIO).unwrap();
            let cc = std::process::Command::new("gcc")
                .args(["-shared", "-fPIC", "-o"])
                .arg(&so)
                .arg(&src)
                .output()
                .unwrap();
            assert!(
                cc.status.success(),
                "{}",
                String::from_utf8_lossy(&cc.stderr)
            );
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    NAME,
                    "--nocapture",
                    "--test-threads=1",
                    "--color=never",
                ])
                .env(CHILD, "1")
                .env("LD_PRELOAD", &so)
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&dir);
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(
                child.status.success() && stdout.contains("test result: ok. 1 passed"),
                "stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        let _seams = ClearSeams;
        let (root, td) = put_trash("guard-pin");
        let probe = root.join("probe");
        fs::write(&probe, b"x").unwrap();
        let probe_err = fs::read_link(&probe).unwrap_err();
        assert_eq!(
            probe_err.raw_os_error(),
            Some(libc::EIO),
            "the stand-in read_link did not fail with EIO: {probe_err}"
        );
        let _ = fs::remove_file(&probe);
        let item = root.join("sym");
        std::os::unix::fs::symlink("elsewhere", &item).unwrap();
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        REUSE_LINK_SRC.with(|c| c.set(true));
        MATCH_LINK_ID.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        assert!(
            err.to_string()
                .contains("no longer the file that was linked"),
            "{err}"
        );
        assert_eq!(fs::read(&item).unwrap(), b"reused-inode", "{err}");
        assert!(as_published(&err).is_none(), "{err}");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A file planted at the published name after `linkat` is not the link
    /// this move created, so a failed source unlink does not delete it.
    #[test]
    fn a_replaced_link_destination_is_not_deleted() {
        let _seams = ClearSeams;
        let (root, td) = put_trash("victim-dest");
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        REPLACE_LINK_DEST.with(|c| c.set(true));
        UNLINK_FAILS.with(|c| c.set(1));
        let item = root.join("note");
        fs::write(&item, b"body").unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, false).unwrap_err();
        assert_eq!(fs::read(&item).unwrap(), b"body", "{err}");
        assert_eq!(
            fs::read(td.files().join("note")).unwrap(),
            b"victim-dest",
            "{err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A directory swapped in after the ownership check and before the
    /// removal is quarantined, found not to be ours, and put back.
    #[test]
    fn a_directory_swapped_in_before_cleanup_is_not_removed() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-swap-rm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        let owned = mkdir_owned(&path).unwrap();
        fs::write(path.join("copy"), b"ours").unwrap();
        SWAP_BEFORE_REMOVE.with(|c| c.set(true));
        take_back_owned(&owned).unwrap();
        assert_eq!(fs::read(path.join("marker")).unwrap(), b"foreign");
        let _ = fs::remove_dir_all(&root);
    }

    /// The empty-directory removal takes the same quarantine check.
    #[test]
    fn a_directory_swapped_in_before_drop_is_not_removed() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-swap-drop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stage");
        let owned = mkdir_owned(&path).unwrap();
        SWAP_EMPTY.with(|c| c.set(true));
        SWAP_BEFORE_REMOVE.with(|c| c.set(true));
        drop_empty_stage(&owned);
        assert!(
            path.is_dir(),
            "the empty directory swapped in before removal was deleted"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A same-directory relocate does not replace a path that is already there.
    #[test]
    fn relocate_does_not_replace_an_existing_path() {
        let root = std::env::temp_dir().join(format!("rtrash-reloc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (src, dest) = (root.join("src"), root.join("dest"));
        fs::write(&src, b"new").unwrap();
        fs::write(&dest, b"keep").unwrap();
        let err = relocate(&src, &dest).unwrap_err();
        assert!(replace_refused(&err), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
        assert_eq!(fs::read(&src).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
    }

    /// The published copy and the changed source are both reported, and
    /// the changed source is put back at the name the caller still has.
    #[test]
    fn a_changed_source_is_put_back_at_its_old_name() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-salvage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (src, dest) = (root.join("src"), root.join("dest"));
        fs::write(&src, b"before").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&src).unwrap();
        HELD_FD.with(|c| c.set(file.as_raw_fd()));
        MUTATE_HELD.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        HELD_FD.with(|c| c.set(-1));
        drop(file);
        assert!(source_changed(&err).is_some(), "{err}");
        assert!(!src.exists(), "{err}");
        let note = salvage(&src, &err);
        assert_eq!(fs::read(&src).unwrap(), b"before\nheld-write", "{note}");
        assert_eq!(fs::read(&dest).unwrap(), b"before", "{note}");
        assert!(note.contains("published copy"), "{note}");
        assert!(err.to_string().contains("best-effort"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    extern "C" fn sigio_kept(_: libc::c_int) {}

    /// A cross-device-style copy must not install a process-wide `SIGIO`
    /// handler. The fstat recheck does not need one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_move_does_not_replace_the_sigio_handler() {
        struct Guard(libc::sigaction);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    libc::sigaction(libc::SIGIO, &self.0, std::ptr::null_mut());
                }
            }
        }
        let root = move_root("sigio");
        let (src, dest) = (root.join("src"), root.join("dest"));
        let meta = fs::symlink_metadata(&src).unwrap();
        unsafe {
            let mut installed: libc::sigaction = std::mem::zeroed();
            installed.sa_sigaction = sigio_kept as *const () as libc::sighandler_t;
            installed.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut installed.sa_mask);
            let mut previous: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGIO, &installed, &mut previous), 0);
            let _guard = Guard(previous);
            move_by_copy(&src, &dest, &meta).unwrap();
            let mut now: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGIO, &installed, &mut now), 0);
            assert_eq!(
                now.sa_sigaction as usize, sigio_kept as *const () as usize,
                "SIGIO was replaced"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// The original path is recreated while the copy runs. Restoring must
    /// not replace that new file; the staged source stays at a named path.
    #[test]
    fn a_restore_does_not_replace_a_recreated_original() {
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-occupy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (src, dest) = (root.join("src"), root.join("dest"));
        fs::write(&src, b"original").unwrap();
        SPOIL_COPY.with(|c| c.set(true));
        OCCUPY_ORIGINAL.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert_eq!(fs::read(&src).unwrap(), b"occupied", "{err}");
        assert!(err.to_string().contains("remains at"), "{err}");
        let kept = fs::read_dir(&root).unwrap().flatten().find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rtrash-src-")
        });
        let kept = kept.expect("the staged source was renamed onto the new file");
        assert_eq!(fs::read(kept.path()).unwrap(), b"original");
        assert!(dest.symlink_metadata().is_err(), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Cleanup refuses to delete the partial copy, and the original path
    /// is taken before it can be restored. The typed partial error is
    /// still visible, so the trash record stays.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cleanup_failure_with_a_taken_original_keeps_the_record() {
        let _seams = ClearSeams;
        let Some((root, td)) = shm_trash("bothfail") else {
            return;
        };
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"first").unwrap();
        SPOIL_COPY.with(|c| c.set(true));
        FAIL_CLEANUP.with(|c| c.set(true));
        OCCUPY_ORIGINAL.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
        let kept = match partial_kept(&err) {
            Some(kept) => kept,
            None => panic!("{err}"),
        };
        assert!(err.to_string().contains("remains at"), "{err}");
        assert!(kept.path.exists(), "{err}");
        assert_eq!(fs::read(&src).unwrap(), b"occupied");
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{err}");
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 1, "{err}");
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    /// The source directory is synced after the staging rename, after the
    /// staged source is removed, and after it is put back. Each failure is
    /// reported and does not drop a published payload's record.
    #[test]
    fn source_directory_sync_failures_are_reported() {
        let _seams = ClearSeams;
        let root = move_root("srcstage");
        let (src, dest) = (root.join("src"), root.join("dest"));
        FAIL_SYNC.with(|c| c.set(SyncSeam::SrcStage));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(
            err.to_string()
                .contains("could not sync the source directory"),
            "{err}"
        );
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert!(dest.symlink_metadata().is_err(), "{err}");
        let _ = fs::remove_dir_all(&root);

        let root = move_root("srcrestore");
        let (src, dest) = (root.join("src"), root.join("dest"));
        SPOIL_COPY.with(|c| c.set(true));
        FAIL_SYNC.with(|c| c.set(SyncSeam::SrcRestore));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = move_by_copy(&src, &dest, &meta).unwrap_err();
        assert!(
            err.to_string().contains("syncing its directory failed"),
            "{err}"
        );
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        assert!(dest.symlink_metadata().is_err(), "{err}");
        let _ = fs::remove_dir_all(&root);

        #[cfg(target_os = "linux")]
        {
            let Some((root, td)) = shm_trash("srcunlink") else {
                return;
            };
            let src = root.join("src");
            fs::write(&src, b"before").unwrap();
            SPOIL_COPY.with(|c| c.set(false));
            FAIL_SYNC.with(|c| c.set(SyncSeam::SrcUnlink));
            let meta = fs::symlink_metadata(&src).unwrap();
            let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
            let kept = match as_published(&err) {
                Some(kept) => kept,
                None => panic!("{err}"),
            };
            assert!(
                err.to_string()
                    .contains("test source directory sync failed"),
                "{err}"
            );
            assert!(!src.exists(), "{err}");
            assert_eq!(fs::read(&kept.dest).unwrap(), b"before");
            assert_eq!(fs::read_dir(td.info()).unwrap().count(), 1, "{err}");
            let _ = fs::remove_dir_all(&td.root);
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[cfg(target_os = "linux")]
    fn shm_trash(tag: &str) -> Option<(PathBuf, TrashDir)> {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("rtrash-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let shm = Path::new("/dev/shm");
        let dev = fs::metadata(&root).unwrap().dev();
        if !fs::metadata(shm).is_ok_and(|m| m.dev() != dev) {
            let _ = fs::remove_dir_all(&root);
            crate::test_skip::skip("no second file system here; skipping");
            return None;
        }
        let td = TrashDir {
            root: shm.join(format!("rtrash-{tag}-{}", std::process::id())),
            topdir: None,
        };
        let _ = fs::remove_dir_all(&td.root);
        td.ensure().unwrap();
        Some((root, td))
    }

    /// The copy is wrong and the staging tree cannot be removed. The
    /// original stays. The leftover is a private name, not the reserved
    /// trash payload, and the record stays so that name is not silent.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cleanup_failure_keeps_a_record_of_the_partial_copy() {
        use std::os::unix::fs::MetadataExt;
        let _seams = ClearSeams;
        let root = std::env::temp_dir().join(format!("rtrash-cleanfail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"first").unwrap();
        let shm = Path::new("/dev/shm");
        let dev = fs::metadata(&root).unwrap().dev();
        if !fs::metadata(shm).is_ok_and(|m| m.dev() != dev) {
            let _ = fs::remove_dir_all(&root);
            crate::test_skip::skip("no second file system here; skipping");
            return;
        }
        let td = TrashDir {
            root: shm.join(format!("rtrash-cleanfail-{}", std::process::id())),
            topdir: None,
        };
        let _ = fs::remove_dir_all(&td.root);
        td.ensure().unwrap();
        SPOIL_COPY.with(|c| c.set(true));
        FAIL_CLEANUP.with(|c| c.set(true));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
        let kept = match partial_kept(&err) {
            Some(kept) => kept,
            None => panic!("{err}"),
        };
        assert!(err.to_string().contains("could not be removed"), "{err}");
        assert!(err.to_string().contains("left at"), "{err}");
        assert!(kept.path.exists(), "{err}");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"first");
        let info = fs::read_dir(td.info()).unwrap().collect::<Vec<_>>();
        assert_eq!(info.len(), 1, "record kept: {err}");
        let record = info[0].as_ref().unwrap().file_name();
        let record = record.to_string_lossy();
        let stem = record.trim_end_matches(".trashinfo");
        assert!(
            td.files().join(stem).symlink_metadata().is_err(),
            "the spoiled copy was published at {stem}: {err}"
        );
        assert_ne!(kept.path, td.files().join(stem), "{err}");
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    /// Without an exclusive rename, a cross-device file put still removes
    /// its staging directory. A spoiled copy whose cleanup fails is left
    /// at a private name, not at the reserved payload.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unavailable_exclusive_rename_does_not_publish_a_spoiled_copy() {
        let _seams = ClearSeams;
        let Some((root, td)) = shm_trash("nolink-stage") else {
            return;
        };
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        let src = root.join("note");
        fs::write(&src, b"body").unwrap();
        let meta = fs::symlink_metadata(&src).unwrap();
        let name = trash_move_locked(&src, &meta, &td, true).unwrap();
        assert!(src.symlink_metadata().is_err());
        assert_eq!(fs::read(td.files().join(&name)).unwrap(), b"body");
        let leaked = fs::read_dir(td.files())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".rtrash-"));
        assert!(!leaked, "a staging directory was left behind");

        let src = root.join("other");
        fs::write(&src, b"clean").unwrap();
        SPOIL_COPY.with(|c| c.set(true));
        FAIL_CLEANUP.with(|c| c.set(true));
        FORCE_EXCLUSIVE.with(|c| c.set(libc::ENOSYS));
        let meta = fs::symlink_metadata(&src).unwrap();
        let err = trash_move_locked(&src, &meta, &td, true).unwrap_err();
        assert_eq!(fs::read(&src).unwrap(), b"clean", "{err}");
        let info = fs::read_dir(td.info()).unwrap().collect::<Vec<_>>();
        let record = info
            .iter()
            .flatten()
            .map(|e| e.file_name())
            .find(|n| n.to_string_lossy().starts_with("other"))
            .expect("record");
        let stem = record.to_string_lossy();
        let stem = stem.trim_end_matches(".trashinfo");
        let reserved = td.files().join(stem);
        assert!(
            reserved.symlink_metadata().is_err(),
            "the spoiled copy was published at {stem}: {err}"
        );
        let kept = partial_kept(&err).unwrap_or_else(|| panic!("{err}"));
        assert_ne!(kept.path, reserved, "{err}");
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    /// Size and, for a file, the bytes. A directory matches only when its
    /// names do, and a symlink matches only when its target does.
    #[test]
    fn a_copy_matches_only_when_the_size_and_the_bytes_do() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/a"), b"same").unwrap();
        fs::write(root.join("src/sub/b"), b"child").unwrap();
        std::os::unix::fs::symlink("a", root.join("src/link")).unwrap();
        let dst = root.join("dst");
        let meta = fs::symlink_metadata(root.join("src")).unwrap();
        copy_recursive(root.join("src").as_path(), &dst, &meta).unwrap();
        verify_tree(&root.join("src"), &dst).unwrap();

        fs::write(dst.join("a"), b"SAME").unwrap();
        let err = verify_tree(&root.join("src"), &dst).unwrap_err();
        assert!(err.to_string().contains("contents differ"), "{err}");

        fs::write(dst.join("a"), b"same!").unwrap();
        let err = verify_tree(&root.join("src"), &dst).unwrap_err();
        assert!(err.to_string().contains("size differs"), "{err}");

        fs::write(dst.join("a"), b"same").unwrap();
        fs::remove_file(dst.join("link")).unwrap();
        std::os::unix::fs::symlink("b", dst.join("link")).unwrap();
        let err = verify_tree(&root.join("src"), &dst).unwrap_err();
        assert!(err.to_string().contains("symlink target differs"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Two names of one source file, copied as two files with the same
    /// bytes, are not a match. A real copy of the same tree is one file.
    #[test]
    fn verify_rejects_a_hard_link_copied_as_two_files() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("rtrash-linkchk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"shared").unwrap();
        fs::hard_link(src.join("a"), src.join("b")).unwrap();
        let dst = root.join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("a"), b"shared").unwrap();
        fs::write(dst.join("b"), b"shared").unwrap();
        let err = verify_tree(&src, &dst).unwrap_err();
        assert!(
            err.to_string()
                .contains("hard link was copied as a new file"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dst);
        let meta = fs::symlink_metadata(&src).unwrap();
        copy_recursive(&src, &dst, &meta).unwrap();
        verify_tree(&src, &dst).unwrap();
        let (a, b) = (
            fs::metadata(dst.join("a")).unwrap(),
            fs::metadata(dst.join("b")).unwrap(),
        );
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.nlink(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_recursive_refuses_a_socket() {
        let root = std::env::temp_dir().join(format!("rtrash-copy3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let sock = root.join("s");
        let _l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let meta = fs::symlink_metadata(&sock).unwrap();
        let err = copy_recursive(&sock, &root.join("out"), &meta).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(!root.join("out").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_copy_counts_its_bytes_into_the_watch() {
        let root = std::env::temp_dir().join(format!("rtrash-copybytes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a"), vec![1u8; 9000]).unwrap();
        fs::write(src.join("sub/b"), vec![2u8; 30_000]).unwrap();
        std::os::unix::fs::symlink("a", src.join("link")).unwrap();
        let meta = fs::symlink_metadata(&src).unwrap();
        let w = crate::interrupt::Watch::default();
        crate::interrupt::watched(&w, || copy_recursive(&src, &root.join("dst"), &meta)).unwrap();
        // File bytes only: directories and the link add nothing.
        assert_eq!(w.copied.load(std::sync::atomic::Ordering::SeqCst), 39_000);
        assert_eq!(fs::read(root.join("dst/sub/b")).unwrap().len(), 30_000);
        let _ = fs::remove_dir_all(&root);
    }

    /// The explorer stops a put across devices partway through: the copy
    /// ends at its next check, the part copied and the record go, and the
    /// original stays whole. A file and a directory each, with the stop
    /// set before the first chunk and before the first entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stopped_watch_ends_a_put_across_devices_and_keeps_the_original() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("rtrash-watchstop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("d/sub")).unwrap();
        fs::write(root.join("f"), vec![3u8; 100_000]).unwrap();
        fs::write(root.join("d/sub/x"), vec![4u8; 5000]).unwrap();
        let shm = Path::new("/dev/shm");
        let dev = fs::metadata(&root).unwrap().dev();
        if !fs::metadata(shm).is_ok_and(|m| m.dev() != dev) {
            let _ = fs::remove_dir_all(&root);
            crate::test_skip::skip("no second file system here; skipping");
            return;
        }
        let td = TrashDir {
            root: shm.join(format!("rtrash-watchstop-{}", std::process::id())),
            topdir: None,
        };
        let _ = fs::remove_dir_all(&td.root);
        td.ensure().unwrap();
        let w = crate::interrupt::Watch::default();
        w.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        for item in [root.join("f"), root.join("d")] {
            let meta = fs::symlink_metadata(&item).unwrap();
            let err = crate::interrupt::watched(&w, || trash_move_locked(&item, &meta, &td, true))
                .unwrap_err();
            assert!(err.to_string().contains("original stays"), "{err}");
            assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0, "{err}");
            assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0, "{err}");
        }
        assert_eq!(fs::read(root.join("f")).unwrap().len(), 100_000);
        assert_eq!(fs::read(root.join("d/sub/x")).unwrap().len(), 5000);
        // Without the stop, the same put goes through.
        w.stop.store(false, std::sync::atomic::Ordering::SeqCst);
        let meta = fs::symlink_metadata(root.join("d")).unwrap();
        crate::interrupt::watched(&w, || trash_move_locked(&root.join("d"), &meta, &td, true))
            .unwrap();
        assert!(!root.join("d").exists());
        assert_eq!(w.copied.load(std::sync::atomic::Ordering::SeqCst), 5000);
        let _ = fs::remove_dir_all(&td.root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_recursive_preserves_bytes_mode_mtime_symlink() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-copy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::write(&src, b"hello-exdev").unwrap();
        let mode = fs::Permissions::from_mode(0o640);
        fs::set_permissions(&src, mode.clone()).unwrap();
        // Set a distinctive mtime (2001-01-01 UTC-ish).
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(978_307_200);
        {
            let f = fs::OpenOptions::new().write(true).open(&src).unwrap();
            let times = fs::FileTimes::new().set_modified(old).set_accessed(old);
            f.set_times(times).unwrap();
        }
        let meta = fs::symlink_metadata(&src).unwrap();
        copy_recursive(&src, &dst, &meta).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"hello-exdev");
        assert_eq!(
            fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let dm = fs::symlink_metadata(&dst).unwrap().modified().unwrap();
        let delta = dm
            .duration_since(old)
            .unwrap_or_else(|e| e.duration())
            .as_secs();
        assert!(delta <= 1, "mtime preserved within 1s, delta={delta}");

        let link = root.join("link");
        let link_dst = root.join("link-out");
        std::os::unix::fs::symlink("target-name", &link).unwrap();
        let lmeta = fs::symlink_metadata(&link).unwrap();
        copy_recursive(&link, &link_dst, &lmeta).unwrap();
        assert!(link_dst
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link_dst).unwrap(), Path::new("target-name"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_lock_is_exclusive() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let a = TrashLock::acquire(&root).unwrap();
        let b = TrashLock::try_acquire(&root);
        assert!(b.is_err(), "second exclusive lock must fail with LOCK_NB");
        drop(a);
        let c = TrashLock::try_acquire(&root);
        assert!(c.is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    /// The lock open does not follow a symlink planted at `.rtrash.lock`.
    #[test]
    fn the_lock_open_does_not_follow_a_symlink() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-locklink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let target = root.join("outside-lock");
        fs::write(&target, b"do-not-touch").unwrap();
        std::os::unix::fs::symlink(&target, root.join(".rtrash.lock")).unwrap();
        let err = match TrashLock::acquire(&root) {
            Err(err) => err,
            Ok(_) => panic!("the lock open followed the symlink"),
        };
        assert!(
            err.raw_os_error() == Some(libc::ELOOP) || err.kind() == io::ErrorKind::InvalidInput,
            "{err}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"do-not-touch");
        assert!(root
            .join(".rtrash.lock")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trashinfo_sync_file_flushes() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let p = root.join("x.trashinfo");
        let mut f = fs::File::create(&p).unwrap();
        use std::io::Write;
        f.write_all(b"[Trash Info]\nPath=/a\nDeletionDate=2020-01-01T00:00:00\n")
            .unwrap();
        sync_file(&mut f).unwrap();
        drop(f);
        let body = fs::read_to_string(&p).unwrap();
        assert!(body.contains("Path=/a"));
        assert!(body.contains("[Trash Info]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_all_sees_volume_trash_fixture() {
        // Structural: mount_points_from_table feeds longest_mount_prefix; all()
        // probes each mp for .Trash-uid. Here we only assert the table includes
        // / and an extra mount as required for trash-cli parity.
        let mps = mount_points_from_table(
            "/dev/a / btrfs rw 0 0\n/dev/a /home btrfs rw 0 0\n/dev/b /data ext4 rw 0 0\n",
        );
        assert!(mps.contains(&PathBuf::from("/")));
        assert!(mps.contains(&PathBuf::from("/home")));
        assert!(mps.contains(&PathBuf::from("/data")));
    }

    #[test]
    fn directorysizes_parse_line_ok_and_rejects_garbage() {
        let l = directorysizes_parse_line(b"1234 1700000000 mydir").unwrap();
        assert_eq!((l.size, l.mtime), (1234, 1_700_000_000));
        assert_eq!(l.name, b"mydir");
        assert!(directorysizes_parse_line(b"").is_none());
        assert!(directorysizes_parse_line(b"not-a-number 1 x").is_none());
        assert!(directorysizes_parse_line(b"1 2").is_none()); // missing name
    }

    /// The spec's example line, and the encodings other writers may use
    /// for one name: none past `%` and newline, lower-case hex, raw bytes
    /// that are not UTF-8. A name that is not a child of `files/` is no
    /// line at all, `%2F` included.
    #[test]
    fn directorysizes_lines_read_every_spec_encoding() {
        let name = |line: &[u8]| directorysizes_parse_line(line).map(|l| l.name);
        let l = directorysizes_parse_line(b"16384 15803468 Documents").unwrap();
        assert_eq!(
            (l.size, l.mtime, &l.name[..]),
            (16384, 15803468, &b"Documents"[..])
        );
        assert_eq!(name(b"1 2 My Dir").unwrap(), b"My Dir");
        assert_eq!(name(b"1 2 My%20Dir").unwrap(), b"My Dir");
        assert_eq!(name(b"1 2  lead").unwrap(), b" lead");
        assert_eq!(name(b"1 2 Zo%c3%ab").unwrap(), "Zo\u{eb}".as_bytes());
        assert_eq!(
            name("1 2 Zo\u{eb}".as_bytes()).unwrap(),
            "Zo\u{eb}".as_bytes()
        );
        assert_eq!(name(b"1 2 d\xff").unwrap(), b"d\xff");
        assert_eq!(name(b"1 2 100%25").unwrap(), b"100%");
        assert_eq!(directorysizes_parse_line(b"1 -5 x").unwrap().mtime, -5);
        assert_eq!(
            directorysizes_parse_line(b"00000000000000000042 -0007 n")
                .unwrap()
                .size,
            42
        );
        assert_eq!(directorysizes_parse_line(b"1 -0007 n").unwrap().mtime, -7);
        assert_eq!(
            directorysizes_parse_line(b"1 -9223372036854775808 n")
                .unwrap()
                .mtime,
            i64::MIN
        );
        // A line longer than a real cache entry is ignored, not read as a
        // size of zero from a run of zeros.
        let mut huge = vec![b'0'; SIZE_LINE_MAX + 1];
        huge.extend_from_slice(b" 1 name");
        assert!(directorysizes_parse_line(&huge).is_none());
        let mut padded = vec![b'0'; 80];
        padded.extend_from_slice(b" 1 name");
        assert_eq!(directorysizes_parse_line(&padded).unwrap().size, 0);
        for bad in [
            &b"1 2 a%2Fb"[..],
            b"1 2 a/b",
            b"1 2 /abs",
            b"1 2 .",
            b"1 2 %2E%2E",
            b"1 2 a%00b",
            b"1 2 ",
            b"+1 2 x",
            b"-1 2 x",
            b" 1 2 x",
            b"1 2.5 x",
            b"1 x y",
            b"99999999999999999999 2 x",
        ] {
            assert_eq!(name(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    fn sizes_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rtrash-ds-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        root
    }

    /// Lines another tool wrote in its own encoding are the same lines to
    /// rtrash: a put replaces one, rm drops one, empty keeps one, and the
    /// rewrite leaves one line per name in one encoding.
    #[test]
    fn directorysizes_updates_match_lines_other_writers_encoded() {
        let root = sizes_root("foreign");
        let trash = TrashDir {
            root: root.clone(),
            topdir: None,
        };
        let path = root.join("directorysizes");
        let foreign: &[u8] = b"10 1 My Dir\n20 2 Zo%c3%ab\n30 3 d\xff\n40 4 My%20Dir\n";
        fs::write(&path, foreign).unwrap();
        directorysizes_upsert(&trash, "Zo\u{eb}", 99, 9).unwrap();
        let after = fs::read(&path).unwrap();
        assert_ne!(after, foreign, "the put must rewrite the cache");
        // The later `My%20Dir` line won over `My Dir`; the old Zo\u{eb}
        // line is gone, not kept beside the new one.
        assert_eq!(
            String::from_utf8(after).unwrap(),
            "40 4 My%20Dir\n30 3 d%FF\n99 9 Zo%C3%AB\n"
        );

        let before = fs::read(&path).unwrap();
        directorysizes_remove(&trash, "My Dir");
        let after = fs::read(&path).unwrap();
        assert_ne!(after, before, "rm must drop the line");
        assert_eq!(after, b"30 3 d%FF\n99 9 Zo%C3%AB\n");

        let raw = crate::util::str_from_os_ref(OsStr::from_bytes(b"d\xff"));
        directorysizes_keep(&trash, &[raw]);
        assert_eq!(fs::read(&path).unwrap(), b"30 3 d%FF\n");
        directorysizes_keep(&trash, &[]);
        assert!(!path.exists(), "a cache with no lines goes");
        let _ = fs::remove_dir_all(&root);
    }

    /// A status reads a line another tool wrote with little encoding, and
    /// a line whose `.trashinfo` changed since is walked again.
    #[test]
    fn directorysizes_cache_hits_a_minimally_encoded_line() {
        let root = sizes_root("minimal");
        let trash = TrashDir {
            root: root.clone(),
            topdir: None,
        };
        fs::create_dir_all(root.join("files/My Dir")).unwrap();
        let info = root.join("info/My Dir.trashinfo");
        fs::write(
            &info,
            "[Trash Info]\nPath=/orig/My%20Dir\nDeletionDate=2020-01-01T00:00:00\n",
        )
        .unwrap();
        let mtime = info_mtime_secs(&info).unwrap();
        fs::write(
            root.join("directorysizes"),
            format!("999000000 {mtime} My Dir\n"),
        )
        .unwrap();
        assert_eq!(
            directorysizes_cached_size(&trash, "My Dir"),
            Some(999_000_000)
        );
        fs::write(
            root.join("directorysizes"),
            format!("999000000 {} My Dir\n", mtime - 1),
        )
        .unwrap();
        assert_eq!(directorysizes_cached_size(&trash, "My Dir"), None);
        let _ = fs::remove_dir_all(&root);
    }

    /// A `files/` that cannot be searched is not gone. `write_back` keeps
    /// the cached line instead of dropping it.
    #[cfg(unix)]
    #[test]
    fn directorysizes_keeps_a_line_when_files_cannot_be_searched() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            crate::test_skip::skip("root searches a mode 0600 directory; skipping");
            return;
        }
        let root = sizes_root("shut");
        let trash = TrashDir {
            root: root.clone(),
            topdir: None,
        };
        fs::create_dir(trash.files().join("tree")).unwrap();
        fs::write(root.join("directorysizes"), "123 1700000000 tree\n").unwrap();
        struct Open(PathBuf);
        impl Drop for Open {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                let _ = fs::remove_dir_all(self.0.parent().unwrap());
            }
        }
        let _open = Open(trash.files());
        fs::set_permissions(trash.files(), fs::Permissions::from_mode(0o600)).unwrap();
        DirSizes::load(&trash).write_back();
        fs::set_permissions(trash.files(), fs::Permissions::from_mode(0o755)).unwrap();
        let kept = fs::read_to_string(root.join("directorysizes")).unwrap();
        assert!(kept.contains("tree"), "{kept}");
    }

    #[test]
    fn directorysizes_cached_size_hit_and_stale_fallback() {
        let root = std::env::temp_dir().join(format!(
            "rtrash-ds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("files/tree/nested")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        fs::write(root.join("files/tree/nested/blob"), vec![b'x'; 4096]).unwrap();
        let info_path = root.join("info/tree.trashinfo");
        fs::write(
            &info_path,
            "[Trash Info]\nPath=/orig/tree\nDeletionDate=2020-01-01T00:00:00\n",
        )
        .unwrap();
        let mtime = info_mtime_secs(&info_path).unwrap();
        let trash = TrashDir {
            root: root.clone(),
            topdir: None,
        };
        // Write a deliberately huge cached size with matching mtime.
        fs::write(
            root.join("directorysizes"),
            format!("999000000 {mtime} tree\n"),
        )
        .unwrap();
        assert_eq!(
            directorysizes_cached_size(&trash, "tree"),
            Some(999_000_000),
            "valid cache line must be used"
        );
        assert_eq!(
            entry_reclaim_bytes(&trash, "tree"),
            999_000_000 + crate::fastdelete::disk_usage(&info_path)
        );
        // Stale mtime → None → walk.
        fs::write(
            root.join("directorysizes"),
            format!("999000000 {} tree\n", mtime.saturating_sub(99)),
        )
        .unwrap();
        assert_eq!(directorysizes_cached_size(&trash, "tree"), None);
        let walked = entry_reclaim_bytes(&trash, "tree");
        assert!(
            walked < 999_000_000,
            "stale cache must fall back to walk, got {walked}"
        );
        // File entry must not use a directorysizes line even if forged.
        fs::write(root.join("files/onlyfile"), b"hi").unwrap();
        fs::write(
            root.join("info/onlyfile.trashinfo"),
            "[Trash Info]\nPath=/orig/onlyfile\nDeletionDate=2020-01-01T00:00:00\n",
        )
        .unwrap();
        let fmt = info_mtime_secs(&root.join("info/onlyfile.trashinfo")).unwrap();
        fs::write(
            root.join("directorysizes"),
            format!("888000000 {fmt} onlyfile\n"),
        )
        .unwrap();
        assert_eq!(
            directorysizes_cached_size(&trash, "onlyfile"),
            None,
            "file payloads must not use directorysizes"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A trash whose `files/` or `info/` is a symbolic link takes
    /// nothing, as in trash-cli 0.26.9: put fails before it moves the
    /// item, and the folder the link points at stays empty. On a volume
    /// such a trash is skipped, so the item goes to the fallback.
    #[test]
    fn a_symlinked_files_or_info_dir_takes_nothing() {
        let root = std::env::temp_dir().join(format!("rtrash-linkedsub-{}", std::process::id()));
        for sub in ["files", "info"] {
            let _ = fs::remove_dir_all(&root);
            let elsewhere = root.join("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            let td = TrashDir {
                root: root.join("Trash"),
                topdir: None,
            };
            fs::create_dir_all(&td.root).unwrap();
            std::os::unix::fs::symlink(&elsewhere, td.root.join(sub)).unwrap();
            let err = td.ensure().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{sub}");
            assert!(err.to_string().contains("is a symbolic link"), "{err}");
            // It refuses before it makes the other folder.
            assert_eq!(fs::read_dir(&td.root).unwrap().count(), 1, "{sub}");
            assert!(ensure_home(&td).is_err(), "{sub}");
            let item = root.join("item.txt");
            fs::write(&item, b"keep").unwrap();
            let meta = fs::symlink_metadata(&item).unwrap();
            assert!(trash_move(&item, &meta, &td, true).is_err(), "{sub}");
            assert!(item.is_file(), "{sub}");
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{sub}");
            // A volume trash like that is not used; the caller falls back.
            let top = root.join("vol");
            let vt = top.join(format!(".Trash-{}", uid()));
            fs::create_dir_all(&vt).unwrap();
            std::os::unix::fs::symlink(&elsewhere, vt.join(sub)).unwrap();
            assert!(select_on_volume(&top, uid()).is_none(), "{sub}");
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{sub}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A write error other than a name clash ends the put at once, as
    /// trash-cli 0.26.9 stops on EACCES, EPERM, ENOSPC, EDQUOT and EROFS:
    /// only `AlreadyExists` tries the next name. A read-only `info/`
    /// stands in for the rest, which a test cannot cause on demand.
    #[test]
    fn a_write_error_ends_the_put_without_trying_more_names() {
        // Root may write anywhere, so the mode would not refuse it.
        if uid() == 0 {
            return;
        }
        let root = std::env::temp_dir().join(format!("rtrash-infoeacces-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let td = TrashDir {
            root: root.join("Trash"),
            topdir: None,
        };
        td.ensure().unwrap();
        let item = root.join("item.txt");
        fs::write(&item, b"keep").unwrap();
        fs::set_permissions(td.info(), fs::Permissions::from_mode(0o500)).unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let err = trash_move_locked(&item, &meta, &td, true).unwrap_err();
        fs::set_permissions(td.info(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(item.is_file());
        assert_eq!(fs::read_dir(td.info()).unwrap().count(), 0);
        assert_eq!(fs::read_dir(td.files()).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_home_refuses_a_read_only_files_dir() {
        let root = std::env::temp_dir().join(format!("rtrash-homero-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let td = TrashDir {
            root: root.join("Trash"),
            topdir: None,
        };
        ensure_home(&td).unwrap();
        fs::set_permissions(td.files(), fs::Permissions::from_mode(0o555)).unwrap();
        // Root may write anywhere, so only an ordinary user sees the refusal.
        if unsafe { libc::geteuid() } != 0 {
            let err = ensure_home(&td).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert!(
                err.to_string().contains("home trash is not writable"),
                "{err}"
            );
        }
        fs::set_permissions(td.files(), fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A record removal takes a regular file and refuses a folder (with
    /// what is in it) and a link, leaving the link's target too.
    #[test]
    fn remove_record_takes_only_a_regular_file() {
        let root = std::env::temp_dir().join(format!("rtrash-rmrecord-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("d.trashinfo")).unwrap();
        fs::write(root.join("d.trashinfo/inner"), b"x").unwrap();
        fs::write(root.join("target"), b"t").unwrap();
        std::os::unix::fs::symlink(root.join("target"), root.join("s.trashinfo")).unwrap();
        fs::write(root.join("f.trashinfo"), b"[Trash Info]\n").unwrap();
        for name in ["d.trashinfo", "s.trashinfo"] {
            let e = remove_record(&root.join(name)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{name}");
            assert!(root.join(name).symlink_metadata().is_ok(), "{name}");
        }
        assert!(root.join("d.trashinfo/inner").is_file());
        assert_eq!(fs::read(root.join("target")).unwrap(), b"t");
        remove_record(&root.join("f.trashinfo")).unwrap();
        assert!(!root.join("f.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// record_dir_size sizes a trashed directory outside the lock, then
    /// writes its line under it only for the record it sized. A put that
    /// gave the name to another item meanwhile gets no line with the old
    /// size (round 244).
    #[test]
    fn a_dir_size_skips_a_name_taken_during_the_walk() {
        let (root, td) = put_trash("dirsize-retaken");
        let item = root.join("d");
        fs::create_dir(&item).unwrap();
        fs::write(item.join("f"), vec![7u8; 64 * 1024]).unwrap();
        let meta = fs::symlink_metadata(&item).unwrap();
        let name = trash_move_locked(&item, &meta, &td, true).unwrap();
        let (files, info_dir, again) = (td.files(), td.info(), name.clone());
        AFTER_WALK.set(Some(Box::new(move || {
            // Another run takes the item out, and a put gives its name to
            // another, empty directory.
            fs::remove_dir_all(join_name(&files, &again)).unwrap();
            let record = join_info(&info_dir, &again);
            fs::remove_file(&record).unwrap();
            fs::create_dir(join_name(&files, &again)).unwrap();
            let body = info::render_batch(&item, &info::now_local_string(), Some("1-1"));
            fs::write(&record, body).unwrap();
        })));
        record_dir_size(&td, &name);
        let sizes = td.root.join("directorysizes");
        let lines = fs::read_to_string(&sizes).unwrap_or_default();
        assert!(!lines.contains(&name), "{lines}");
        // With nothing in between, the line is written.
        record_dir_size(&td, &name);
        let lines = fs::read_to_string(&sizes).unwrap_or_default();
        assert!(lines.contains(&name), "{lines}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A second blocking lock of a root this thread holds panics in a
    /// debug build and names both call sites, instead of waiting forever;
    /// try_acquire only fails, and the lock is free again once dropped
    /// (round 245).
    #[cfg(debug_assertions)]
    #[test]
    fn a_second_lock_of_a_held_root_panics_instead_of_waiting() {
        let (root, td) = put_trash("relock-panic");
        let (other_root, other) = put_trash("relock-other");
        let held = TrashLock::acquire(&td.root).unwrap();
        // Another root is another lock.
        drop(TrashLock::acquire(&other.root).unwrap());
        assert!(TrashLock::try_acquire(&td.root).is_err());
        // The same root spelled another way is still the same lock file.
        let spelled = td.root.join("files").join("..");
        let again = std::panic::catch_unwind(|| TrashLock::acquire(&spelled).map(drop));
        let payload = again.expect_err("a second lock must panic, not return");
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(msg.contains("already holds the trash lock"), "{msg}");
        assert!(msg.contains("trashdir.rs"), "{msg}");
        drop(held);
        drop(TrashLock::acquire(&td.root).unwrap());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other_root);
    }

    /// The nested btrfs subvolume trash registry writes atomically, drops
    /// duplicates and missing entries, and refuses symlinks, non-trash
    /// paths and group- or world-writable directories.
    #[cfg(target_os = "linux")]
    #[test]
    fn subvol_trash_registry_validates_and_deduplicates_entries() {
        let root = std::env::temp_dir().join(format!("rtrash-subvol-reg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let uid = uid();
        let good = root.join(format!("sub-a/.Trash-{uid}"));
        let stale = root.join(format!("sub-gone/.Trash-{uid}"));
        let bad_mode = root.join(format!("sub-open/.Trash-{uid}"));
        let link_target = root.join("real-trash");
        let sym = root.join(format!("sub-sym/.Trash-{uid}"));
        let not_trash = root.join("plain-dir");
        for d in [&good, &bad_mode, &link_target, &not_trash] {
            fs::create_dir_all(d.join("files")).unwrap();
            fs::create_dir_all(d.join("info")).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(&bad_mode, fs::Permissions::from_mode(0o770)).unwrap();
        fs::create_dir_all(sym.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&link_target, &sym).unwrap();

        let reg = root.join("state/rtrash/subvol-trashes");
        register_subvol_trash_at(&reg, &good).unwrap();
        register_subvol_trash_at(&reg, &good).unwrap();
        assert_eq!(
            parse_subvol_registry(&fs::read_to_string(&reg).unwrap()),
            vec![good.clone()]
        );

        let mixed = format!(
            "# comment\n\nrelative/.Trash-{uid}\n{}\n{}\n{}\n{}\n{}\n",
            stale.display(),
            bad_mode.display(),
            sym.display(),
            not_trash.display(),
            good.display()
        );
        fs::write(&reg, mixed).unwrap();
        assert_eq!(
            registered_subvol_trashes_from(&reg, uid),
            vec![good.clone()]
        );

        // A later registration prunes missing entries.
        let good2 = root.join(format!("sub-b/.Trash-{uid}"));
        fs::create_dir_all(good2.join("files")).unwrap();
        fs::create_dir_all(good2.join("info")).unwrap();
        fs::set_permissions(&good2, fs::Permissions::from_mode(0o700)).unwrap();
        register_subvol_trash_at(&reg, &good2).unwrap();
        let after = parse_subvol_registry(&fs::read_to_string(&reg).unwrap());
        assert!(after.contains(&good));
        assert!(after.contains(&good2));
        assert!(!after.contains(&stale));
        let _ = fs::remove_dir_all(&root);
    }
}
