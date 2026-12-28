//! Opt-in mpifileutils `drm` backend for permanently deleting a directory
//! payload.
//!
//! Off unless [`arm`] is called because `empty` or `rm` was given `--drm`
//! or `RTRASH_DRM` asks, and `drm` is on `PATH`.
//! The child changes to the held `files/` descriptor and the command is
//! `drm -- NAME`, one path component, with no shell.
//! Only a real directory that is a direct child of a trash `files/`
//! directory is handed over.
//! A plain file, a symbolic link and a btrfs subvolume root stay on the
//! native deleter.
//! A missing `drm` warns once and does not name the payload.
//! A non-zero exit, a signal, or a path left behind is reported on that
//! path.
//! The native deleter then moves that directory into a quarantine directory
//! held open inside the trash.
//! A descriptor that is no longer inside that trash is not used.
//! It unlinks the quarantined name only after `fstatat` matches `fstat`
//! of the pin, and the pin stays open across that `unlinkat`.
//! Linux unlinks that name, which narrows the race window and does not
//! close it.
//! Children are unlinked from a second descriptor opened on the pin.
//! On Linux that pin is `O_PATH` and cannot list.
//! On macOS and FreeBSD a directory the read-only open denies is held
//! with `O_SEARCH` when it has search permission, so `fchmod` can add
//! the write bit.
//! A mode 000 directory has no search bit and is not held.
//! A link count that does not drop is not a successful delete,
//! and a drop does not show that this unlink removed the pin.
//! On macOS a removed directory can keep its link count.
//! That directory counts as removed when it lists nothing, not even
//! `.` and `..`, and the later stat still sees the pin.
//! Linux keeps the link-count drop.
//! The command keeps the record when the link-count check does not pass.
//! A different file at the check stays in the quarantine directory.
//! Only the pinned inode is moved back onto the payload name.
//! A name that is already gone keeps its record and is reported as gone.
//! After `drm` exits 0, a missing name is the removal only when the
//! pinned inode has no name left.
//!
//! Those descriptors are the trash root, opened `O_DIRECTORY|O_NOFOLLOW`,
//! and `files/` and `info/` opened from it with `openat` the same way.
//! Their device and inode are recorded then.
//! Record unlinks, history and lock writes, and the native fallback use
//! those descriptors.
//! The re-check of the trash directory is an `lstat` of the path recorded
//! at open, so a symlink left at that name is seen and not followed.
//! A symlink `drm` leaves under `files/` or `info/` is not followed either.
//!
//! When `drm` returns, the trash directory, `files/` and `info/` are
//! stated again.
//! A symlink or a different directory stops the trash: the command exits 1,
//! and no further delete or write runs.
//! One mutex per trash root covers the check, the spawn and the re-check,
//! so an age empty that deletes siblings in parallel cannot hand the next
//! payload to `drm` after the first has swapped a directory.
//!
//! With `--refuse-in-use` the payload is not handed over.
//! A dry run never reaches a delete, so it never runs `drm`.
//! Before the command, [`crate::safe_walk::check_tree_at`] classifies the
//! payload through the held `files/` descriptor and unlinks nothing.
//! A tree it refuses is not handed over: one line names the path and the
//! error, and the native deleter finishes the job.
//! A mount can appear inside the payload after that check and before
//! `drm` runs; that window stays open.
//! The Finder Trash cannot pin a payload this way, so `--drm` is refused
//! there.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

static ARMED: AtomicBool = AtomicBool::new(false);
static PROG: std::sync::OnceLock<String> = std::sync::OnceLock::new();

struct Maps {
    by_id: std::collections::HashMap<(u64, u64), Arc<Gate>>,
    by_path: std::collections::HashMap<PathBuf, Arc<Gate>>,
}

static GATES: LazyLock<Mutex<Maps>> = LazyLock::new(|| {
    Mutex::new(Maps {
        by_id: std::collections::HashMap::new(),
        by_path: std::collections::HashMap::new(),
    })
});

/// Whether `flag` (`--drm`) or `env` (`RTRASH_DRM`) asks for drm.
/// `Err` carries an unrecognized value; the caller warns and stays off.
pub fn wants(flag: bool, env: Option<&str>) -> Result<bool, String> {
    if flag {
        return Ok(true);
    }
    let Some(raw) = env else {
        return Ok(false);
    };
    let v = raw.trim().to_ascii_lowercase();
    if v.is_empty() || matches!(v.as_str(), "0" | "off" | "no" | "false" | "never") {
        return Ok(false);
    }
    if matches!(v.as_str(), "1" | "on" | "yes" | "true" | "always") {
        return Ok(true);
    }
    Err(raw.trim().to_string())
}

/// Whether this command asked for drm, before [`arm`] warns about a
/// missing binary. The Finder Trash uses this to refuse the option.
pub fn asked(flag: bool) -> bool {
    let env = std::env::var_os("RTRASH_DRM").map(|v| v.to_string_lossy().into_owned());
    matches!(wants(flag, env.as_deref()), Ok(true))
}

/// Remember that this process asked for drm. A missing `drm` warns once
/// and every later delete stays on the native deleter.
pub fn arm(prog: &str, flag: bool) {
    let env = std::env::var_os("RTRASH_DRM").map(|v| v.to_string_lossy().into_owned());
    match wants(flag, env.as_deref()) {
        Ok(false) => {}
        Ok(true) => {
            let _ = PROG.set(prog.to_string());
            ARMED.store(true, Ordering::Relaxed);
            if drm_bin().is_none() {
                eprintln!(
                    "{prog}: drm was requested but drm is not on PATH; using the native deleter"
                );
            }
        }
        Err(bad) => eprintln!(
            "{prog}: ignoring RTRASH_DRM='{bad}' (want 1, on, yes, true or always; drm stays off)"
        ),
    }
}

/// Turn drm off and drop the held directories. A command never calls this.
/// An in-process test that [`arm`]s uses it to restore the process, in
/// debug and release builds alike.
pub fn disarm() {
    ARMED.store(false, Ordering::Relaxed);
    release();
}

/// Drop every held quarantine. `std::process::exit` skips `Drop`, so the
/// command calls this on the way out. An empty quarantine is removed. One
/// that still holds an inode stays, with that inode.
pub fn release() {
    let mut map = GATES.lock().unwrap_or_else(|e| e.into_inner());
    map.by_id.clear();
    map.by_path.clear();
}

pub fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

fn prog() -> &'static str {
    PROG.get().map(String::as_str).unwrap_or("rtrash")
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `name` on `path_var`. A relative PATH entry is skipped, so the binary
/// does not depend on the working directory.
pub fn which(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var?) {
        if !dir.is_absolute() {
            continue;
        }
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn drm_bin() -> Option<PathBuf> {
    which("drm", std::env::var_os("PATH").as_deref())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Id {
    dev: u64,
    ino: u64,
}

fn id_of(fd: libc::c_int) -> io::Result<Id> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat(2) on an open descriptor.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Id {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    })
}

fn link_count(fd: libc::c_int) -> io::Result<u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat(2) of an open descriptor.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.st_nlink as u64)
}

/// True when the held open failed and the caller may stat the name.
/// A denied open is one case.
/// A symlink is the other.
/// FreeBSD `O_NOFOLLOW` returns `EMLINK` for a symlink.
/// macOS and Linux return `ELOOP`.
fn hold_not_opened(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    let code = err.raw_os_error();
    if code == Some(libc::ELOOP) {
        return true;
    }
    cfg!(target_os = "freebsd") && code == Some(libc::EMLINK)
}

#[allow(clippy::unnecessary_cast)]
fn stated(dir: libc::c_int, name: &CStr) -> io::Result<(Id, libc::mode_t)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstatat(2) with AT_SYMLINK_NOFOLLOW. `name` is NUL-terminated.
    let rc = unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        Id {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        },
        // `mode_t` is `u16` on macOS and FreeBSD. The mask stays in that
        // type, then the compare uses the same constants.
        st.st_mode as libc::mode_t,
    ))
}

fn kind(mode: libc::mode_t) -> libc::mode_t {
    mode & libc::S_IFMT
}

fn is_lnk(mode: libc::mode_t) -> bool {
    kind(mode) == libc::S_IFLNK
}

fn is_dir(mode: libc::mode_t) -> bool {
    kind(mode) == libc::S_IFDIR
}

fn is_reg(mode: libc::mode_t) -> bool {
    kind(mode) == libc::S_IFREG
}

fn cstring(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

fn open_dir_path(path: &Path) -> io::Result<OwnedFd> {
    let c = cstring(path.as_os_str())?;
    // SAFETY: open(2) on a NUL-terminated path. O_NOFOLLOW applies to the
    // last component. The descriptor is owned below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_dir_at(dir: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: openat(2). O_NOFOLLOW applies to `name` in `dir`.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn changed(root: &Path, which: &str, why: &str) -> io::Error {
    let shown = crate::util::err_path(&root.join(which));
    io::Error::other(format!("'{shown}' changed while drm ran: {why}"))
}

fn changed_root(root: &Path, why: &str) -> io::Error {
    let shown = crate::util::err_path(root);
    io::Error::other(format!("'{shown}' changed while drm ran: {why}"))
}

fn changed_payload(root: &Path, name: &OsStr, why: &str) -> io::Error {
    let shown = crate::util::err_path(&root.join("files").join(name));
    io::Error::other(format!("'{shown}' changed while drm ran: {why}"))
}

/// The payload could not be opened, before drm starts.
/// This is not a change of files/ while drm ran.
/// The name is shown through [`crate::util::err_path`].
fn open_failed(root: &Path, name: &OsStr, err: &io::Error) -> io::Error {
    let shown = crate::util::err_path(&root.join("files").join(name));
    io::Error::other(format!("'{shown}' could not be opened: {err}"))
}

/// The name was already gone when drm was about to start. That is not
/// the same sentence as a name drm itself removed.
fn gone_before(root: &Path, name: &OsStr) -> io::Error {
    let shown = crate::util::err_path(&root.join("files").join(name));
    io::Error::other(format!("'{shown}' was gone before drm ran"))
}

/// The native delete found the name already gone. That is the same fact
/// as [`gone_before`], without claiming the name disappeared before drm
/// when drm had already been started.
fn was_gone(root: &Path, name: &OsStr) -> io::Error {
    let shown = crate::util::err_path(&root.join("files").join(name));
    io::Error::other(format!("'{shown}' was gone"))
}

fn anchor_refused(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::InvalidInput || err.to_string().contains("cannot anchor drm")
}

/// What [`Hold::stage`] decided for one payload.
enum After {
    /// `drm` exited 0, the name is gone, and the pinned inode has no name left.
    /// The record may follow.
    /// A renamed inode is not this.
    Gone,
    /// Delete it through [`remove_pinned`], which moves the name into the
    /// quarantine directory and deletes it there only when the inode matches.
    /// `None` is not a successful delete: the name was already gone, or the
    /// path is not a payload. The bool is whether drm was started. A name
    /// that disappears before that start is not reported as a change during
    /// drm.
    Native(Option<Id>, bool),
}

/// A directory the full empty still has to remove, with the inode pinned
/// before any `drm` ran.
pub(crate) struct PayloadPin {
    pub(crate) name: OsString,
    id: Id,
    /// Whether drm was started for this payload before the native delete.
    spawned: bool,
}

/// One counted payload an age empty re-checks under the gate, before any
/// `drm` runs. `id` is `None` when the count had no inode for the name.
pub(crate) struct Counted {
    pub(crate) name: OsString,
    pub(crate) id: Option<(u64, u64)>,
}

/// What [`purge_directories`] did. `gone` are names `drm` itself removed.
/// `pins` still need [`commit_pins`]. A stopped trash leaves both as they
/// were when it stopped.
pub(crate) struct Purge {
    pub(crate) removed: u64,
    pub(crate) failed: Vec<(PathBuf, io::Error)>,
    pub(crate) stopped: bool,
    pub(crate) pins: Vec<PayloadPin>,
    pub(crate) gone: Vec<OsString>,
}

fn no_purge() -> Purge {
    Purge {
        removed: 0,
        failed: Vec::new(),
        stopped: false,
        pins: Vec::new(),
        gone: Vec::new(),
    }
}

struct Quarantine {
    fd: OwnedFd,
    name: CString,
}

struct Hold {
    root_path: PathBuf,
    root: OwnedFd,
    files: OwnedFd,
    info: OwnedFd,
    files_id: Id,
    info_id: Id,
    stopped: Option<String>,
    /// Inodes taken under this gate before any spawn.
    expected: HashMap<OsString, Id>,
    /// Names that were already gone, or already a different inode, when
    /// those pins were taken. Staging them is not a successful delete.
    refused: HashMap<OsString, String>,
    quarantine: Option<Quarantine>,
    /// Descriptors opened at the pin and held until the quarantined name
    /// is unlinked. The later checks read these, not a saved inode.
    pinned: HashMap<OsString, OwnedFd>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let Some(q) = self.quarantine.take() else {
            return;
        };
        // Remove the scratch directory only when the name is still the
        // inode this fd holds. An empty directory swapped on before this
        // check is left. The check and the unlink are not one step.
        // Linux unlinks that name, which narrows the race window and does
        // not close it. A swap after the check can remove an empty directory
        // then at the name, and that removal is not reported. A non-empty
        // directory stays, because AT_REMOVEDIR fails.
        let Ok(held) = id_of(q.fd.as_raw_fd()) else {
            return;
        };
        match stated(self.root.as_raw_fd(), &q.name) {
            Ok((id, _)) if id == held => {
                // SAFETY: unlinkat(2) of the quarantine directory this fd holds.
                unsafe {
                    libc::unlinkat(self.root.as_raw_fd(), q.name.as_ptr(), libc::AT_REMOVEDIR);
                }
            }
            Ok(_) => {
                let shown = crate::util::err_path(
                    &self.root_path.join(OsStr::from_bytes(q.name.to_bytes())),
                );
                eprintln!(
                    "{}: left '{shown}': it is not the quarantine directory",
                    prog()
                );
            }
            Err(_) => {}
        }
    }
}

struct Gate {
    inner: Mutex<Hold>,
}

impl Hold {
    fn frozen(&self) -> bool {
        self.stopped.is_some()
    }

    fn stop_error(&self) -> io::Error {
        io::Error::other(
            self.stopped
                .clone()
                .unwrap_or_else(|| "drm stopped".to_string()),
        )
    }

    fn stop(&mut self, err: io::Error) {
        if self.stopped.is_none() {
            self.stopped = Some(err.to_string());
        }
    }

    fn look(&self, which: &str, want: Id) -> io::Result<()> {
        let name = CString::new(which).expect("files and info have no NUL");
        match stated(self.root.as_raw_fd(), &name) {
            Ok((_, mode)) if is_lnk(mode) => {
                Err(changed(&self.root_path, which, "it is a symbolic link"))
            }
            Ok((id, _)) if id != want => Err(changed(
                &self.root_path,
                which,
                "it is a different directory",
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(changed(&self.root_path, which, &e.to_string())),
        }
    }

    fn root_still(&self) -> io::Result<()> {
        let c = cstring(self.root_path.as_os_str())?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: lstat(2) of the path recorded when the root was opened.
        // The last component is not followed, so a symlink left there is
        // visible. Intermediates may be symlinks, as on `/tmp`.
        if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
            return Err(changed_root(
                &self.root_path,
                &io::Error::last_os_error().to_string(),
            ));
        }
        if is_lnk(st.st_mode as libc::mode_t) {
            return Err(changed_root(&self.root_path, "it is a symbolic link"));
        }
        let now = Id {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        };
        let held = id_of(self.root.as_raw_fd())?;
        if now != held {
            return Err(changed_root(&self.root_path, "it is a different directory"));
        }
        Ok(())
    }

    fn recheck(&self) -> io::Result<()> {
        self.look("files", self.files_id)?;
        self.look("info", self.info_id)?;
        self.root_still()?;
        Ok(())
    }

    fn missing(&self, name: &OsStr) -> bool {
        let Ok(c) = cstring(name) else {
            return false;
        };
        matches!(
            stated(self.files.as_raw_fd(), &c),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        )
    }

    /// The pin's link count, or why it could not be read.
    /// `None` means this name has no held descriptor.
    fn pin_links(&self, name: &OsStr) -> Option<io::Result<u64>> {
        self.pinned.get(name).map(|pin| link_count(pin.as_raw_fd()))
    }

    /// `Gone` only when the pinned inode has no name left.
    /// A missing name is not a removal while that inode is still linked.
    /// On macOS a removed directory can keep its link count and list nothing.
    /// No held pin is not a removal either.
    fn gone_if_unlinked(&self, name: &OsStr) -> io::Result<After> {
        let unlisted = self.pinned.get(name).is_some_and(directory_unlisted);
        match self.pin_links(name) {
            Some(Ok(n)) if unnamed(n, unlisted) => Ok(After::Gone),
            Some(Ok(_)) => Err(changed_payload(
                &self.root_path,
                name,
                "the name is gone but the inode is still linked",
            )),
            Some(Err(e)) => Err(changed_payload(
                &self.root_path,
                name,
                &format!("the pinned inode could not be read: {e}"),
            )),
            None => Err(changed_payload(
                &self.root_path,
                name,
                "the name is gone but the inode is not held",
            )),
        }
    }

    /// Inodes of the payloads `take` accepts, read under the gate before
    /// any spawn. fstatat does not need the search bit, so a mode 000
    /// directory is included. A name that is already gone is the second
    /// vector: staging it later is not a successful delete.
    fn payload_ids(
        &mut self,
        names: &[OsString],
        take: &impl Fn(&OsStr) -> bool,
    ) -> (Vec<PayloadPin>, Vec<OsString>) {
        let mut pins = Vec::new();
        let mut missing = Vec::new();
        for name in names {
            if !take(name) {
                continue;
            }
            let Ok(c) = cstring(name) else {
                missing.push(name.clone());
                continue;
            };
            match stated(self.files.as_raw_fd(), &c) {
                Ok((id, _)) => {
                    self.hold_pin(name, id);
                    pins.push(PayloadPin {
                        name: name.clone(),
                        id,
                        spawned: false,
                    });
                }
                Err(_) => missing.push(name.clone()),
            }
        }
        (pins, missing)
    }

    /// Open `name` and keep the descriptor until the quarantined name is
    /// unlinked. The later checks read this descriptor, not a saved inode.
    fn hold_pin(&mut self, name: &OsStr, id: Id) {
        if self.pinned.contains_key(name) {
            return;
        }
        let Ok(c) = cstring(name) else {
            return;
        };
        let Ok(fd) = open_held(self.files.as_raw_fd(), &c) else {
            return;
        };
        let Ok(now) = id_of(fd.as_raw_fd()) else {
            return;
        };
        if now == id {
            self.pinned.insert(name.to_os_string(), fd);
        }
    }

    /// The inode of `name`, taken under the gate before any test hook and
    /// before drm. A name that is already gone is not a removal.
    fn pin_unnoted(&mut self, name: &OsStr) -> io::Result<Id> {
        if let Some(id) = self.expected.get(name).copied() {
            self.hold_pin(name, id);
            return Ok(id);
        }
        let c = cstring(name)?;
        match open_held(self.files.as_raw_fd(), &c) {
            Ok(fd) => {
                let id = id_of(fd.as_raw_fd())?;
                self.expected.insert(name.to_os_string(), id);
                self.pinned.insert(name.to_os_string(), fd);
                Ok(id)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(gone_before(&self.root_path, name))
            }
            Err(e) if hold_not_opened(&e) => match stated(self.files.as_raw_fd(), &c) {
                Ok((id, _)) => {
                    self.expected.insert(name.to_os_string(), id);
                    Ok(id)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    Err(gone_before(&self.root_path, name))
                }
                Err(e) => Err(changed_payload(&self.root_path, name, &e.to_string())),
            },
            Err(e) => Err(changed_payload(&self.root_path, name, &e.to_string())),
        }
    }

    /// Classify, spawn and re-check. The caller holds this trash's mutex.
    /// `expect`, when set, is the inode seen before any spawn in this
    /// empty. A different inode is not handed to drm and is not deleted.
    fn stage(&mut self, path: &Path, expect: Option<Id>) -> io::Result<After> {
        if self.frozen() {
            return Err(self.stop_error());
        }
        if let Err(e) = self.recheck() {
            self.stop(e);
            return Err(self.stop_error());
        }
        let Some(name) = single_component(path) else {
            return Err(io::Error::other("payload has no single-component name"));
        };
        #[cfg(debug_assertions)]
        before_open_swap(name);
        let name_c = cstring(name)?;
        // The inode check is under the gate, before drm and before any delete.
        let pinned = match stated(self.files.as_raw_fd(), &name_c) {
            Ok((id, mode)) => {
                if let Some(want) = expect {
                    if id != want {
                        // One payload's mismatch leaves the rest of the trash
                        // to be decided on its own.
                        return Err(changed_payload(
                            &self.root_path,
                            name,
                            "it is a different file",
                        ));
                    }
                }
                if is_lnk(mode) || !is_dir(mode) {
                    return Ok(After::Native(Some(id), false));
                }
                id
            }
            // Gone before drm starts. Not a removal: the record stays.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(gone_before(&self.root_path, name));
            }
            Err(e) => {
                return Err(changed_payload(&self.root_path, name, &e.to_string()));
            }
        };
        #[cfg(debug_assertions)]
        after_stage_stat(name);
        let child = match open_dir_at(self.files.as_raw_fd(), &name_c) {
            Ok(fd) => fd,
            // The read-only open failed.
            // The pin was taken earlier.
            // Linux holds mode 000 with O_PATH and removes it.
            // macOS and FreeBSD hold a directory with O_SEARCH when it
            // has search permission, and that remove proceeds.
            // Mode 000 has no search bit, so it is not held.
            // The remove then reports permission denied and leaves it.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Ok(After::Native(Some(pinned), false));
            }
            Err(e) => {
                self.stop(open_failed(&self.root_path, name, &e));
                return Err(self.stop_error());
            }
        };
        let id = id_of(child.as_raw_fd())?;
        if id != pinned {
            return Err(changed_payload(
                &self.root_path,
                name,
                "it is a different file",
            ));
        }
        self.same_child(&name_c, id)?;
        if self.subvolume(child.as_raw_fd(), id) {
            return Ok(After::Native(Some(id), false));
        }
        let Some(bin) = drm_bin() else {
            return Ok(After::Native(Some(id), false));
        };
        let shown = self.root_path.join("files").join(name);
        if let Err(e) = crate::safe_walk::check_tree_at(self.files.as_raw_fd(), name, &shown) {
            eprintln!(
                "{}: not handing '{}' to drm: {e}",
                prog(),
                crate::util::err_path(&shown)
            );
            return Ok(After::Native(Some(id), false));
        }
        let status = spawn_anchored(&bin, self.files.as_raw_fd(), &name_c, id);
        // This descriptor can close once drm has returned. The pin
        // descriptor, opened before the spawn, stays open until the
        // quarantined name is unlinked.
        let decided = self.finish(name, id, status);
        drop(child);
        decided
    }

    fn same_child(&self, name: &CStr, id: Id) -> io::Result<()> {
        match stated(self.files.as_raw_fd(), name) {
            Ok((_, mode)) if is_lnk(mode) => Err(changed(
                &self.root_path,
                "files",
                "the payload is a symbolic link",
            )),
            Ok((now, _)) if now != id => Err(changed(
                &self.root_path,
                "files",
                "the payload is a different directory",
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(changed(&self.root_path, "files", &e.to_string())),
        }
    }

    fn subvolume(&self, fd: libc::c_int, id: Id) -> bool {
        crate::fastdelete::is_btrfs_fd(fd) && id.ino == crate::fastdelete::BTRFS_FIRST_FREE_OBJECTID
    }

    /// Re-check after `drm` and decide. `Err` means delete nothing further.
    fn finish(
        &mut self,
        name: &OsStr,
        pinned: Id,
        status: io::Result<ExitStatus>,
    ) -> io::Result<After> {
        if let Err(e) = self.recheck() {
            self.stop(e);
            // The payload is already gone only when the held pin has no name left.
            // A missing name is not enough, and a renamed inode is still linked.
            // On macOS a removed directory can keep its link count and list nothing.
            // While the trash is stopped, drop_record keeps the record.
            return if self.missing(name) {
                self.gone_if_unlinked(name)
            } else {
                Err(self.stop_error())
            };
        }
        let status = match status {
            Ok(s) => s,
            Err(e) if anchor_refused(&e) => {
                self.stop(e);
                return Err(self.stop_error());
            }
            Err(e) => {
                eprintln!(
                    "{}: drm on '{}': cannot spawn '{}': {e}; falling back to native delete",
                    prog(),
                    crate::util::err_path(&self.root_path.join("files").join(name)),
                    crate::util::err_path(&drm_bin().unwrap_or_else(|| PathBuf::from("drm")))
                );
                return self.native_if_same(name, pinned);
            }
        };
        let shown = self.root_path.join("files").join(name);
        if !status.success() {
            self.same_payload(name, pinned)?;
            eprintln!(
                "{}: drm on '{}': drm failed with {}; falling back to native delete",
                prog(),
                crate::util::err_path(&shown),
                describe_status(&status)
            );
            #[cfg(debug_assertions)]
            on_fallback();
            return Ok(After::Native(Some(pinned), true));
        }
        // A missing name is a removal only when the pin has no name left.
        if self.missing(name) {
            return self.gone_if_unlinked(name);
        }
        self.same_payload(name, pinned)?;
        eprintln!(
            "{}: drm on '{}': drm exited with status 0 but the path still exists; \
             falling back to native delete",
            prog(),
            crate::util::err_path(&shown)
        );
        #[cfg(debug_assertions)]
        on_fallback();
        Ok(After::Native(Some(pinned), true))
    }

    /// The native deleter may remove `name` only when it is still the
    /// directory opened before drm. A different inode is this item's
    /// error. The rest of the trash is still decided. Reaching here means
    /// the spawn did not start drm.
    fn native_if_same(&self, name: &OsStr, pinned: Id) -> io::Result<After> {
        self.same_payload(name, pinned)?;
        Ok(After::Native(Some(pinned), false))
    }

    fn same_payload(&self, name: &OsStr, pinned: Id) -> io::Result<()> {
        let c = cstring(name)?;
        match stated(self.files.as_raw_fd(), &c) {
            Ok((now, _)) if now == pinned => Ok(()),
            Ok(_) => Err(changed_payload(
                &self.root_path,
                name,
                "it is a different file",
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(was_gone(&self.root_path, name)),
            Err(e) => Err(changed_payload(&self.root_path, name, &e.to_string())),
        }
    }
}

fn single_component(path: &Path) -> Option<&OsStr> {
    let name = path.file_name()?;
    if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
        return None;
    }
    Some(name)
}

/// A pipe the child can write one byte into. Linux and FreeBSD get
/// `pipe2` with `O_CLOEXEC`. macOS has no `pipe2` in this libc, so the
/// ends are marked close-on-exec after `pipe`.
fn anchor_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: pipe2(2) with O_CLOEXEC. The ends are owned below.
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: pipe(2), then F_SETFD FD_CLOEXEC on each end.
        if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in ends {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(ends[0]);
                    libc::close(ends[1]);
                }
                return Err(err);
            }
        }
    }
    // SAFETY: both descriptors came from the pipe just above and are not
    // owned yet.
    Ok((unsafe { OwnedFd::from_raw_fd(ends[0]) }, unsafe {
        OwnedFd::from_raw_fd(ends[1])
    }))
}

/// One byte on the pipe from the child: `fchdir` failed, or the name
/// no longer matches. `pre_exec` keeps only an errno, so the sentence
/// is chosen here, in the parent.
const ANCHOR_CHDIR: u8 = 1;
const ANCHOR_CHANGED: u8 = 2;

/// Run `drm -- NAME` with the working directory set to the held `files/`
/// descriptor. `NAME` is checked again after that `fchdir`. A mismatch
/// does not exec drm.
fn spawn_anchored(
    bin: &Path,
    files_fd: libc::c_int,
    name: &CStr,
    id: Id,
) -> io::Result<ExitStatus> {
    #[cfg(debug_assertions)]
    before_anchor_swap();
    let (read_end, write_end) = anchor_pipe()?;
    let write_fd = write_end.as_raw_fd();
    let owned = name.to_owned();
    let mut cmd = Command::new(bin);
    cmd.arg("--")
        .arg(OsStr::from_bytes(name.to_bytes()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // SAFETY: the closure runs in the forked child, before exec. It calls
    // `fchdir`, `fstatat` and `write` of one byte, which are
    // async-signal-safe, then returns an errno. The sentence is rebuilt
    // in the parent from that byte.
    unsafe {
        cmd.pre_exec(move || {
            let code = anchor_code(files_fd, &owned, id);
            if code == 0 {
                return Ok(());
            }
            let byte = [code];
            libc::write(write_fd, byte.as_ptr().cast(), 1);
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        });
    }
    let status = cmd.status();
    drop(write_end);
    if let Some(msg) = anchor_note(read_end.as_raw_fd()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
    }
    status
}

/// `0` when drm may run. `ANCHOR_CHDIR` or `ANCHOR_CHANGED` otherwise.
/// Allocates nothing: the parent maps the byte to a sentence.
fn anchor_code(files_fd: libc::c_int, name: &CStr, id: Id) -> u8 {
    // SAFETY: fchdir(2) onto the files/ descriptor opened before drm.
    if unsafe { libc::fchdir(files_fd) } != 0 {
        return ANCHOR_CHDIR;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstatat(2) of the one component, without following a symlink.
    if unsafe {
        libc::fstatat(
            libc::AT_FDCWD,
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return ANCHOR_CHANGED;
    }
    let now = Id {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    };
    if is_lnk(st.st_mode as libc::mode_t) || now != id {
        return ANCHOR_CHANGED;
    }
    0
}

fn anchor_note(fd: libc::c_int) -> Option<&'static str> {
    let mut byte = [0u8; 1];
    // SAFETY: read(2) of the one byte the child wrote, after its write
    // end has been closed.
    let n = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
    if n != 1 {
        return None;
    }
    match byte[0] {
        ANCHOR_CHDIR => Some("cannot anchor drm on the held directory"),
        ANCHOR_CHANGED => Some("payload changed before drm"),
        _ => None,
    }
}

/// Debug-only: a test swaps the payload name after it was pinned and
/// before drm's directory change. Release builds have no such seam.
#[cfg(debug_assertions)]
fn before_anchor_swap() {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_ANCHOR") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Run a test command just before the payload directory is opened, so a
/// swap lands between the early pin and `openat`.
#[cfg(debug_assertions)]
fn before_open_swap(name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_OPEN") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_OPEN_NAME", name)
        .status();
}

/// Run a test command after the staging stat and before the payload is opened.
/// A swap here makes that open fail.
#[cfg(debug_assertions)]
fn after_stage_stat(name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_STAGE_STAT") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_OPEN_NAME", name)
        .status();
}

/// Run a test command after the fallback line is printed and before the
/// pinned delete. A swap here has to be seen by [`remove_pinned`].
#[cfg(debug_assertions)]
fn on_fallback() {
    let Ok(script) = std::env::var("RTRASH_TEST_ON_FALLBACK") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Run a test command after the payload has been moved into the quarantine
/// directory and before that inode is checked. The pin descriptor is still
/// open, so a new directory cannot reuse it. A swap here has to miss the
/// pin, and the bytes must stay.
#[cfg(debug_assertions)]
fn in_quarantine(dir: &Path, name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_IN_QUARANTINE") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Run a test command after the authorizing stat and before the link
/// count. A swap here removes whatever inode is then at the capture name.
/// The count is taken after this hook. A count that does not drop is not
/// success. A drop does not show that the later unlink removed the pin.
#[cfg(debug_assertions)]
fn at_unlink(dir: &Path, name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_AT_UNLINK") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Run a test command after the link count and before the stat that
/// asks whether the name is still the pin. A file or a directory planted
/// here sits between those two reads. A drop in the count does not show
/// it was ours.
#[cfg(debug_assertions)]
fn after_count(dir: &Path, name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_COUNT") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Run a test command after the stat that sees the pin and before
/// `unlinkat`. That stat has already passed. A name planted here is the
/// one the unlink removes. The link count is what rejects it when the
/// count does not drop.
#[cfg(debug_assertions)]
fn after_still(dir: &Path, name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_STILL") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Run a test command immediately before the stat that authorizes
/// unlinking the quarantined name. The pin descriptor is still open, so
/// a directory created here cannot reuse that inode.
#[cfg(debug_assertions)]
fn before_unlink(dir: &Path, name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_UNLINK") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Run a test command after `linkat` and before the source is checked.
/// Replacing the source here leaves the new link.
/// That link may be the pin's last name.
#[cfg(all(debug_assertions, not(target_os = "macos")))]
fn after_linkat() {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_LINKAT") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Run a test command after the source check and before the link count.
/// A file planted here is the name that gets unlinked. A count that does
/// not drop is not success. A drop does not show the source was the pin.
#[cfg(all(debug_assertions, not(target_os = "macos")))]
fn after_link() {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_LINK") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Run a test command after the source link count and before the stat
/// that asks whether that name is still the pin. A drop in the count
/// does not show the planted file was ours.
#[cfg(all(debug_assertions, not(target_os = "macos")))]
fn after_link_count() {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_LINK_COUNT") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Run a test command after the source stat and before the source
/// `unlinkat`. That stat has already passed. A file planted here is the
/// name that is unlinked. The link count is what rejects it when the
/// count does not drop.
#[cfg(all(debug_assertions, not(target_os = "macos")))]
fn after_link_still() {
    let Ok(script) = std::env::var("RTRASH_TEST_AFTER_LINK_STILL") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh").arg("-c").arg(script).status();
}

/// Debug builds can force the link/renameat fallback on Linux, where
/// `renameat2` normally exists, so the tests cover that path.
#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "android")))]
fn link_fallback_forced() -> bool {
    std::env::var_os("RTRASH_TEST_LINK_FALLBACK").is_some_and(|v| !v.is_empty())
}

/// Run a test command immediately before the capture rename. A stall here
/// is the window in which a racer used to recycle the payload inode.
#[cfg(debug_assertions)]
fn before_rename(files: &Path, payload: &OsStr, dir: &Path, captured: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_RENAME") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_RENAME_DIR", files)
        .env("RTRASH_RENAME_NAME", payload)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", captured)
        .status();
}

/// Run a test command after a mode 000 directory was stated and before
/// its mode is changed. A symlink planted here must not be chmod'd.
#[cfg(debug_assertions)]
fn before_chmod(name: &OsStr) {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_CHMOD") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_CHMOD_NAME", name)
        .status();
}

fn quarantine_component() -> OsString {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    OsString::from(format!(".rtrash-q-{}-{n}", std::process::id()))
}

fn captured_component() -> OsString {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    // Inside the quarantine directory, so this is not a payload name.
    OsString::from(format!("i{}-{n}", std::process::id()))
}

/// Open `name` without following a symlink.
/// On Linux `O_PATH` holds the inode, including a mode 000 directory.
/// Elsewhere a file, a fifo or a device is read-only, non-blocking, and not a controlling terminal.
/// `O_NONBLOCK` keeps a fifo from blocking this call.
/// `O_NOCTTY` keeps a tty device from becoming the controlling terminal.
/// On macOS and FreeBSD a directory that read-only open denies is opened with `O_SEARCH`.
/// Search permission is enough, so mode 0100 and mode 0300 are held and `fchmod` can widen them.
/// A mode 000 directory has no search bit, so that open fails and the caller leaves the mode alone.
fn open_held(dir: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    match open_raw(dir, name, file_hold_flags()) {
        Ok(fd) => Ok(fd),
        Err(e) => open_search_or(dir, name, e),
    }
}

fn open_raw(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: openat(2) of one component.
    // The flags carry O_NOFOLLOW.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Flags for a file, a fifo or a device, and for a directory that can be read.
/// On Linux and Android this is `O_PATH`, which also pins a directory of any mode.
/// macOS has no `O_PATH`.
/// FreeBSD has it, and this open does not use it.
/// `fchmod` on an `O_PATH` descriptor is `EBADF`.
/// A directory held that way cannot be widened.
fn file_hold_flags() -> libc::c_int {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY
    }
}

/// `O_SEARCH` holds a macOS or FreeBSD directory that has search but not read.
/// `fchmod` works on that descriptor, which is how the write bit is added.
/// `O_PATH` would not, so a directory is not held that way.
/// On macOS `O_SEARCH` is already `O_EXEC` with `O_DIRECTORY`.
/// On FreeBSD `O_SEARCH` is `O_EXEC`, so `O_DIRECTORY` is set once here.
/// A name replaced by a non-directory then fails this open.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn directory_search_flags() -> libc::c_int {
    libc::O_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
}

/// Retry a denied open with `O_SEARCH` when `name` is a real directory.
/// Other errors, and other systems, keep the first failure.
fn open_search_or(dir: libc::c_int, name: &CStr, err: io::Error) -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    if err.kind() == io::ErrorKind::PermissionDenied && is_real_dir(dir, name) {
        return open_raw(dir, name, directory_search_flags());
    }
    let _ = (dir, name);
    Err(err)
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn is_real_dir(dir: libc::c_int, name: &CStr) -> bool {
    matches!(stated(dir, name), Ok((_, mode)) if is_dir(mode) && !is_lnk(mode))
}

fn open_dir_nofollow(dir: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // O_DIRECTORY refuses a symlink and a non-directory.
    // A search-only directory is denied here and retried with O_SEARCH.
    match open_raw(dir, name, flags) {
        Ok(fd) => Ok(fd),
        Err(e) => open_search_or(dir, name, e),
    }
}

fn chmod_opened(fd: libc::c_int, mode: libc::mode_t) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // fchmod on an O_PATH descriptor is EBADF. chmod of this /proc
        // path names the descriptor and does not follow a symlink.
        let link = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
        // SAFETY: chmod(2) of a /proc path that names `fd`.
        if unsafe { libc::chmod(link.as_ptr(), mode) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // SAFETY: fchmod(2) of a descriptor opened O_NOFOLLOW.
        if unsafe { libc::fchmod(fd, mode) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// Permission bits to put back when a widened directory is not deleted.
struct Widen {
    old: libc::mode_t,
    /// A descriptor opened for the chmod when the pin descriptor was not
    /// available. Restoring uses this, or the pin descriptor.
    extra: Option<OwnedFd>,
}

fn restore_mode(widen: Option<&Widen>, pin: Option<&OwnedFd>) {
    let Some(widen) = widen else {
        return;
    };
    let fd = match &widen.extra {
        Some(fd) => fd.as_raw_fd(),
        None => match pin {
            Some(fd) => fd.as_raw_fd(),
            None => return,
        },
    };
    let _ = chmod_opened(fd, widen.old);
}

/// Mode bits of an open descriptor.
fn fd_mode(fd: libc::c_int) -> io::Result<libc::mode_t> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat(2) of an open descriptor.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.st_mode)
}

/// A mode 000 directory this user owns can still be renamed.
/// Rename uses the parent directory's write permission.
/// It does not use the directory's own write permission.
/// Unlinking a child needs that directory's write bit.
/// The bit is added on a descriptor for the pinned inode.
/// A symlink at the name is not followed.
/// The mode is read from that descriptor.
/// A file or a symlink needs nothing.
/// `None` when the directory cannot be opened: its mode is left as it was.
fn widen_directory(
    parent: libc::c_int,
    name: &CStr,
    pin: Option<&OwnedFd>,
    pinned: Id,
) -> io::Result<Option<Widen>> {
    let (named, _) = stated(parent, name)?;
    // A directory swapped on before this stat is not the pin.
    if named != pinned {
        return Err(io::Error::other("it is a different file"));
    }
    if let Some(pin) = pin {
        let id = id_of(pin.as_raw_fd())?;
        if id != pinned {
            return Err(io::Error::other("it is a different file"));
        }
        // The mode comes from the pin, so a later swap of the name
        // cannot choose it.
        let mode = fd_mode(pin.as_raw_fd())?;
        if !is_dir(mode) || is_lnk(mode) || mode & 0o200 != 0 {
            return Ok(None);
        }
        #[cfg(debug_assertions)]
        before_chmod(OsStr::from_bytes(name.to_bytes()));
        let old = mode & 0o777;
        chmod_opened(pin.as_raw_fd(), old | 0o200)?;
        return Ok(Some(Widen { old, extra: None }));
    }
    let owned = match open_dir_nofollow(parent, name) {
        Ok(fd) => fd,
        Err(e) if hold_not_opened(&e) || e.raw_os_error() == Some(libc::ENOTDIR) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let id = id_of(owned.as_raw_fd())?;
    if id != pinned {
        return Err(io::Error::other("it is a different file"));
    }
    let mode = fd_mode(owned.as_raw_fd())?;
    if !is_dir(mode) || is_lnk(mode) || mode & 0o200 != 0 {
        return Ok(None);
    }
    #[cfg(debug_assertions)]
    before_chmod(OsStr::from_bytes(name.to_bytes()));
    let old = mode & 0o777;
    let updated = old | 0o200;
    chmod_opened(owned.as_raw_fd(), updated)?;
    Ok(Some(Widen {
        old,
        extra: Some(owned),
    }))
}

/// Move `from` to `to` only when `to` does not exist. An existing name is
/// `AlreadyExists` and is not unlinked. `pin` is the payload descriptor
/// when one is held, and it authorizes the file fallback's unlink.
fn rename_exclusive(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
    pin: Option<&OwnedFd>,
) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        match noreplace_syscall(from_dir, from, to_dir, to) {
            Ok(()) => Ok(()),
            Err(e) if no_replace_unavailable(&e) => move_fallback(from_dir, from, to_dir, to, pin),
            Err(e) => Err(e),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = pin;
        // SAFETY: renameatx_np(2) with RENAME_EXCL. An existing `to` is left.
        let rc = unsafe {
            libc::renameatx_np(
                from_dir,
                from.as_ptr(),
                to_dir,
                to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    move_fallback(from_dir, from, to_dir, to, pin)
}

/// `renameat2` with `RENAME_NOREPLACE` (flag 1). musl 1.2.5, shipped with
/// the 1.100.1 toolchain, does not export the function, so this is the
/// syscall. `ENOSYS` and `EINVAL` mean the flag is not available.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn noreplace_syscall(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
) -> io::Result<()> {
    #[cfg(debug_assertions)]
    if link_fallback_forced() {
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    // SAFETY: syscall(SYS_renameat2). Both names are single components.
    // The fifth argument is RENAME_NOREPLACE.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir,
            from.as_ptr(),
            to_dir,
            to.as_ptr(),
            1usize,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn no_replace_unavailable(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code) if code == libc::ENOSYS || code == libc::EINVAL
    )
}

/// No atomic no-replace rename. A directory uses [`rename_directory`].
/// A file is hard-linked only when `to` is absent, and the old name is
/// removed only when it is still the pinned inode.
#[cfg(not(target_os = "macos"))]
fn move_fallback(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
    pin: Option<&OwnedFd>,
) -> io::Result<()> {
    let (_, mode) = stated(from_dir, from)?;
    if is_dir(mode) && !is_lnk(mode) {
        return rename_directory(from_dir, from, to_dir, to);
    }
    link_file_checked(from_dir, from, to_dir, to, pin)
}

/// Move a directory with `renameat`. A directory cannot replace a file
/// (`ENOTDIR`) or a non-empty directory (`ENOTEMPTY` or `EEXIST`), so the
/// only name it can replace is an empty directory. The caller checks the
/// pin after the move and does not delete a different inode.
#[cfg(not(target_os = "macos"))]
fn rename_directory(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
) -> io::Result<()> {
    // SAFETY: renameat(2) of one component. The kernel refuses every
    // destination a directory cannot replace.
    let rc = unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Link `from` onto an absent `to`.
/// Unlink `from` only after a check that the name is still the pin.
/// The check and the `unlinkat` are two calls.
/// Linux unlinks that name.
/// That narrows the race window and does not close it.
/// A name planted before the check is left.
/// The new link is left as well.
/// It may be the pin's last name.
/// A name swapped on after the check is what `unlinkat` removes.
/// Success needs the name to still be the pin after the link count.
/// That count must also drop.
/// A drop by itself does not show that.
/// A swap after that later stat is not always reported.
/// When the source unlink fails and the source is still the pin,
/// the new link is removed.
/// [`drop_new_link`] still checks and then unlinks.
/// It has no later count.
#[cfg(not(target_os = "macos"))]
fn link_file_checked(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
    pin: Option<&OwnedFd>,
) -> io::Result<()> {
    match stated(to_dir, to) {
        Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "file exists")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // SAFETY: linkat(2) of one component onto a name that was absent.
    let rc = unsafe { libc::linkat(from_dir, from.as_ptr(), to_dir, to.as_ptr(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(debug_assertions)]
    after_linkat();
    let linked = stated(to_dir, to)?.0;
    let want = match pin {
        Some(pin) => id_of(pin.as_raw_fd())?,
        None => linked,
    };
    if pin.is_some() && linked != want {
        drop_new_link(to_dir, to, linked);
        return Err(io::Error::other("it is a different file"));
    }
    if matches!(stated(from_dir, from), Ok((id, _)) if id == want) {
        #[cfg(debug_assertions)]
        after_link();
        let links_before = linked_nlink(pin, to_dir, to)?;
        #[cfg(debug_assertions)]
        after_link_count();
        // A file swapped in after the count is not ours, even when the
        // pin's link count also drops. A swap after this stat is not
        // always reported.
        let still = matches!(stated(from_dir, from), Ok((id, _)) if id == want);
        #[cfg(debug_assertions)]
        after_link_still();
        // SAFETY: unlinkat(2) of the source name. A swap since the check
        // removes whatever inode is there now.
        let rc = unsafe { libc::unlinkat(from_dir, from.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            // The source was the pin when it was checked.
            // Undo the new link only while that is still true.
            // A swap that makes this unlink fail can leave the new link
            // as the last name.
            if matches!(stated(from_dir, from), Ok((id, _)) if id == want) {
                drop_new_link(to_dir, to, want);
                return Err(err);
            }
            return Err(io::Error::other(format!(
                "{err}; the source name is no longer the pinned inode; the new link was left"
            )));
        }
        let links_after = linked_nlink(pin, to_dir, to)?;
        // A file has no empty listing to treat as removal.
        // The quarantine unlink calls this same helper.
        if count_is_removal(still, links_before, links_after, false) {
            return Ok(());
        }
        // The planted name is already gone. Leave the new link: it is
        // the pinned inode, and dropping it could be its last name.
        return Err(replaced_source(pin));
    }
    // The source is not the pin.
    // The new link is the pinned inode.
    // Unlinking it can be the pin's last name, so it stays.
    Err(io::Error::other(
        "the source name is no longer the pinned inode; the new link was left",
    ))
}

/// The source `unlinkat` removed a different entry. The new link is left.
/// The error names the pin path when that path can be read. With no
/// readable pin path, the error names the source name and no path.
#[cfg(not(target_os = "macos"))]
fn replaced_source(pin: Option<&OwnedFd>) -> io::Error {
    let still = pin.and_then(pin_path);
    match still {
        Some(path) => {
            let shown = crate::util::err_path(&path);
            io::Error::other(format!(
                "a different entry was removed at the source name; \
                 the payload is still at '{shown}'"
            ))
        }
        None => io::Error::other("a different entry was removed at the source name"),
    }
}

/// Link count of the inode `linkat` just made. The pin descriptor is that
/// inode when one is held. Otherwise the new link is stated by name.
#[cfg(not(target_os = "macos"))]
fn linked_nlink(pin: Option<&OwnedFd>, dir: libc::c_int, name: &CStr) -> io::Result<u64> {
    if let Some(pin) = pin {
        return link_count(pin.as_raw_fd());
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstatat(2) of the new link, one component, not following it.
    let rc = unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.st_nlink as u64)
}

#[cfg(not(target_os = "macos"))]
fn drop_new_link(dir: libc::c_int, name: &CStr, want: Id) {
    if matches!(stated(dir, name), Ok((id, _)) if id == want) {
        // SAFETY: unlinkat(2) at the new name when it is still `want`.
        // The check and this unlink are not one step. Linux unlinks that
        // name, which narrows the race window and does not close it.
        // There is no later count. A swap can remove a different inode.
        unsafe {
            libc::unlinkat(dir, name.as_ptr(), 0);
        }
    }
}

/// Mount id of an open directory, when `statx` provides one.
/// `None` when this kernel has no `statx` or no mount id.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn mount_id(fd: libc::c_int) -> io::Result<Option<u64>> {
    const STATX_MNT_ID: libc::c_uint = 0x1000;
    const AT_EMPTY_PATH: libc::c_int = 0x1000;
    const AT_NO_AUTOMOUNT: libc::c_int = 0x800;
    let mut buf = [0u8; 256];
    // SAFETY: statx(2) of an open directory.
    // The empty path names `fd`.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            AT_EMPTY_PATH | AT_NO_AUTOMOUNT,
            STATX_MNT_ID,
            buf.as_mut_ptr(),
        )
    };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOSYS) {
            return Ok(None);
        }
        return Err(e);
    }
    let mask = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if mask & STATX_MNT_ID == 0 {
        return Ok(None);
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&buf[144..152]);
    Ok(Some(u64::from_ne_bytes(id)))
}

/// The open directory is still the name in the trash root.
/// Its parent is that root.
/// On Linux both mount ids, when present, are the same mount.
/// A missing mount id is not compared.
/// A bind mount keeps the parent's inode and has another mount id.
/// A directory moved out of the trash is no longer that name.
/// A different directory at that name does not match.
/// That includes an empty directory swapped on inside the trash.
/// The check and the later rename are not one step.
fn quarantine_is_inside(root: libc::c_int, qfd: libc::c_int, name: &CStr) -> io::Result<bool> {
    let held = id_of(qfd)?;
    let root_id = id_of(root)?;
    match stated(root, name) {
        Ok((id, mode)) if id == held && is_dir(mode) && !is_lnk(mode) => {}
        _ => return Ok(false),
    }
    let parent = open_dir_nofollow(qfd, c"..")?;
    let parent_id = id_of(parent.as_raw_fd())?;
    // macOS and FreeBSD have no mount id here.
    // The parent comparison is the whole check.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        Ok(parent_id == root_id)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if parent_id != root_id {
            return Ok(false);
        }
        if let (Some(root_mnt), Some(here)) = (mount_id(root)?, mount_id(qfd)?) {
            if root_mnt != here {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn create_quarantine(root: libc::c_int) -> io::Result<(OwnedFd, CString)> {
    for _ in 0..8 {
        let name = cstring(&quarantine_component())?;
        // SAFETY: mkdirat(2) of one component in the open trash root.
        let rc = unsafe { libc::mkdirat(root, name.as_ptr(), 0o700) };
        if rc != 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(e);
        }
        // The new name can be a symlink or a mount.
        // Leave that name, because it may not be the directory just created.
        let fd = match open_dir_at(root, &name) {
            Ok(fd) => fd,
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR)
                    || e.raw_os_error() == Some(libc::ELOOP)
                    || hold_not_opened(&e) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        match quarantine_is_inside(root, fd.as_raw_fd(), &name) {
            Ok(true) => return Ok((fd, name)),
            Ok(false) => drop(fd),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not create a quarantine directory"))
}

fn name_taken(dir: &Path, name: &OsStr) -> io::Error {
    let shown = crate::util::err_path(&dir.join(name));
    io::Error::other(format!("'{shown}' already exists; left it in place"))
}

/// The quarantined name and the directories it can move between.
struct Captured<'a> {
    root: &'a Path,
    name: &'a OsStr,
    files: libc::c_int,
    name_c: &'a CStr,
    qfd: libc::c_int,
    unique_c: &'a CStr,
    qdir: &'a Path,
    unique: &'a OsStr,
}

impl Captured<'_> {
    /// Put the pin back when the quarantined name is still that inode,
    /// restore its mode, and name the path the inode is actually on.
    fn keep(&self, pin: &OwnedFd, widened: Option<&Widen>, why: &str) -> io::Error {
        if same_pin(pin, self.qfd, self.unique_c) {
            let _ = rename_exclusive(self.qfd, self.unique_c, self.files, self.name_c, Some(pin));
        }
        restore_mode(widened, Some(pin));
        if same_pin(pin, self.files, self.name_c) {
            return changed_payload(self.root, self.name, why);
        }
        if let Some(at) = quarantined_path(pin, self.qfd, self.qdir, self.unique) {
            let shown = crate::util::err_path(&at);
            let changed = changed_payload(self.root, self.name, why);
            return io::Error::other(format!("{changed}; left '{shown}'"));
        }
        if let Some(path) = pin_path(pin) {
            let shown = crate::util::err_path(&path);
            let changed = changed_payload(self.root, self.name, why);
            return io::Error::other(format!("{changed}; the inode is at '{shown}'"));
        }
        changed_payload(self.root, self.name, why)
    }
}

fn same_pin(pin: &OwnedFd, dir: libc::c_int, name: &CStr) -> bool {
    match (id_of(pin.as_raw_fd()), stated(dir, name)) {
        (Ok(want), Ok((id, _))) => id == want,
        _ => false,
    }
}

/// True when `path` itself is the inode `pin` holds.
/// The last component is not followed.
/// A moved quarantine directory can leave another inode at that path.
fn path_names_pin(path: &Path, pin: &OwnedFd) -> bool {
    id_of(pin.as_raw_fd()).is_ok_and(|want| path_names_id(path, want))
}

/// True when `path` itself is the inode `want` names.
fn path_names_id(path: &Path, want: Id) -> bool {
    let Ok(c) = cstring(path.as_os_str()) else {
        return false;
    };
    let mut named: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: lstat(2) of the path an error would show. The last
    // component is not followed, so a symlink there is not the pin.
    if unsafe { libc::lstat(c.as_ptr(), &mut named) } != 0 {
        return false;
    }
    named.st_dev as u64 == want.dev && named.st_ino as u64 == want.ino
}

/// Where the pin is now, when the kernel names a path that is still it.
fn pin_path(pin: &OwnedFd) -> Option<PathBuf> {
    descriptor_path(pin.as_raw_fd()).filter(|path| path_names_pin(path, pin))
}

/// A path to the pin in the open quarantine directory, when one is still
/// the pin. The kernel's path for that directory follows it when it moves.
/// A file pin's own path does not: it stays on the name it was opened by.
fn quarantined_path(
    pin: &OwnedFd,
    qfd: libc::c_int,
    qdir: &Path,
    unique: &OsStr,
) -> Option<PathBuf> {
    quarantined_id_path(id_of(pin.as_raw_fd()).ok()?, qfd, qdir, unique)
}

/// A path to the inode `want` in the open quarantine directory.
fn quarantined_id_path(want: Id, qfd: libc::c_int, qdir: &Path, unique: &OsStr) -> Option<PathBuf> {
    let at = qdir.join(unique);
    if path_names_id(&at, want) {
        return Some(at);
    }
    let moved = descriptor_path(qfd)?.join(unique);
    path_names_id(&moved, want).then_some(moved)
}

/// A path to the entry now at `unique` in the open quarantine directory.
fn quarantined_entry_path(
    qfd: libc::c_int,
    qdir: &Path,
    unique_c: &CStr,
    unique: &OsStr,
) -> Option<PathBuf> {
    let (id, _) = stated(qfd, unique_c).ok()?;
    quarantined_id_path(id, qfd, qdir, unique)
}

fn live_id(pin: Option<&OwnedFd>, saved: Id) -> io::Result<Id> {
    match pin {
        Some(pin) => id_of(pin.as_raw_fd()),
        None => Ok(saved),
    }
}

fn pin_is_dir(pin: &OwnedFd) -> io::Result<bool> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat(2) of the pin descriptor.
    if unsafe { libc::fstat(pin.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mode = st.st_mode as libc::mode_t;
    Ok(is_dir(mode) && !is_lnk(mode))
}

/// Add the owner's read and search bits on the pin so its children can be
/// listed. The mode before that change is recorded when [`widen_directory`]
/// did not already record one, and [`restore_mode`] puts it back if the
/// delete stops. A directory that already has the write bit, such as
/// mode 0600, is still restored.
fn grant_list(pin: &OwnedFd, widened: &mut Option<Widen>) -> io::Result<()> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat(2) of the pin descriptor.
    if unsafe { libc::fstat(pin.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let bits = (st.st_mode as libc::mode_t) & 0o777;
    if bits & 0o500 == 0o500 {
        return Ok(());
    }
    chmod_opened(pin.as_raw_fd(), bits | 0o700)?;
    if widened.is_none() {
        *widened = Some(Widen {
            old: bits,
            extra: None,
        });
    }
    Ok(())
}

/// Bytes of the `/proc` path for `fd`, including a trailing " (deleted)".
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_fd_target(fd: libc::c_int) -> Option<Vec<u8>> {
    let link = CString::new(format!("/proc/self/fd/{fd}")).ok()?;
    let mut buf = vec![0u8; 256];
    let n = loop {
        // SAFETY: readlink(2) of a /proc path that names `fd`.
        let n = unsafe { libc::readlink(link.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return None;
        }
        let n = n as usize;
        if n < buf.len() {
            break n;
        }
        buf.resize(n.saturating_mul(2).max(buf.len() + 1), 0);
    };
    buf.truncate(n);
    Some(buf)
}

/// Where the pin descriptor points, when the kernel will say.
/// A path that ends in " (deleted)" is omitted.
/// That opened name is gone. Another link can remain.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn descriptor_path(fd: libc::c_int) -> Option<PathBuf> {
    let buf = proc_fd_target(fd)?;
    if buf.ends_with(b" (deleted)") {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(&buf)))
}

/// macOS names an open descriptor with `F_GETPATH`.
/// That path can stay after the inode is unlinked.
/// The path is kept only when it still names this inode.
#[cfg(target_os = "macos")]
fn descriptor_path(fd: libc::c_int) -> Option<PathBuf> {
    let mut buf = [0u8; 1024];
    // SAFETY: F_GETPATH writes a NUL-terminated path into `buf`.
    // The buffer is MAXPATHLEN bytes, which is 1024 on macOS.
    let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
    if rc == -1 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0)?;
    if end == 0 {
        return None;
    }
    let path = PathBuf::from(OsStr::from_bytes(&buf[..end]));
    path_names_id(&path, id_of(fd).ok()?).then_some(path)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn descriptor_path(_fd: libc::c_int) -> Option<PathBuf> {
    None
}

/// True when a macOS directory pin lists nothing, not even `.` and `..`.
/// APFS keeps that directory's link count at 2 after it is removed.
/// A live directory lists at least `.` and `..`.
/// Other systems return false and use the link count.
#[cfg(target_os = "macos")]
fn directory_unlisted(pin: &OwnedFd) -> bool {
    if !matches!(pin_is_dir(pin), Ok(true)) {
        return false;
    }
    let dot = c".";
    // SAFETY: openat(2) of "." on the pin. The new descriptor is a fresh
    // listing of the same inode.
    let fd = unsafe {
        libc::openat(
            pin.as_raw_fd(),
            dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
    }
    // SAFETY: fdopendir(3) takes ownership of `fd`.
    let dir = unsafe { libc::fdopendir(fd) };
    if dir.is_null() {
        // SAFETY: close(2) of the descriptor fdopendir did not take.
        unsafe { libc::close(fd) };
        return false;
    }
    // SAFETY: __error(3) is this thread's errno.
    unsafe { *libc::__error() = 0 };
    // SAFETY: readdir(3) of the directory fdopendir opened.
    let ent = unsafe { libc::readdir(dir) };
    let empty = ent.is_null() && io::Error::last_os_error().raw_os_error() == Some(0);
    // SAFETY: closedir(3) closes the descriptor fdopendir owns.
    unsafe { libc::closedir(dir) };
    empty
}

#[cfg(not(target_os = "macos"))]
fn directory_unlisted(_pin: &OwnedFd) -> bool {
    false
}

/// Run a test command after the pin has search permission and before the
/// second descriptor is opened. The quarantined name can be swapped here.
/// Children are still read from the pin, so the planted directory stays.
#[cfg(debug_assertions)]
fn before_child_open(err_at: &Path) {
    let Ok(script) = std::env::var("RTRASH_TEST_BEFORE_CHILD_OPEN") else {
        return;
    };
    if script.is_empty() {
        return;
    }
    let dir = err_at.parent().unwrap_or(err_at);
    let name = err_at.file_name().unwrap_or_default();
    let _ = Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("RTRASH_QUARANTINE_DIR", dir)
        .env("RTRASH_QUARANTINE_NAME", name)
        .status();
}

/// Unlink the children of a directory from a second descriptor opened on
/// the pin. The quarantined name is not opened. A file or a symlink has
/// no children.
fn unlink_pinned_children(
    pin: &OwnedFd,
    err_at: &Path,
    widened: &mut Option<Widen>,
) -> io::Result<()> {
    if !pin_is_dir(pin)? {
        return Ok(());
    }
    grant_list(pin, widened)?;
    #[cfg(debug_assertions)]
    before_child_open(err_at);
    let dot = CString::new(".").unwrap();
    // SAFETY: openat(2) of ".". An O_PATH pin cannot list, so this is a
    // fresh descriptor of the same inode once it has search permission.
    let fd = unsafe {
        libc::openat(
            pin.as_raw_fd(),
            dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let listed = unsafe { OwnedFd::from_raw_fd(fd) };
    let names = crate::fastdelete::dir_names(listed.as_raw_fd())?;
    for name in names {
        if cfg!(debug_assertions)
            && std::env::var_os("RTRASH_TEST_FAIL_DELETE").is_some_and(|want| want == name)
        {
            return Err(io::Error::other("Permission denied"));
        }
        crate::safe_walk::unlink_in(
            listed.as_raw_fd(),
            &name,
            &err_at.join(&name),
            &mut crate::safe_walk::Allow,
        )?;
    }
    Ok(())
}

/// Unlink the quarantined name after it has matched `pin`, which stays
/// open. The stat and the `unlinkat` are not one step. Linux unlinks by
/// name, so this narrows the race window and does not close it. A file
/// needs the pin's link count to drop. A directory needs that drop.
/// On macOS a directory whose count stays is removed when it lists
/// nothing. Both have to still be that pin at a stat taken after the
/// count. A drop by itself does not show the unlink removed the pin.
/// A count that is already 0 does not pass. A swap after that stat is
/// not always reported. The descriptor is not closed here.
fn unlink_if_still_pin(
    qfd: libc::c_int,
    name: &CStr,
    name_os: &OsStr,
    pin: &OwnedFd,
    qdir: &Path,
) -> io::Result<()> {
    let want = id_of(pin.as_raw_fd())?;
    match stated(qfd, name) {
        Ok((id, _)) if id == want => {}
        Ok(_) => return Err(io::Error::other("it is a different file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::other("it is no longer there"));
        }
        Err(e) => return Err(e),
    }
    let directory = pin_is_dir(pin)?;
    if directory
        && want.ino == crate::fastdelete::BTRFS_FIRST_FREE_OBJECTID
        && crate::fastdelete::try_btrfs_subvol_at(qfd, name_os)?
    {
        return Ok(());
    }
    #[cfg(debug_assertions)]
    at_unlink(qdir, name_os);
    let links_before = link_count(pin.as_raw_fd())?;
    #[cfg(debug_assertions)]
    after_count(qdir, name_os);
    // After the count, the name has to still be the pin. A directory and
    // a file both use that check.
    let still = matches!(stated(qfd, name), Ok((id, _)) if id == want);
    #[cfg(debug_assertions)]
    after_still(qdir, name_os);
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: unlinkat(2) of the name. A swap since the last stat removes
    // the inode now at the name. Linux unlinks that name, which narrows
    // the race window and does not close it.
    let rc = unsafe { libc::unlinkat(qfd, name.as_ptr(), flags) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let links_after = link_count(pin.as_raw_fd())?;
    // The name must still be the pin after the count. A file needs the
    // count to drop. A directory needs that drop. On macOS a directory
    // whose count stays is removed when it lists nothing. A count that
    // is already 0 does not pass. A drop alone does not show the unlink
    // removed the pin.
    let dropped = links_after < links_before;
    let unlisted = directory && still && !dropped && directory_unlisted(pin);
    if !count_is_removal(still, links_before, links_after, unlisted) {
        return Err(different_entry(pin, qdir, name_os));
    }
    Ok(())
}

/// The unlink removed this pin.
/// `still` is the stat taken after the count and before `unlinkat`.
/// The count has to fall.
/// A count that is already zero did not fall.
/// An empty listing does not turn that zero into a removal.
/// A directory that lists nothing is removed even when the count stays.
/// That listing is the macOS case, where a removed directory keeps its count.
fn count_is_removal(still: bool, before: u64, after: u64, unlisted: bool) -> bool {
    still && before > 0 && (after < before || unlisted)
}

/// The pin has no name left.
/// A link count of zero means that.
/// On macOS a removed directory can keep its count and list nothing.
fn unnamed(links: u64, unlisted: bool) -> bool {
    links == 0 || unlisted
}

/// True when the open pin has no directory entry left.
/// A link count of zero means no name refers to it.
/// On macOS a removed directory can keep its count and list nothing.
/// A `/proc` path that ends in " (deleted)" is not enough: another link
/// can remain, and that path is simply not readable.
fn pin_has_no_name(pin: &OwnedFd) -> bool {
    let unlisted = directory_unlisted(pin);
    match link_count(pin.as_raw_fd()) {
        Ok(n) => unnamed(n, unlisted),
        Err(_) => unlisted,
    }
}

/// `unlinkat` removed a different entry at the quarantined name.
/// The error names that quarantine path.
/// The pin is still open.
/// When its path can be read, the error names that path as where the payload still is.
/// When the pin has no name left, the error says so.
/// It names the quarantine directory and does not say the payload is still there.
/// When the pin still has a name and its path cannot be read, the error names
/// the quarantine directory and does not say the payload is still there.
fn different_entry(pin: &OwnedFd, qdir: &Path, name: &OsStr) -> io::Error {
    let at_name = crate::util::err_path(&qdir.join(name));
    if let Some(path) = pin_path(pin) {
        let still = crate::util::err_path(&path);
        return io::Error::other(format!(
            "a different entry was removed at '{at_name}'; the payload is still at '{still}'"
        ));
    }
    let shown = crate::util::err_path(qdir);
    if pin_has_no_name(pin) {
        return io::Error::other(format!(
            "a different entry was removed at '{at_name}'; \
             the payload has no name left; the quarantine directory is '{shown}'"
        ));
    }
    io::Error::other(format!(
        "a different entry was removed at '{at_name}'; \
         the payload's path could not be read; the quarantine directory is '{shown}'"
    ))
}

/// Delete by the saved id when this system could not hold a descriptor.
/// macOS has no `O_PATH`.
/// FreeBSD has `O_PATH`, and a directory is held with `O_SEARCH` so `fchmod` can run.
/// A mode 000 directory has no search bit, so this is that case on both.
fn delete_saved(got: &Captured<'_>, pinned: Id) -> io::Result<()> {
    match crate::fastdelete::remove_name_pinned(
        got.qfd, got.qdir, got.unique, pinned.dev, pinned.ino,
    ) {
        Ok(()) => Ok(()),
        Err(e) => {
            // The name may have been swapped after the match.
            // Move it back only when it is still the pin.
            // A different inode stays in the quarantine directory.
            if matches!(stated(got.qfd, got.unique_c), Ok((id, _)) if id == pinned) {
                let _ = rename_exclusive(got.qfd, got.unique_c, got.files, got.name_c, None);
                return Err(delete_error(got.root, got.name, e));
            }
            let changed = delete_error(got.root, got.name, e);
            match quarantined_entry_path(got.qfd, got.qdir, got.unique_c, got.unique) {
                Some(at) => {
                    let shown = crate::util::err_path(&at);
                    Err(io::Error::other(format!("{changed}; left '{shown}'")))
                }
                None => Err(changed),
            }
        }
    }
}

/// A missing name is not a removal. Before drm started, say it was gone
/// before drm. Once the native delete is looking, say it was gone, without
/// calling that a change while drm ran. The record stays either way.
fn missing_name(root: &Path, name: &OsStr, spawned: bool, err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::NotFound {
        return if spawned {
            was_gone(root, name)
        } else {
            gone_before(root, name)
        };
    }
    delete_error(root, name, err)
}

/// The only delete of a drm payload. The name is moved into the quarantine
/// directory held open in the trash. On Linux the pin descriptor stays open
/// until that name is unlinked, and both the stat after the move and the
/// stat before the unlink read it. Children are unlinked from a second
/// descriptor opened on the pin. The `unlinkat` then names that entry.
/// A name unlink narrows the race window and does not close it. A link
/// count that does not drop is not success, and a drop does not show that
/// this unlink removed the pin. On macOS a removed directory can keep its
/// link count, and an empty listing is that removal. A no-replace rename
/// the system does not provide moves a file by a checked link and a
/// directory by `renameat`, which can replace only an empty directory.
/// A name that is already gone is not a successful delete.
fn remove_pinned(hold: &mut Hold, name: &OsStr, pinned: Id, spawned: bool) -> io::Result<()> {
    if hold.frozen() {
        return Err(hold.stop_error());
    }
    let name_c = cstring(name)?;
    if hold.quarantine.is_none() {
        let (fd, qname) = create_quarantine(hold.root.as_raw_fd())?;
        hold.quarantine = Some(Quarantine { fd, name: qname });
    }
    let unique = captured_component();
    let unique_c = cstring(&unique)?;
    let files = hold.files.as_raw_fd();
    let q_name = hold
        .quarantine
        .as_ref()
        .map(|q| q.name.clone())
        .ok_or_else(|| io::Error::other("drm quarantine is not open"))?;
    let qfd = hold.quarantine.as_ref().unwrap().fd.as_raw_fd();
    let qdir = hold.root_path.join(OsStr::from_bytes(q_name.to_bytes()));
    let root = hold.root_path.clone();
    // Held from the pin until the final unlink. Dropping it earlier lets
    // the filesystem give this inode to a new directory.
    let pin_fd = hold.pinned.remove(name);
    let mut widened = match widen_directory(files, &name_c, pin_fd.as_ref(), pinned) {
        Ok(w) => w,
        Err(e) => return Err(missing_name(&root, name, spawned, e)),
    };
    #[cfg(debug_assertions)]
    {
        let files_path = root.join("files");
        before_rename(&files_path, name, &qdir, &unique);
    }
    // The open directory can be moved out, or covered by another mount,
    // after it was created.
    // Do not rename the payload into that fd.
    if !matches!(
        quarantine_is_inside(hold.root.as_raw_fd(), qfd, &q_name),
        Ok(true)
    ) {
        let err = io::Error::other("the quarantine directory is no longer inside the trash");
        hold.stop(err);
        restore_mode(widened.as_ref(), pin_fd.as_ref());
        return Err(hold.stop_error());
    }
    if let Err(e) = rename_exclusive(files, &name_c, qfd, &unique_c, pin_fd.as_ref()) {
        restore_mode(widened.as_ref(), pin_fd.as_ref());
        if e.kind() == io::ErrorKind::AlreadyExists {
            return Err(name_taken(&qdir, &unique));
        }
        if let Some(pin) = pin_fd.as_ref() {
            // The link fallback left the pin at the new name, which can be
            // its only name once the source unlink removed a planted file.
            // The open directory can leave this path, and another inode can
            // take the name. Name a path only when it is still the pin.
            if let Some(at) = quarantined_path(pin, qfd, &qdir, &unique) {
                let changed = delete_error(&root, name, e);
                let shown = crate::util::err_path(&at);
                return Err(io::Error::other(format!(
                    "{changed}; the payload is at '{shown}'"
                )));
            }
        }
        return Err(missing_name(&root, name, spawned, e));
    }
    let captured = Captured {
        root: &root,
        name,
        files,
        name_c: &name_c,
        qfd,
        unique_c: &unique_c,
        qdir: &qdir,
        unique: &unique,
    };
    #[cfg(debug_assertions)]
    in_quarantine(&qdir, &unique);
    // The quarantine directory can leave the trash after the rename.
    // Put the payload back when the quarantined name is still the pin.
    // The directory can leave again after this check.
    // These checks narrow that window and do not close it.
    if !matches!(
        quarantine_is_inside(hold.root.as_raw_fd(), qfd, &q_name),
        Ok(true)
    ) {
        let err = io::Error::other("the quarantine directory is no longer inside the trash");
        hold.stop(err);
        if matches!(stated(qfd, &unique_c), Ok((id, _)) if id == pinned) {
            let _ = rename_exclusive(qfd, &unique_c, files, &name_c, pin_fd.as_ref());
        }
        restore_mode(widened.as_ref(), pin_fd.as_ref());
        return Err(hold.stop_error());
    }
    let want = match live_id(pin_fd.as_ref(), pinned) {
        Ok(id) => id,
        Err(e) => {
            restore_mode(widened.as_ref(), pin_fd.as_ref());
            return Err(delete_error(&root, name, e));
        }
    };
    let why = match stated(qfd, &unique_c) {
        Ok((id, _)) if id == want => None,
        Ok(_) => Some("it is a different file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            restore_mode(widened.as_ref(), pin_fd.as_ref());
            return Err(was_gone(&root, name));
        }
        Err(e) => {
            restore_mode(widened.as_ref(), pin_fd.as_ref());
            return Err(delete_error(&root, name, e));
        }
    };
    if let Some(why) = why {
        // This name is not the pin.
        // Moving it back would put that other inode on the payload name
        // and leave the pin stranded in the quarantine directory.
        // The record would then name the other inode.
        if let Some(pin) = pin_fd.as_ref() {
            return Err(captured.keep(pin, widened.as_ref(), why));
        }
        restore_mode(widened.as_ref(), None);
        let changed = changed_payload(&root, name, why);
        if let Some(at) = quarantined_entry_path(qfd, &qdir, &unique_c, &unique) {
            let shown = crate::util::err_path(&at);
            return Err(io::Error::other(format!("{changed}; left '{shown}'")));
        }
        return Err(changed);
    }
    let Some(pin) = pin_fd else {
        drop(widened);
        return delete_saved(&captured, pinned);
    };
    if let Err(e) = unlink_pinned_children(&pin, &qdir.join(&unique), &mut widened) {
        return Err(captured.keep(&pin, widened.as_ref(), &e.to_string()));
    }
    #[cfg(debug_assertions)]
    before_unlink(&qdir, &unique);
    if let Err(e) = unlink_if_still_pin(qfd, &unique_c, &unique, &pin, &qdir) {
        let text = e.to_string();
        if text.contains("different entry was removed") {
            restore_mode(widened.as_ref(), Some(&pin));
            return Err(e);
        }
        if text.contains("no longer there") {
            restore_mode(widened.as_ref(), Some(&pin));
            return Err(was_gone(&root, name));
        }
        return Err(captured.keep(&pin, widened.as_ref(), &text));
    }
    // Closed only after the unlink and the link-count check. The stats
    // above read it. The count does not show the unlink removed this pin.
    drop(pin);
    drop(widened);
    Ok(())
}

/// A permission error stays a permission error, so a mode 000 directory
/// macOS and FreeBSD cannot open is not reported as a changed payload.
/// A missing name was gone. A different inode is the changed-payload error.
fn delete_error(root: &Path, name: &OsStr, e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::PermissionDenied || e.to_string().contains("Permission denied") {
        return e;
    }
    let text = e.to_string();
    if text.contains("no longer there") || e.kind() == io::ErrorKind::NotFound {
        return was_gone(root, name);
    }
    if text.contains("different file") {
        return changed_payload(root, name, "it is a different file");
    }
    changed_payload(root, name, &text)
}

fn describe_status(status: &ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        _ => "unknown status".into(),
    }
}

fn lock_map() -> std::sync::MutexGuard<'static, Maps> {
    GATES.lock().unwrap_or_else(|e| e.into_inner())
}

fn bind(root: &Path) -> io::Result<Arc<Gate>> {
    {
        let map = lock_map();
        if let Some(g) = map.by_path.get(root) {
            return Ok(Arc::clone(g));
        }
    }
    let root_fd = open_dir_path(root)?;
    let root_id = id_of(root_fd.as_raw_fd())?;
    let mut map = lock_map();
    if let Some(g) = map.by_path.get(root) {
        return Ok(Arc::clone(g));
    }
    if let Some(g) = map.by_id.get(&(root_id.dev, root_id.ino)) {
        let g = Arc::clone(g);
        map.by_path.insert(root.to_path_buf(), Arc::clone(&g));
        return Ok(g);
    }
    let files = open_dir_at(root_fd.as_raw_fd(), c"files")?;
    let info = open_dir_at(root_fd.as_raw_fd(), c"info")?;
    let hold = Hold {
        root_path: root.to_path_buf(),
        files_id: id_of(files.as_raw_fd())?,
        info_id: id_of(info.as_raw_fd())?,
        root: root_fd,
        files,
        info,
        stopped: None,
        expected: HashMap::new(),
        refused: HashMap::new(),
        quarantine: None,
        pinned: HashMap::new(),
    };
    let gate = Arc::new(Gate {
        inner: Mutex::new(hold),
    });
    map.by_id
        .insert((root_id.dev, root_id.ino), Arc::clone(&gate));
    map.by_path.insert(root.to_path_buf(), Arc::clone(&gate));
    Ok(gate)
}

fn lookup(root: &Path) -> Option<Arc<Gate>> {
    lock_map().by_path.get(root).map(Arc::clone)
}

fn payload_root(path: &Path) -> Option<PathBuf> {
    let files = path.parent()?;
    if files.file_name() != Some(OsStr::new("files")) {
        return None;
    }
    let name = path.file_name()?;
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let root = files.parent()?;
    if root.as_os_str().is_empty() {
        return None;
    }
    Some(root.to_path_buf())
}

fn with_hold<T>(root: &Path, f: impl FnOnce(&mut Hold) -> T) -> io::Result<T> {
    let gate = bind(root)?;
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    Ok(f(&mut hold))
}

/// Delete `path` when drm is armed and `path` is a child of `files/`.
/// `None` means the caller deletes by path: drm was not asked,
/// `--refuse-in-use` is on, or `path` is not a trash payload.
/// `Some` means this call removed it through the held descriptors, or
/// refused to. It does not fall through to a path delete.
pub fn handled_remove(path: &Path) -> Option<io::Result<()>> {
    if !armed() || crate::fastdelete::refuse_in_use() {
        return None;
    }
    let root = payload_root(path)?;
    let name = path.file_name()?;
    let gate = match bind(&root) {
        Ok(g) => g,
        Err(e) => return Some(Err(e)),
    };
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(why) = hold.refused.get(name).cloned() {
        if why.contains("no longer there") {
            return Some(Err(gone_before(&hold.root_path, name)));
        }
        return Some(Err(changed_payload(&hold.root_path, name, &why)));
    }
    // Pin before stage, so the hook inside stage cannot make a decoy the pin.
    let expect = match hold.pin_unnoted(name) {
        Ok(id) => id,
        Err(e) => return Some(Err(e)),
    };
    match hold.stage(path, Some(expect)) {
        Ok(After::Gone) => Some(Ok(())),
        Ok(After::Native(Some(id), spawned)) => Some(remove_pinned(&mut hold, name, id, spawned)),
        // A name already gone at staging is not a removal.
        Ok(After::Native(None, _)) => Some(Err(gone_before(&hold.root_path, name))),
        Err(e) => Some(Err(e)),
    }
}

/// Take the gate, then record the inode of each counted payload. A name
/// that is already gone, or that is a different inode, is refused: the
/// later delete does not treat it as success and does not adopt the new
/// inode. The caller holds no other lock on this gate.
pub(crate) fn note_counted(root: &Path, items: &[Counted]) -> io::Result<()> {
    let gate = bind(root)?;
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return Err(hold.stop_error());
    }
    for item in items {
        let Ok(c) = cstring(&item.name) else {
            hold.refused
                .insert(item.name.clone(), "it is no longer there".to_string());
            continue;
        };
        let Some((dev, ino)) = item.id else {
            hold.refused
                .insert(item.name.clone(), "it is no longer there".to_string());
            continue;
        };
        let want = Id { dev, ino };
        match stated(hold.files.as_raw_fd(), &c) {
            Ok((id, _)) if id == want => {
                hold.expected.insert(item.name.clone(), want);
                hold.hold_pin(&item.name, want);
            }
            Ok(_) => {
                hold.refused
                    .insert(item.name.clone(), "it is a different file".to_string());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                hold.refused
                    .insert(item.name.clone(), "it is no longer there".to_string());
            }
            Err(e) => {
                hold.refused.insert(item.name.clone(), e.to_string());
            }
        }
    }
    Ok(())
}

/// Unlink the `.trashinfo` at `path`. When a hold covers that trash, the
/// unlink is `unlinkat` on the `info/` descriptor taken before `drm`,
/// after a fresh check. A stopped trash returns the reason and unlinks
/// nothing. With no hold, this is an ordinary `remove_file`.
pub fn drop_record(path: &Path) -> io::Result<()> {
    if let Some(done) = drop_held(path) {
        return done;
    }
    fs::remove_file(path)
}

fn drop_held(path: &Path) -> Option<io::Result<()>> {
    let name = path.file_name()?;
    let info = path.parent()?;
    if info.file_name() != Some(OsStr::new("info")) {
        return None;
    }
    let root = info.parent()?;
    let gate = lookup(root)?;
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return Some(Err(hold.stop_error()));
    }
    if let Err(e) = hold.recheck() {
        hold.stop(e);
        return Some(Err(hold.stop_error()));
    }
    let fd = hold.info.as_raw_fd();
    Some(unlink_at(fd, name))
}

fn unlink_at(dir: libc::c_int, name: &OsStr) -> io::Result<()> {
    let c = cstring(name)?;
    // SAFETY: unlinkat(2) on a NUL-terminated name in an open directory.
    if unsafe { libc::unlinkat(dir, c.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Offer each payload directly under `files` that `take` accepts.
/// Every inode is read under the gate before the first spawn. A name
/// already gone then is a failure, not a removal, and is not staged.
/// A stopped trash sets the flag and leaves the rest. `removed` counts
/// how many `drm` itself removed.
pub(crate) fn purge_directories(files: &Path, info: &Path, take: impl Fn(&OsStr) -> bool) -> Purge {
    if !armed() || crate::fastdelete::refuse_in_use() {
        return no_purge();
    }
    let Some(root) = files.parent() else {
        return no_purge();
    };
    let gate = match bind(root) {
        Ok(g) => g,
        Err(e) => {
            let mut out = no_purge();
            out.failed.push((files.to_path_buf(), e));
            out.stopped = true;
            return out;
        }
    };
    let (names, early, missing) = {
        let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
        if hold.frozen() {
            let mut out = no_purge();
            out.failed.push((files.to_path_buf(), hold.stop_error()));
            out.stopped = true;
            return out;
        }
        let names = match crate::fastdelete::dir_names(hold.files.as_raw_fd()) {
            Ok(n) => n,
            Err(e) => {
                let mut out = no_purge();
                out.failed.push((files.to_path_buf(), e));
                out.stopped = true;
                return out;
            }
        };
        let (early, missing) = hold.payload_ids(&names, &take);
        (names, early, missing)
    };
    let mut removed = 0u64;
    let mut failed = Vec::new();
    let mut carry = Vec::new();
    let mut gone = Vec::new();
    for name in &missing {
        failed.push((files.join(name), gone_before(root, name)));
    }
    for name in names {
        if crate::interrupt::requested() {
            break;
        }
        if !take(&name) || missing.contains(&name) {
            continue;
        }
        let path = files.join(&name);
        let expect = early.iter().find(|pin| pin.name == name).map(|pin| pin.id);
        // No pin means the name was not an inode we counted. Do not stage
        // it: a later spawn could plant a different file there.
        let Some(expect) = expect else {
            failed.push((path, gone_before(root, &name)));
            continue;
        };
        match drive(&path, Some(expect)) {
            Ok(After::Native(Some(id), spawned)) => carry.push(PayloadPin { name, id, spawned }),
            Ok(After::Native(None, _)) => failed.push((path, gone_before(root, &name))),
            Ok(After::Gone) => {
                removed += 1;
                gone.push(name.clone());
                let mut rec = name.clone();
                rec.push(".trashinfo");
                let record = info.join(&rec);
                let section = crate::interrupt::critical();
                if let Err(e) = drop_record(&record) {
                    if e.kind() != io::ErrorKind::NotFound {
                        failed.push((record, e));
                    }
                }
                drop(section);
                crate::interrupt::test_seam("after-item");
            }
            Err(e) => failed.push((path, e)),
        }
        if root_frozen(root) {
            return Purge {
                removed,
                failed,
                stopped: true,
                pins: carry,
                gone,
            };
        }
    }
    Purge {
        removed,
        failed,
        stopped: false,
        pins: carry,
        gone,
    }
}

/// Remove each pinned payload through [`remove_pinned`].
/// A mismatch or a missing name is returned in the failure list, and
/// that payload and its record stay.
/// The third vector is the names whose payloads were removed.
/// An early return, including a trash that changed before any delete,
/// leaves that vector empty.
pub(crate) fn commit_pins(
    files: &Path,
    info: &Path,
    pins: &[PayloadPin],
) -> (u64, Vec<(PathBuf, io::Error)>, Vec<OsString>) {
    let Some(root) = files.parent() else {
        return (0, Vec::new(), Vec::new());
    };
    let gate = match lookup(root) {
        Some(g) => g,
        None => return (0, Vec::new(), Vec::new()),
    };
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return (
            0,
            vec![(files.to_path_buf(), hold.stop_error())],
            Vec::new(),
        );
    }
    if let Err(e) = hold.recheck() {
        hold.stop(e);
        return (
            0,
            vec![(files.to_path_buf(), hold.stop_error())],
            Vec::new(),
        );
    }
    let mut removed = 0u64;
    let mut failed = Vec::new();
    let mut removed_names = Vec::new();
    for pin in pins {
        let path = files.join(&pin.name);
        match remove_pinned(&mut hold, &pin.name, pin.id, pin.spawned) {
            Ok(()) => {
                // The payload is gone: its record goes too before a Ctrl-C acts.
                let section = crate::interrupt::critical();
                crate::interrupt::test_seam("pin-gone");
                removed += 1;
                removed_names.push(pin.name.clone());
                let mut rec = pin.name.clone();
                rec.push(".trashinfo");
                if let Err(e) = unlink_at(hold.info.as_raw_fd(), &rec) {
                    if e.kind() != io::ErrorKind::NotFound {
                        failed.push((info.join(rec), e));
                    }
                }
                drop(section);
            }
            Err(e) => {
                failed.push((path, e));
            }
        }
    }
    (removed, failed, removed_names)
}

fn drive(path: &Path, expect: Option<Id>) -> io::Result<After> {
    let Some(root) = payload_root(path) else {
        return Ok(After::Native(None, false));
    };
    with_hold(&root, |hold| hold.stage(path, expect))?
}

/// Wipe through the descriptors held for `files`'s trash, when drm opened
/// them. `None` when this trash has no hold, so the caller opens by path.
pub fn wipe_held(
    files: &Path,
    info: &Path,
    stop: &(impl Fn() -> bool + Sync),
    keep: &(impl Fn(&OsStr) -> bool + Sync),
    keep_record: &(impl Fn(&OsStr) -> bool + Sync),
) -> Option<(
    io::Result<crate::fastdelete::Wipe>,
    io::Result<crate::fastdelete::Wipe>,
)> {
    let root = files.parent()?;
    let gate = lookup(root)?;
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return Some((
            Err(hold.stop_error()),
            Ok(crate::fastdelete::Wipe::default()),
        ));
    }
    if let Err(e) = hold.recheck() {
        hold.stop(e);
        return Some((
            Err(hold.stop_error()),
            Ok(crate::fastdelete::Wipe::default()),
        ));
    }
    let files_fd = hold.files.as_raw_fd();
    let info_fd = hold.info.as_raw_fd();
    Some(crate::fastdelete::wipe_pair_fds(
        files_fd,
        info_fd,
        files,
        info,
        stop,
        keep,
        keep_record,
    ))
}

/// Whether `files/` or `info/` changed while drm ran, for this root.
pub fn root_frozen(root: &Path) -> bool {
    let Some(gate) = lookup(root) else {
        return false;
    };
    let hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    hold.frozen()
}

fn root_of_file(path: &Path) -> Option<PathBuf> {
    path.parent().map(Path::to_path_buf)
}

fn file_name_of(path: &Path) -> Option<OsString> {
    path.file_name().map(OsStr::to_os_string)
}

/// Write `data` as the whole file at `path` through the held root, when
/// one covers `path`'s parent. `Ok(true)` means the hold did it, or did
/// nothing because the trash is stopped. `Ok(false)` means there is no hold.
pub fn write_owned_file(path: &Path, data: &[u8]) -> io::Result<bool> {
    at_root(path, |hold, name| hold.write_whole(name, data))
}

/// Append `line` through the held root. Same `Ok` values as [`write_owned_file`].
pub fn append_owned_file(path: &Path, line: &str) -> io::Result<bool> {
    at_root(path, |hold, name| hold.append(name, line))
}

/// Unlink `path` through the held root. Same `Ok` values as [`write_owned_file`].
pub fn remove_owned_file(path: &Path) -> io::Result<bool> {
    at_root(path, |hold, name| {
        if hold.frozen() {
            return Ok(());
        }
        match unlink_at(hold.root.as_raw_fd(), name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    })
}

fn at_root(path: &Path, f: impl FnOnce(&mut Hold, &OsStr) -> io::Result<()>) -> io::Result<bool> {
    let Some(root) = root_of_file(path) else {
        return Ok(false);
    };
    let Some(name) = file_name_of(path) else {
        return Ok(false);
    };
    let Some(gate) = lookup(&root) else {
        return Ok(false);
    };
    let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return Ok(true);
    }
    f(&mut hold, &name)?;
    Ok(true)
}

/// The lock file of `root`, opened through the held root. `Ok(None)` when
/// no hold covers it. `Err` when the trash is stopped, so the caller does
/// not create the lock by path.
pub fn open_lock_file(root: &Path) -> io::Result<Option<File>> {
    let Some(gate) = lookup(root) else {
        return Ok(None);
    };
    let hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
    if hold.frozen() {
        return Err(hold.stop_error());
    }
    let name = c".rtrash.lock";
    // SAFETY: openat(2) for the lock file. O_NOFOLLOW refuses a symlink
    // planted under that name. The descriptor is owned below.
    let fd = unsafe {
        libc::openat(
            hold.root.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o644,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(File::from(unsafe { OwnedFd::from_raw_fd(fd) })))
}

impl Hold {
    fn write_whole(&self, name: &OsStr, data: &[u8]) -> io::Result<()> {
        let final_name = cstring(name)?;
        let tmp = format!(".{}.{}.tmp", std::process::id(), name.to_string_lossy());
        let tmp_name = cstring(OsStr::new(&tmp))?;
        let fd = open_excl(self.root.as_raw_fd(), &tmp_name)?;
        let mut file = File::from(fd);
        let wrote = file.write_all(data).and_then(|()| file.sync_all());
        if let Err(e) = wrote {
            let _ = unlink_at(self.root.as_raw_fd(), OsStr::new(&tmp));
            return Err(e);
        }
        if let Ok((_, mode)) = stated(self.root.as_raw_fd(), &final_name) {
            if is_reg(mode) {
                let perm = mode & 0o777;
                // SAFETY: fchmod(2) on the temporary, before it is renamed
                // over the existing file, so a mode such as 0600 stays.
                if unsafe { libc::fchmod(file.as_raw_fd(), perm as libc::mode_t) } != 0 {
                    let e = io::Error::last_os_error();
                    drop(file);
                    let _ = unlink_at(self.root.as_raw_fd(), OsStr::new(&tmp));
                    return Err(e);
                }
            }
        }
        drop(file);
        // SAFETY: renameat(2) replaces the name in the held root. A symlink
        // at that name is replaced, not written through.
        let rc = unsafe {
            libc::renameat(
                self.root.as_raw_fd(),
                tmp_name.as_ptr(),
                self.root.as_raw_fd(),
                final_name.as_ptr(),
            )
        };
        if rc != 0 {
            let e = io::Error::last_os_error();
            let _ = unlink_at(self.root.as_raw_fd(), OsStr::new(&tmp));
            return Err(e);
        }
        Ok(())
    }

    fn append(&self, name: &OsStr, line: &str) -> io::Result<()> {
        self.trim_history(name);
        let c = cstring(name)?;
        // SAFETY: openat(2) for an append. O_NOFOLLOW refuses a symlink.
        let fd = unsafe {
            libc::openat(
                self.root.as_raw_fd(),
                c.as_ptr(),
                libc::O_WRONLY
                    | libc::O_CREAT
                    | libc::O_APPEND
                    | libc::O_CLOEXEC
                    | libc::O_NOFOLLOW,
                0o644,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        file.write_all(line.as_bytes())
    }

    /// The history cap, through the held root. A file at or under the cap
    /// is left alone. The newer half is written with [`Self::write_whole`],
    /// which keeps the mode, and the new line is appended after that.
    fn trim_history(&self, name: &OsStr) {
        let Ok(c) = cstring(name) else {
            return;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstatat(2) with AT_SYMLINK_NOFOLLOW, to read the size
        // without following a symlink planted under this name.
        if unsafe {
            libc::fstatat(
                self.root.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return;
        }
        if !is_reg(st.st_mode as libc::mode_t) || (st.st_size as u64) <= crate::trash_history::CAP {
            return;
        }
        let fd = unsafe {
            libc::openat(
                self.root.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return;
        }
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let mut body = String::new();
        if file.read_to_string(&mut body).is_err() {
            return;
        }
        let lines: Vec<&str> = body.lines().collect();
        if lines.is_empty() {
            return;
        }
        let keep = lines[lines.len() / 2..].join("\n") + "\n";
        let _ = self.write_whole(name, keep.as_bytes());
    }
}

fn open_excl(dir: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: openat(2) with O_EXCL, so an existing name is not followed.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o644,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
fn test_gate_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rtrash-drm-{tag}-{n}"));
        fs::create_dir_all(path.join("files")).unwrap();
        fs::create_dir_all(path.join("info")).unwrap();
        path
    }

    #[test]
    fn wants_is_off_until_the_flag_or_a_known_value_asks() {
        for env in [
            None,
            Some(""),
            Some("   "),
            Some("\t"),
            Some("0"),
            Some("off"),
            Some("NO"),
            Some("false"),
            Some("never"),
        ] {
            assert_eq!(wants(false, env), Ok(false), "{env:?}");
        }
        assert_eq!(wants(true, Some("never")), Ok(true));
        assert_eq!(wants(true, Some("sometimes")), Ok(true));
        for env in ["1", "on", "yes", "true", "always", " Always "] {
            assert_eq!(wants(false, Some(env)), Ok(true), "{env}");
        }
        assert_eq!(wants(false, Some("auto")), Err("auto".into()));
        assert_eq!(wants(false, Some(" sometimes ")), Err("sometimes".into()));
    }

    /// A mode 000 directory swapped onto the name is not the pin.
    /// Widening must not write that mode onto the pinned directory.
    #[test]
    fn widen_refuses_a_decoy_directory_mode() {
        let dir = tmp("widen-decoy");
        let files = dir.join("files");
        let payload = files.join("box");
        fs::create_dir(&payload).unwrap();
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o755)).unwrap();
        let parent_c = CString::new(files.as_os_str().as_bytes()).unwrap();
        let parent = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(parent >= 0, "{}", io::Error::last_os_error());
        let parent = unsafe { OwnedFd::from_raw_fd(parent) };
        let name = c"box";
        let pin = open_held(parent.as_raw_fd(), name).unwrap();
        let pinned = id_of(pin.as_raw_fd()).unwrap();
        let aside = files.join("box.aside");
        fs::rename(&payload, &aside).unwrap();
        fs::create_dir(&payload).unwrap();
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o000)).unwrap();
        match widen_directory(parent.as_raw_fd(), name, Some(&pin), pinned) {
            Err(err) => assert!(err.to_string().contains("different file"), "{err}"),
            Ok(_) => panic!("a decoy directory was widened"),
        }
        let mode = fs::symlink_metadata(&aside).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "decoy mode was written onto the pin");
        let _ = fs::set_permissions(&payload, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&dir);
    }

    /// FreeBSD `open` of a symlink with `O_NOFOLLOW` returns `EMLINK`.
    /// macOS and Linux return `ELOOP`.
    /// Both have to take the stat path, or `rm --drm` reports the symlink as changed.
    #[test]
    fn a_symlink_open_refusal_includes_freebsd_emlink() {
        let eloop = io::Error::from_raw_os_error(libc::ELOOP);
        let emlink = io::Error::from_raw_os_error(libc::EMLINK);
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let ioerr = io::Error::from_raw_os_error(libc::EIO);
        assert!(hold_not_opened(&eloop));
        assert_eq!(
            hold_not_opened(&emlink),
            cfg!(target_os = "freebsd"),
            "FreeBSD O_NOFOLLOW on a symlink is EMLINK"
        );
        assert!(hold_not_opened(&denied));
        assert!(!hold_not_opened(&ioerr));
    }

    #[test]
    fn which_skips_a_relative_entry_and_a_file_that_cannot_run() {
        let dir = tmp("which");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let drm = bin.join("drm");
        fs::write(&drm, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&drm, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(bin.join("note"), b"x").unwrap();
        let path = std::env::join_paths([Path::new("relative/dir"), bin.as_path()]).unwrap();
        assert_eq!(which("drm", Some(&path)), Some(drm));
        assert_eq!(which("note", Some(&path)), None);
        assert_eq!(which("drm", None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fifo opened for reading blocks unless the flags say otherwise.
    /// Linux holds it with `O_PATH`, which does not block.
    /// On macOS and FreeBSD the same open is non-blocking.
    #[test]
    fn a_held_open_does_not_block_on_a_fifo() {
        let flags = file_hold_flags();
        assert_ne!(flags & libc::O_NOFOLLOW, 0);
        assert_ne!(flags & libc::O_CLOEXEC, 0);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_ne!(flags & libc::O_PATH, 0);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            assert_ne!(
                flags & libc::O_NONBLOCK,
                0,
                "opening a fifo for reading would block"
            );
            assert_ne!(
                flags & libc::O_NOCTTY,
                0,
                "opening a tty could become the controlling terminal"
            );
        }
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        {
            let search = directory_search_flags();
            assert_ne!(search & libc::O_SEARCH, 0);
            assert_ne!(search & libc::O_DIRECTORY, 0);
            assert_ne!(search & libc::O_NOFOLLOW, 0);
            assert_eq!(
                search & libc::O_NONBLOCK,
                0,
                "a directory hold is not the fifo open"
            );
        }
    }

    /// Search permission pins a directory that read-only open denies.
    /// Mode 0100 and mode 0300 are that case.
    /// Mode 0400 has read and no search, so the read-only open holds it.
    /// Mode 000 is held only with `O_PATH`, on Linux and Android.
    #[test]
    fn directory_pins_follow_search_and_read_bits() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("dir-bits");
        let gate = bind(&root).unwrap();
        let files = root.join("files");
        let cases = [
            ("search", 0o100, true),
            ("write", 0o300, true),
            ("read", 0o400, true),
            (
                "none",
                0o000,
                cfg!(any(target_os = "linux", target_os = "android")),
            ),
        ];
        for (name, mode, want) in cases {
            let path = files.join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let mut hold = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = hold.pin_unnoted(OsStr::new(name)) {
                panic!("{name} mode {mode:o}: {e}");
            }
            let got = hold.pinned.contains_key(OsStr::new(name));
            assert_eq!(got, want, "{name} mode {mode:o}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        disarm();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_replaced_files_directory_fails_the_recheck() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("recheck");
        let gate = bind(&root).unwrap();
        let real = root.join("files.real");
        fs::rename(root.join("files"), &real).unwrap();
        fs::create_dir(root.join("files")).unwrap();
        let err = {
            let hold = gate.inner.lock().unwrap();
            hold.recheck().unwrap_err()
        };
        let text = err.to_string();
        assert!(text.contains("changed while drm ran"), "{text}");
        assert!(text.contains("different directory"), "{text}");
        fs::rename(root.join("files"), root.join("files.new")).unwrap();
        fs::rename(&real, root.join("files")).unwrap();
        symlink(root.join("files.new"), root.join("info.swapped")).unwrap();
        fs::rename(root.join("info"), root.join("info.real")).unwrap();
        fs::rename(root.join("info.swapped"), root.join("info")).unwrap();
        let err = {
            let hold = gate.inner.lock().unwrap();
            hold.recheck().unwrap_err()
        };
        assert!(err.to_string().contains("symbolic link"), "{}", err);
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    /// The third vector is the names whose payloads were removed.
    /// When the recheck stops the delete, that vector stays empty,
    /// so `-v` does not print `removed` for a directory that stayed.
    #[test]
    fn commit_pins_removes_no_name_when_the_recheck_stops() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("pins-stop");
        let _gate = bind(&root).unwrap();
        let files = root.join("files");
        fs::rename(&files, root.join("files.real")).unwrap();
        fs::create_dir(&files).unwrap();
        let pins = vec![PayloadPin {
            name: OsString::from("box"),
            id: Id { dev: 1, ino: 1 },
            spawned: true,
        }];
        let (removed, failed, removed_names) = commit_pins(&files, &root.join("info"), &pins);
        assert_eq!(removed, 0);
        assert!(removed_names.is_empty(), "{removed_names:?}");
        assert!(
            failed
                .iter()
                .any(|(_, err)| err.to_string().contains("different directory")),
            "{failed:?}"
        );
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    /// A hold that already stopped removes no name.
    /// The first call stops on the recheck.
    /// The second call takes the frozen return.
    #[test]
    fn commit_pins_removes_no_name_when_the_hold_is_already_stopped() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("pins-frozen");
        let _gate = bind(&root).unwrap();
        let files = root.join("files");
        fs::rename(&files, root.join("files.real")).unwrap();
        fs::create_dir(&files).unwrap();
        let pins = vec![PayloadPin {
            name: OsString::from("box"),
            id: Id { dev: 1, ino: 1 },
            spawned: true,
        }];
        let info = root.join("info");
        let _ = commit_pins(&files, &info, &pins);
        let (removed, failed, removed_names) = commit_pins(&files, &info, &pins);
        assert_eq!(removed, 0);
        assert!(removed_names.is_empty(), "{removed_names:?}");
        assert!(
            failed
                .iter()
                .any(|(_, err)| err.to_string().contains("different directory")),
            "{failed:?}"
        );
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    /// A files path with no parent removes nothing.
    /// The third vector stays empty.
    #[test]
    fn commit_pins_removes_no_name_when_files_has_no_parent() {
        let pins = vec![PayloadPin {
            name: OsString::from("box"),
            id: Id { dev: 1, ino: 1 },
            spawned: true,
        }];
        let (removed, failed, removed_names) =
            commit_pins(Path::new("/"), Path::new("/info"), &pins);
        assert_eq!(removed, 0);
        assert!(failed.is_empty(), "{failed:?}");
        assert!(removed_names.is_empty(), "{removed_names:?}");
    }

    /// A trash with no hold removes nothing.
    /// The third vector stays empty, and the payload stays.
    #[test]
    fn commit_pins_removes_no_name_when_the_trash_has_no_hold() {
        let root = tmp("pins-no-hold");
        let pins = vec![PayloadPin {
            name: OsString::from("box"),
            id: Id { dev: 1, ino: 1 },
            spawned: true,
        }];
        let (removed, failed, removed_names) =
            commit_pins(&root.join("files"), &root.join("info"), &pins);
        assert_eq!(removed, 0);
        assert!(failed.is_empty(), "{failed:?}");
        assert!(removed_names.is_empty(), "{removed_names:?}");
        assert!(root.join("files").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    /// A payload whose delete fails is not named as removed.
    /// The pin does not match the directory, so `remove_pinned` fails.
    #[test]
    fn commit_pins_removes_no_name_when_the_delete_fails() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("pins-delete-fails");
        let _gate = bind(&root).unwrap();
        let files = root.join("files");
        fs::create_dir(files.join("box")).unwrap();
        fs::write(files.join("box/a"), b"a").unwrap();
        fs::write(root.join("info/box.trashinfo"), b"[Trash Info]\n").unwrap();
        let pins = vec![PayloadPin {
            name: OsString::from("box"),
            id: Id { dev: 1, ino: 1 },
            spawned: true,
        }];
        let (removed, failed, removed_names) = commit_pins(&files, &root.join("info"), &pins);
        assert_eq!(removed, 0);
        assert!(removed_names.is_empty(), "{removed_names:?}");
        assert!(!failed.is_empty(), "{failed:?}");
        assert_eq!(fs::read(files.join("box/a")).unwrap(), b"a");
        assert!(root.join("info/box.trashinfo").is_file());
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unarmed_delete_does_not_open_a_hold() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("off");
        let payload = root.join("files/payload");
        fs::create_dir(&payload).unwrap();
        assert!(handled_remove(&payload).is_none());
        assert!(lookup(&root).is_none());
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_held_rewrite_keeps_the_existing_mode() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("mode");
        let total = root.join("rtrash-total");
        fs::write(&total, b"old").unwrap();
        fs::set_permissions(&total, fs::Permissions::from_mode(0o600)).unwrap();
        let _gate = bind(&root).unwrap();
        assert!(write_owned_file(&total, b"new").unwrap());
        let mode = fs::symlink_metadata(&total).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_held_append_trims_past_the_cap() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("hist");
        let hist = root.join("rtrash-history");
        let line = "1 empty 1 1\n";
        let mut body = String::new();
        while body.len() <= crate::trash_history::CAP as usize {
            body.push_str(line);
        }
        let before = body.len();
        fs::write(&hist, &body).unwrap();
        let _gate = bind(&root).unwrap();
        assert!(append_owned_file(&hist, "9 empty 1 1\n").unwrap());
        let after = fs::read_to_string(&hist).unwrap();
        assert!(after.len() < before, "{} vs {before}", after.len());
        assert!(after.contains("9 empty 1 1"), "{after}");
        assert!(
            after.len() <= crate::trash_history::CAP as usize + 64,
            "{}",
            after.len()
        );
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    /// A pin with no name left is not described as still present.
    /// The error names the quarantine directory.
    #[test]
    fn a_deleted_pin_names_the_quarantine_directory() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tmp("gone-pin");
        let note = dir.join("files/note");
        fs::write(&note, b"NOTE").unwrap();
        let opened = CString::new(note.as_os_str().as_bytes()).unwrap();
        let fd = unsafe { libc::open(opened.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let pin = unsafe { OwnedFd::from_raw_fd(fd) };
        fs::remove_file(&note).unwrap();
        let err = different_entry(&pin, &dir.join("files"), OsStr::new("note.q"));
        let text = err.to_string();
        assert!(
            text.contains("; the payload has no name left; the quarantine directory is"),
            "{text}"
        );
        assert!(!text.contains("still at"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `F_GETPATH` follows a directory that was renamed while its
    /// descriptor stayed open. A path is kept only when it still names
    /// that inode. After unlink, a different inode at a reported path
    /// is not where the payload still is.
    #[cfg(target_os = "macos")]
    #[test]
    fn descriptor_path_keeps_only_the_pinned_inode() {
        use std::os::unix::ffi::OsStrExt;
        let dir = fs::canonicalize(tmp("getpath")).unwrap();
        let box_dir = dir.join("files/box");
        fs::create_dir(&box_dir).unwrap();
        let opened = CString::new(box_dir.as_os_str().as_bytes()).unwrap();
        let fd = unsafe {
            libc::open(
                opened.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let pin = unsafe { OwnedFd::from_raw_fd(fd) };
        let aside = dir.join("files/box.aside");
        fs::rename(&box_dir, &aside).unwrap();
        assert_eq!(descriptor_path(pin.as_raw_fd()).expect("F_GETPATH"), aside);
        fs::create_dir(&box_dir).unwrap();
        assert_eq!(
            descriptor_path(pin.as_raw_fd()).expect("renamed pin"),
            aside
        );
        fs::remove_dir(&aside).unwrap();
        assert!(
            descriptor_path(pin.as_raw_fd()).is_none(),
            "a stale path must not name a different inode"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// APFS keeps a removed directory's link count at 2 while the
    /// descriptor is open, and that directory lists nothing.
    /// A live directory lists `.` and `..`, so a count that did not
    /// drop is not a removal.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_removed_directory_counts_when_its_link_count_stays() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tmp("unlisted");
        let box_dir = dir.join("files/box");
        fs::create_dir(&box_dir).unwrap();
        let parent = CString::new(dir.join("files").as_os_str().as_bytes()).unwrap();
        let name = c"box";
        let pfd = unsafe {
            libc::open(
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(pfd >= 0, "{}", io::Error::last_os_error());
        let parent_fd = unsafe { OwnedFd::from_raw_fd(pfd) };
        let fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let pin = unsafe { OwnedFd::from_raw_fd(fd) };
        assert!(!directory_unlisted(&pin), "a live directory lists . and ..");
        let before = link_count(pin.as_raw_fd()).unwrap();
        let rc =
            unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        let after = link_count(pin.as_raw_fd()).unwrap();
        let dropped = after < before;
        let unlisted = directory_unlisted(&pin);
        assert!(
            dropped || unlisted,
            "before {before} after {after} unlisted {unlisted}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stayed count is a removal only together with the later stat.
    /// A count that is already zero is not a removal.
    /// An empty listing does not change that.
    /// A directory that lists nothing is a removal when the count stays.
    /// That last case is what macOS uses for a removed directory.
    #[test]
    fn count_is_removal_keeps_the_later_stat_the_drop_and_the_unlisted_arm() {
        assert!(!count_is_removal(true, 0, 0, false));
        assert!(!count_is_removal(true, 0, 0, true));
        assert!(!count_is_removal(false, 2, 0, false));
        assert!(!count_is_removal(false, 2, 0, true));
        assert!(count_is_removal(true, 2, 2, true));
        assert!(!count_is_removal(true, 2, 2, false));
        assert!(count_is_removal(true, 2, 1, false));
        assert!(count_is_removal(true, 1, 0, false));
        assert!(unnamed(0, false));
        assert!(!unnamed(2, false));
        assert!(unnamed(2, true));
    }

    /// Open `files/name` and return the parent descriptor, the pin and
    /// the pin's link count.
    #[cfg(target_os = "macos")]
    fn held_directory(dir: &Path, name: &CStr) -> (OwnedFd, OwnedFd, u64) {
        use std::os::unix::ffi::OsStrExt;
        let parent = CString::new(dir.join("files").as_os_str().as_bytes()).unwrap();
        let pfd = unsafe {
            libc::open(
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(pfd >= 0, "{}", io::Error::last_os_error());
        let parent_fd = unsafe { OwnedFd::from_raw_fd(pfd) };
        let fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let pin = unsafe { OwnedFd::from_raw_fd(fd) };
        let before = link_count(pin.as_raw_fd()).unwrap();
        (parent_fd, pin, before)
    }

    /// Removing the unlisted arm makes this `Err` on APFS.
    /// A file system that drops the count still returns `Ok` through the drop.
    /// The test then checks that a stayed count did list nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn unlink_if_still_pin_accepts_an_unlisted_directory() {
        let dir = tmp("unlink-unlisted");
        fs::create_dir(dir.join("files/box")).unwrap();
        let name = c"box";
        let (parent, pin, before) = held_directory(&dir, name);
        let got = unlink_if_still_pin(
            parent.as_raw_fd(),
            name,
            OsStr::new("box"),
            &pin,
            &dir.join("files"),
        );
        let after = link_count(pin.as_raw_fd()).unwrap();
        assert!(got.is_ok(), "{}", got.unwrap_err());
        if after >= before {
            assert!(
                directory_unlisted(&pin),
                "before {before} after {after} stayed without an empty listing"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// `gone_if_unlinked` uses the same unlisted arm as the unlink.
    /// On APFS the count stays, so dropping that arm leaves `Err`.
    #[cfg(target_os = "macos")]
    #[test]
    fn gone_if_unlinked_accepts_an_unlisted_directory() {
        let _serial = test_gate_lock();
        disarm();
        let root = tmp("gone-unlisted");
        fs::create_dir(root.join("files/box")).unwrap();
        let gate = bind(&root).unwrap();
        let name = OsStr::new("box");
        let outcome = {
            let mut hold = gate.inner.lock().unwrap();
            hold.pin_unnoted(name).unwrap();
            let c = cstring(name).unwrap();
            let before = link_count(hold.pinned.get(name).unwrap().as_raw_fd()).unwrap();
            let rc =
                unsafe { libc::unlinkat(hold.files.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            let after = link_count(hold.pinned.get(name).unwrap().as_raw_fd()).unwrap();
            let detail = match hold.gone_if_unlinked(name) {
                Ok(After::Gone) => None,
                Ok(After::Native(_, _)) => Some("stayed native".to_string()),
                Err(e) => Some(e.to_string()),
            };
            let unlisted = hold.pinned.get(name).is_some_and(directory_unlisted);
            (before, after, detail, unlisted)
        };
        let (before, after, detail, unlisted) = outcome;
        assert!(detail.is_none(), "{detail:?} before {before} after {after}");
        if after >= before {
            assert!(unlisted, "before {before} after {after}");
        }
        disarm();
        let _ = fs::remove_dir_all(&root);
    }

    /// A stayed count with no readable path is "no name left".
    /// Dropping the unlisted arm reports that the payload's path could not be read.
    #[cfg(target_os = "macos")]
    #[test]
    fn different_entry_names_an_unlisted_directory_as_gone() {
        let dir = tmp("entry-unlisted");
        fs::create_dir(dir.join("files/box")).unwrap();
        let name = c"box";
        let (parent, pin, before) = held_directory(&dir, name);
        let rc = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        let after = link_count(pin.as_raw_fd()).unwrap();
        let text = different_entry(&pin, &dir.join("files"), OsStr::new("box")).to_string();
        assert!(text.contains("has no name left"), "{text}");
        assert!(!text.contains("still at"), "{text}");
        assert!(!text.contains("payload's path could not be read"), "{text}");
        if after >= before {
            assert!(directory_unlisted(&pin), "before {before} after {after}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The quarantine directory stays the name we created, under the trash root.
    /// A nested directory is not that directory.
    /// A directory moved out of the trash is not that name.
    /// On Linux a bind mount of another directory is not the same mount.
    #[test]
    fn quarantine_directory_has_to_stay_inside_the_trash() {
        #[cfg(target_os = "linux")]
        if std::env::var_os("RTRASH_TEST_QUARANTINE_MOUNT").is_some() {
            reject_a_bind_mounted_quarantine();
            return;
        }
        let dir = tmp("q-inside");
        let root_c = CString::new(dir.as_os_str().as_bytes()).unwrap();
        let root_fd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(root_fd >= 0, "{}", io::Error::last_os_error());
        let root_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
        let (qfd, qname) = create_quarantine(root_fd.as_raw_fd()).unwrap();
        assert!(quarantine_is_inside(root_fd.as_raw_fd(), qfd.as_raw_fd(), &qname).unwrap());
        fs::create_dir_all(dir.join("nested/child")).unwrap();
        let nested = open_dir_nofollow(root_fd.as_raw_fd(), c"nested").unwrap();
        let child = open_dir_nofollow(nested.as_raw_fd(), c"child").unwrap();
        assert!(!quarantine_is_inside(root_fd.as_raw_fd(), child.as_raw_fd(), c"nested").unwrap());
        let outside = std::env::temp_dir().join(format!("rtrash-drm-q-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir(&outside).unwrap();
        let qpath = dir.join(OsStr::from_bytes(qname.to_bytes()));
        fs::rename(&qpath, outside.join("escaped")).unwrap();
        assert!(!quarantine_is_inside(root_fd.as_raw_fd(), qfd.as_raw_fd(), &qname).unwrap());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
        #[cfg(target_os = "linux")]
        {
            // A host that cannot make a user and mount namespace skips
            // only this bind-mount probe.
            let probe = Command::new("unshare")
                .args(["--user", "--map-root-user", "--mount", "--", "true"])
                .output();
            if matches!(probe, Ok(ref out) if out.status.success()) {
                let exe = std::env::current_exe().unwrap();
                let out = Command::new("unshare")
                    .args(["--user", "--map-root-user", "--mount", "--"])
                    .arg(&exe)
                    .arg("drm::tests::quarantine_directory_has_to_stay_inside_the_trash")
                    .arg("--exact")
                    .env("RTRASH_TEST_QUARANTINE_MOUNT", "1")
                    .output()
                    .expect("unshare");
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success() && stdout.contains("1 passed"),
                    "stdout {stdout}\nstderr {stderr}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn reject_a_bind_mounted_quarantine() {
        let dir = tmp("q-mount");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("marker"), b"OUT").unwrap();
        let root_c = CString::new(dir.as_os_str().as_bytes()).unwrap();
        let root_fd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(root_fd >= 0, "{}", io::Error::last_os_error());
        let root_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
        let name = cstring(OsStr::new("mounted")).unwrap();
        let rc = unsafe { libc::mkdirat(root_fd.as_raw_fd(), name.as_ptr(), 0o700) };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        let mounted = dir.join("mounted");
        let status = Command::new("mount")
            .arg("--bind")
            .arg(&outside)
            .arg(&mounted)
            .status()
            .unwrap();
        assert!(status.success(), "bind mount failed");
        let fd = open_dir_at(root_fd.as_raw_fd(), &name).unwrap();
        let inside = quarantine_is_inside(root_fd.as_raw_fd(), fd.as_raw_fd(), &name).unwrap();
        assert!(
            !inside,
            "a bind mount was taken as the quarantine directory"
        );
        let _ = Command::new("umount").arg(&mounted).status();
        let _ = fs::remove_dir_all(&dir);
    }

    /// An open that fails before drm starts does not say files/ changed while drm ran.
    /// The payload path is the one err_path shows.
    #[test]
    fn open_failed_names_the_payload_and_does_not_say_drm_changed_it() {
        let root = Path::new("/trash");
        let name = OsStr::new("box\nnext");
        let err = open_failed(root, name, &io::Error::from(io::ErrorKind::NotFound));
        let text = err.to_string();
        let shown = crate::util::err_path(&root.join("files").join(name));
        assert!(
            text.contains(&format!("'{shown}' could not be opened")),
            "{text}"
        );
        assert!(!text.contains("changed while drm ran"), "{text}");
    }

    /// `delete_saved` leaves a different entry in the open quarantine directory.
    /// After that directory moves, the error must not name a decoy or a symlink
    /// planted at the old quarantine path.
    #[test]
    fn delete_saved_does_not_name_a_swapped_quarantine_inode() {
        let root = fs::canonicalize(tmp("saved-swap")).unwrap();
        let files = open_dir_path(&root.join("files")).unwrap();
        let qdir = root.join("q");
        fs::create_dir(&qdir).unwrap();
        let qfd = open_dir_path(&qdir).unwrap();
        let unique = OsStr::new("i1");
        let unique_c = c"i1";
        fs::write(qdir.join(unique), b"OTHER").unwrap();

        let aside = root.join("q.aside");
        fs::rename(&qdir, &aside).unwrap();
        fs::create_dir(&qdir).unwrap();
        let decoy = qdir.join(unique);
        let moved = aside.join(unique);
        fs::write(&decoy, b"SECRET").unwrap();

        let got = Captured {
            root: &root,
            name: OsStr::new("box"),
            files: files.as_raw_fd(),
            name_c: c"box",
            qfd: qfd.as_raw_fd(),
            unique_c,
            qdir: &qdir,
            unique,
        };
        let err = delete_saved(&got, Id { dev: 0, ino: 0 })
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains(&format!("left '{}'", decoy.display())),
            "named the decoy inode\n{err}"
        );
        if cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        )) {
            assert!(
                err.contains(&format!("left '{}'", moved.display())),
                "moved quarantine path not named\n{err}"
            );
        } else {
            assert!(!err.contains("; left '"), "unexpected path\n{err}");
        }

        // A symlink planted at the old quarantine path is not followed.
        fs::remove_file(&decoy).unwrap();
        symlink(&moved, &decoy).unwrap();
        let err = delete_saved(&got, Id { dev: 0, ino: 0 })
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains(&format!("left '{}'", decoy.display())),
            "followed symlink at old quarantine path\n{err}"
        );
        if cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        )) {
            assert!(
                err.contains(&format!("left '{}'", moved.display())),
                "moved quarantine path not named after symlink\n{err}"
            );
        }

        // When the entry in the open quarantine directory is gone, no path is named.
        fs::remove_file(&moved).unwrap();
        assert!(quarantined_entry_path(qfd.as_raw_fd(), &qdir, unique_c, unique).is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
