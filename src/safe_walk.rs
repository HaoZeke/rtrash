//! Descriptor walk for a permanent delete.
//!
//! Unix opens each directory with `openat` (`O_DIRECTORY`, `O_NOFOLLOW`,
//! `O_CLOEXEC`) and stats each name with `fstatat` (`AT_SYMLINK_NOFOLLOW`).
//! Checks use that descriptor. `st_dev` and the mount id are compared with
//! the parent before a directory is read, a child is opened, or a name is
//! unlinked. On Linux and Android the id is `statx` `STATX_MNT_ID`, or
//! mountinfo after `ENOSYS`. A same-device file bind has a different id.
//!
//! A stat error other than a missing name, or a directory-read error,
//! returns before `commit`, so nothing is unlinked. A denied directory
//! below the operand is kept while its siblings are removed (`open_up`
//! set). A check (`check_in` / `check_tree`) leaves `open_up` and
//! `operand` false, so a denied directory open (`EACCES` or `EPERM`)
//! returns that error and unlinks nothing. A delete sets `operand` and
//! opens the operand before `open_up`. `open_dir_at` still calls
//! `grant_named` while `operand` is set, so an operand whose hold succeeds
//! is opened up and removed. A denied operand that the hold does not open
//! returns at `unlink_in` before any unlink and keeps everything. With
//! `open_up` set, `classify` keeps that directory, with no children:
//! commit records the error, removes the siblings, and returns the first
//! error.
//! [`Decision::Refuse`], and an error while unlinking, leave that name,
//! continue classified siblings, and return the first error.
//! [`UnlinkHook::before_unlink`] runs before each `unlinkat`, and the last
//! call before `unlinkat` is `fstatat` of that name. A hold that misses
//! leaves the file, prints the path and the OS error, and returns that
//! error. A hold that opens a different inode leaves the file and returns
//! the changed-entry error. `ELOOP` returns the changed-entry error and
//! the name stays in place. `EACCES` and `EPERM` from a file open leave the
//! file, print the path and the OS error, and return that error
//! (<https://github.com/HaoZeke/rtrash/issues/49>). On a delete, a directory
//! inside the operand that is still denied does the same for that
//! directory: it stays, the warning names it, and its siblings are still
//! removed. `open_dir_at` still calls `grant_named` while `operand` is
//! set, so an operand whose hold succeeds is opened up and removed. A
//! denied operand that the hold does not open, and any denial on a check,
//! returns the error and removes nothing. The walk
//! holds no descriptor for a refused entry, so it does not unlink it. A
//! symlink is unlinked as itself.
//! A name created after classification is not in the plan.
//!
//! An owned directory that lacks owner rwx is widened for the operand and
//! for a directory inside it, never for the operand's parent. Linux and
//! Android open it `O_PATH|O_NOFOLLOW|O_DIRECTORY`, check device, inode and
//! type against the stat already taken, and `chmod` `/proc/self/fd/N`.
//! `fchmod` on `O_PATH` is `EBADF`, and `fchmodat` with a zero flag follows
//! a symlink, so neither is used. Each mode is restored unless that
//! directory is unlinked. macOS has no directory `O_PATH`. FreeBSD has
//! `O_PATH` (`0x00400000`) and the file hold uses it, but the directory
//! hold uses `O_SEARCH` so `fchmod` can run. Both hold an owned directory
//! with `O_SEARCH`, `O_DIRECTORY` and `O_NOFOLLOW`, check device, inode
//! and type, and `fchmod` that descriptor. On macOS and FreeBSD, search
//! permission is enough, so modes
//! 0311 and 0100 are widened and the walk opens the directory again for
//! reading. A mode of 000 has no search bit on those two systems, so the
//! open fails and the mode stays. Linux and Android hold a mode of 000
//! with `O_PATH` and remove it. A directory this user does not own is not
//! widened. The directory's path name is not passed to chmod; Linux and
//! Android chmod `/proc/self/fd/N`. A target that is not Linux, Android,
//! macOS, or FreeBSD keeps the read-only open and refuses a directory it
//! cannot read.
//! FreeBSD's regular-file hold uses `O_PATH`, as on Linux. Neither opens a
//! non-directory for a mount id, so a same-device file bind is not seen.
//!
//! Windows keeps [`crate::win_recycle::remove_forcing`]. The hook runs once
//! for the operand. There is no directory descriptor, no mount id, and no
//! held file descriptor.
//!
//! A process can open the name after `before_unlink` returns and before
//! `unlinkat`; that window stays open.

#[cfg(unix)]
use std::ffi::CStr;
use std::ffi::OsStr;
use std::io;
use std::path::Path;

pub enum Decision {
    Unlink,
    Skip,
    Refuse(io::Error),
}

#[cfg(unix)]
pub trait UnlinkHook {
    fn before_unlink(
        &mut self,
        parent_fd: std::os::fd::RawFd,
        name: &CStr,
        st: &libc::stat,
    ) -> Decision;

    /// When true, this directory is checked as soon as it is opened,
    /// and a refusal of it or of any direct child leaves every name in
    /// it. Each name that is still unlinked is checked again immediately
    /// before its `unlinkat`.
    fn keeps_directory(&self) -> bool {
        false
    }
}

#[cfg(windows)]
pub trait UnlinkHook {
    fn before_unlink(
        &mut self,
        parent_fd: &Path,
        name: &std::ffi::OsStr,
        st: &std::fs::Metadata,
    ) -> Decision;
}

/// Hook that unlinks every name.
pub struct Allow;

#[cfg(unix)]
impl UnlinkHook for Allow {
    fn before_unlink(
        &mut self,
        _parent_fd: std::os::fd::RawFd,
        _name: &CStr,
        _st: &libc::stat,
    ) -> Decision {
        Decision::Unlink
    }
}

#[cfg(windows)]
impl UnlinkHook for Allow {
    fn before_unlink(
        &mut self,
        _parent_fd: &Path,
        _name: &OsStr,
        _st: &std::fs::Metadata,
    ) -> Decision {
        Decision::Unlink
    }
}

/// Remove `path` (a file, a symlink, or a directory tree). A missing path
/// is success. A symlink is removed as a symlink.
pub fn unlink_tree(path: &Path, hook: &mut dyn UnlinkHook) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::unlink_tree(path, hook)
    }
    #[cfg(windows)]
    {
        windows::unlink_tree(path, hook)
    }
}

/// Remove `name` from the open directory `parent`. `err_at` is that name's
/// path, used only in errors.
#[cfg(unix)]
pub fn unlink_in(
    parent: std::os::fd::RawFd,
    name: &OsStr,
    err_at: &Path,
    hook: &mut dyn UnlinkHook,
) -> io::Result<()> {
    unix::unlink_in(parent, name, err_at, hook, None)
}

/// [`unlink_in`] that deletes only when `name` is still device `dev` and
/// inode `ino`. A different inode, or a missing name, deletes nothing.
#[cfg(unix)]
pub fn unlink_in_if(
    parent: std::os::fd::RawFd,
    name: &OsStr,
    err_at: &Path,
    hook: &mut dyn UnlinkHook,
    dev: u64,
    ino: u64,
) -> io::Result<()> {
    unix::unlink_in(parent, name, err_at, hook, Some((dev, ino)))
}

/// Classify `path` the way `unlink_tree` does and unlink nothing.
/// No mode is changed: a directory this user cannot open or list
/// is an error.
#[cfg(unix)]
pub fn check_tree(path: &Path) -> io::Result<()> {
    unix::check_tree(path)
}

/// [`check_tree`] for a name in a directory that is already open.
/// The walk starts at `parent` and does not look `name` up by path.
#[cfg(unix)]
pub fn check_tree_at(parent: std::os::fd::RawFd, name: &OsStr, err_at: &Path) -> io::Result<()> {
    unix::check_at(parent, name, err_at).map_err(unix::as_check)
}

// `mode_t` is `u16` on macOS and `st_dev` is not `u64` on every Unix.
// The casts are no-ops on Linux.
#[allow(clippy::unnecessary_cast)]
#[cfg(unix)]
mod unix {
    use super::{Decision, UnlinkHook};
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    const FD_BUDGET: usize = 16;
    const MOUNT_MSG: &str = "refusing to unlink an entry on another device or mount";
    const CHANGED_MSG: &str = "the entry changed between the check and the unlink";

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const STATX_MNT_ID: libc::c_uint = 0x1000;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const AT_EMPTY_PATH: libc::c_int = 0x1000;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const AT_NO_AUTOMOUNT: libc::c_int = 0x800;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct MountId(u64, u64);

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Id {
        dev: u64,
        ino: u64,
        ty: u32,
    }

    struct Node {
        name: CString,
        id: Id,
        children: Vec<Node>,
    }

    impl Default for Node {
        fn default() -> Self {
            Node {
                name: CString::default(),
                id: Id {
                    dev: 0,
                    ino: 0,
                    ty: 0,
                },
                children: Vec::new(),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    struct MountLook {
        no_statx: bool,
        table: Option<Vec<(u64, PathBuf)>>,
        open_up: bool,
        operand: bool,
        grants: Grants,
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    struct MountLook {
        open_up: bool,
        operand: bool,
        grants: Grants,
    }

    fn mount_look() -> MountLook {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            MountLook {
                no_statx: false,
                table: None,
                open_up: false,
                operand: false,
                grants: Grants::new(),
            }
        }
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        {
            MountLook {
                open_up: false,
                operand: false,
                grants: Grants::new(),
            }
        }
    }

    #[derive(Debug)]
    struct AtPath {
        path: PathBuf,
        err: io::Error,
    }

    impl std::fmt::Display for AtPath {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // `empty` stores this string and prints it raw, so a control
            // character in a child name has to be gone here.
            let raw = self.path.display().to_string();
            let shown = crate::util::scrub(&raw);
            write!(f, "{shown}: {}", self.err)
        }
    }

    impl std::error::Error for AtPath {}

    fn tagged(path: &Path, e: io::Error) -> io::Error {
        if e.get_ref().is_some_and(|r| r.is::<AtPath>()) {
            return e;
        }
        io::Error::new(
            e.kind(),
            AtPath {
                path: path.to_path_buf(),
                err: e,
            },
        )
    }

    fn mount_err() -> io::Error {
        io::Error::other(MOUNT_MSG)
    }

    fn changed_err() -> io::Error {
        io::Error::other(CHANGED_MSG)
    }

    fn missing(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::NotFound
    }

    fn cstring_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn ifmt(mode: libc::mode_t) -> u32 {
        (mode & libc::S_IFMT) as u32
    }

    fn id_of(st: &libc::stat) -> Id {
        Id {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            ty: ifmt(st.st_mode),
        }
    }

    fn same(st: &libc::stat, id: Id) -> bool {
        id_of(st) == id
    }

    fn fresh(dirfd: RawFd, name: &CStr, id: Id, at: &Path) -> io::Result<Option<libc::stat>> {
        match fstat_name(dirfd, name) {
            Ok(st) if same(&st, id) => Ok(Some(st)),
            Ok(_) => Err(tagged(at, changed_err())),
            Err(e) if missing(&e) => Ok(None),
            Err(e) => Err(tagged(at, e)),
        }
    }

    fn is_dir(id: Id) -> bool {
        id.ty == libc::S_IFDIR as u32
    }

    fn is_reg(id: Id) -> bool {
        id.ty == libc::S_IFREG as u32
    }

    fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    fn fstat_name(dirfd: RawFd, name: &CStr) -> io::Result<libc::stat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    fn dir_flags() -> libc::c_int {
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }

    struct Grant {
        fd: OwnedFd,
        dev: u64,
        ino: u64,
        old: u32,
    }

    struct Grants {
        items: Vec<Grant>,
    }

    impl Grants {
        fn new() -> Self {
            Grants { items: Vec::new() }
        }

        fn forget(&mut self, dev: u64, ino: u64) {
            self.items.retain(|g| g.dev != dev || g.ino != ino);
        }
    }

    impl Drop for Grants {
        fn drop(&mut self) {
            for g in self.items.drain(..).rev() {
                let _ = chmod_fd(g.fd.as_raw_fd(), g.old as libc::mode_t);
            }
        }
    }

    fn chmod_fd(fd: RawFd, mode: libc::mode_t) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let link = CString::new(format!("/proc/self/fd/{fd}"))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            if unsafe { libc::chmod(link.as_ptr(), mode) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            if unsafe { libc::fchmod(fd, mode) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub type SeamFn = fn(RawFd, &CStr);
    /// What [`FAIL_HOLD_OPEN`] injects in place of `openat`.
    #[cfg(test)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum HoldOpenFail {
        Off,
        /// The open returns `EIO`.
        Error,
        /// The open returns a different inode.
        Mismatch,
        /// The open returns `EACCES`.
        Denied,
    }
    #[cfg(test)]
    thread_local! {
        pub static BEFORE_DIR_OPEN: std::cell::Cell<Option<SeamFn>> =
            const { std::cell::Cell::new(None) };
        pub static BEFORE_GRANT: std::cell::Cell<Option<SeamFn>> =
            const { std::cell::Cell::new(None) };
        pub static AFTER_WIDEN: std::cell::Cell<Option<fn(RawFd)>> =
            const { std::cell::Cell::new(None) };
        pub static FAIL_GRANT_DUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub static FAIL_HOLD_OPEN: std::cell::Cell<HoldOpenFail> =
            const { std::cell::Cell::new(HoldOpenFail::Off) };
        /// Runs when [`FAIL_HOLD_OPEN`] fires, before the walk returns.
        /// A test uses it to replace the name the hold just refused.
        pub static HOLD_OPEN_SWAP: std::cell::Cell<Option<SeamFn>> =
            const { std::cell::Cell::new(None) };
        pub static HOLD_MISS_LINE: std::cell::Cell<Option<String>> =
            const { std::cell::Cell::new(None) };
    }

    #[cfg(test)]
    fn note_dir_open(parent: RawFd, name: &CStr) {
        if let Some(f) = BEFORE_DIR_OPEN.with(|c| c.get()) {
            f(parent, name);
        }
    }
    #[cfg(not(test))]
    fn note_dir_open(_parent: RawFd, _name: &CStr) {}

    #[cfg(test)]
    fn note_grant(parent: RawFd, name: &CStr) {
        if let Some(f) = BEFORE_GRANT.with(|c| c.get()) {
            f(parent, name);
        }
    }
    #[cfg(not(test))]
    fn note_grant(_parent: RawFd, _name: &CStr) {}

    #[cfg(test)]
    fn note_widened(fd: RawFd) {
        if let Some(f) = AFTER_WIDEN.with(|c| c.get()) {
            f(fd);
        }
    }
    #[cfg(not(test))]
    fn note_widened(_fd: RawFd) {}

    fn remember(fd: OwnedFd, st: &libc::stat, old: u32, look: &mut MountLook) {
        look.grants.items.push(Grant {
            fd,
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            old,
        });
    }

    /// Duplicate `fd` and record `old` before the mode changes. Drop restores
    /// through that descriptor. A failed duplicate puts `old` back through
    /// the same fd before returning the error.
    fn grant_held(fd: RawFd, st: &libc::stat, old: u32, look: &mut MountLook) -> io::Result<()> {
        let kept = match dup_grant(fd) {
            Ok(kept) => kept,
            Err(e) => {
                let _ = chmod_fd(fd, old as libc::mode_t);
                return Err(e);
            }
        };
        remember(kept, st, old, look);
        chmod_fd(fd, (old | 0o700) as libc::mode_t)?;
        note_widened(fd);
        Ok(())
    }

    fn dup_grant(fd: RawFd) -> io::Result<OwnedFd> {
        #[cfg(test)]
        if FAIL_GRANT_DUP.with(|c| c.replace(false)) {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    fn grant_open_fd(fd: RawFd, look: &mut MountLook) -> io::Result<()> {
        let st = fstat_fd(fd)?;
        if !owned_dir_short_of_rwx(&st) {
            return Ok(());
        }
        grant_held(fd, &st, (st.st_mode & 0o7777) as u32, look)
    }

    /// Open the directory and check it is `expected` before any chmod.
    /// Linux and Android use `O_PATH`, which opens a mode of 000. The
    /// following chmod goes through `/proc/self/fd/N`, not `fchmod`,
    /// because `fchmod` on an `O_PATH` descriptor is `EBADF`. macOS and
    /// FreeBSD hold with `O_SEARCH` (search, not read), `O_DIRECTORY` and
    /// `O_NOFOLLOW`, and `fchmod` that descriptor. `O_DIRECTORY` is
    /// redundant on macOS, where `O_SEARCH` is already
    /// `O_EXEC|O_DIRECTORY`. On FreeBSD `O_SEARCH` is `O_EXEC`, so the bit
    /// is added once. The reading reopen with `dir_flags` is in
    /// `open_dir_at`, after `grant_named` returns, not in `grant_named`
    /// and not in this function. A mode of 000 has no search bit, so the
    /// macOS and FreeBSD open fails and the mode stays. Other targets keep
    /// the read-only open and refuse a directory they cannot read. There
    /// is no path-name chmod of the directory. Linux and Android chmod the
    /// `/proc/self/fd/N` descriptor path. A mismatch is an error and does
    /// not write a mode onto another inode.
    fn hold_dir(parent: RawFd, name: &CStr, expected: &libc::stat) -> io::Result<OwnedFd> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // The `O_DIRECTORY` bit is ORed for every macOS and FreeBSD arch.
        // It is redundant on macOS (`O_SEARCH` is already
        // `O_EXEC|O_DIRECTORY`) and adds the bit once on FreeBSD
        // (`O_SEARCH` is `O_EXEC`). Other operating systems, including the
        // other Apple systems, keep the read-only open below and refuse a
        // directory they cannot read.
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        let flags = libc::O_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "freebsd",
        )))]
        let flags = dir_flags();
        let opened = unsafe { libc::openat(parent, name.as_ptr(), flags) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        checked_dir(opened, expected)
    }

    fn checked_dir(fd: RawFd, expected: &libc::stat) -> io::Result<OwnedFd> {
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let live = fstat_fd(fd.as_raw_fd())?;
        if !same(&live, id_of(expected)) {
            return Err(changed_err());
        }
        Ok(fd)
    }

    fn grant_named(
        parent: RawFd,
        name: &CStr,
        expected: &libc::stat,
        look: &mut MountLook,
    ) -> io::Result<()> {
        if !owned_dir_short_of_rwx(expected) {
            return Ok(());
        }
        let fd = hold_dir(parent, name, expected)?;
        note_grant(parent, name);
        let st = fstat_fd(fd.as_raw_fd())?;
        if !same(&st, id_of(expected)) {
            return Err(changed_err());
        }
        grant_held(
            fd.as_raw_fd(),
            &st,
            (expected.st_mode & 0o7777) as u32,
            look,
        )
    }

    #[cfg(test)]
    pub(crate) fn own_dir_opened_up(dirfd: RawFd, name: &CStr) -> bool {
        let Ok(st) = fstat_name(dirfd, name) else {
            return false;
        };
        if !owned_dir_short_of_rwx(&st) {
            return false;
        }
        let mut look = mount_look();
        if grant_named(dirfd, name, &st, &mut look).is_err() {
            return false;
        }
        let changed = !look.grants.items.is_empty();
        look.grants.items.clear();
        changed
    }

    fn denied(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(c) if c == libc::EACCES || c == libc::EPERM)
    }

    fn unlink_once(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
        let rc = unsafe { libc::unlinkat(dirfd, name.as_ptr(), flags) };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if missing(&e) {
            Ok(())
        } else {
            Err(e)
        }
    }

    pub(crate) fn owned_dir_short_of_rwx(st: &libc::stat) -> bool {
        ifmt(st.st_mode) == libc::S_IFDIR as u32
            && st.st_uid == unsafe { libc::geteuid() }
            && (st.st_mode & 0o700) != 0o700
    }

    fn open_dir_at(
        parent: RawFd,
        name: &CStr,
        expected: &libc::stat,
        look: &mut MountLook,
    ) -> io::Result<Option<OwnedFd>> {
        note_dir_open(parent, name);
        let flags = dir_flags();
        let try_open = || unsafe { libc::openat(parent, name.as_ptr(), flags) };
        let mut fd = try_open();
        if fd < 0 {
            let e = io::Error::last_os_error();
            if missing(&e) {
                return Ok(None);
            }
            if !denied(&e) {
                return Err(e);
            }
            // Widen only the operand and directories inside it. The
            // operand's parent is left as the user set it (`open_up`).
            if !(look.open_up || look.operand) {
                return Err(e);
            }
            if look.open_up {
                grant_open_fd(parent, look)?;
            }
            grant_named(parent, name, expected, look)?;
            fd = try_open();
        }
        if fd < 0 {
            let e = io::Error::last_os_error();
            if missing(&e) {
                return Ok(None);
            }
            return Err(e);
        }
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn open_parent(path: &Path) -> io::Result<OwnedFd> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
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

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn statx_mnt(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<Option<MountId>> {
        let mut buf = [0u8; 256];
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                dirfd,
                name.as_ptr(),
                flags,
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
        if mask & (STATX_MNT_ID as u32) == 0 {
            return Ok(None);
        }
        let id = u64::from_ne_bytes([
            buf[144], buf[145], buf[146], buf[147], buf[148], buf[149], buf[150], buf[151],
        ]);
        Ok(Some(MountId(id, 0)))
    }

    #[cfg(target_os = "linux")]
    fn errno_loc() -> *mut i32 {
        unsafe { libc::__errno_location() }
    }

    #[cfg(target_os = "android")]
    fn errno_loc() -> *mut i32 {
        unsafe { libc::__errno() }
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn errno_loc() -> *mut i32 {
        unsafe { libc::__error() }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd"
    )))]
    fn errno_loc() -> *mut i32 {
        std::ptr::null_mut()
    }

    fn clear_errno() {
        let p = errno_loc();
        if !p.is_null() {
            unsafe { *p = 0 }
        }
    }

    fn errno_now() -> i32 {
        let p = errno_loc();
        if p.is_null() {
            0
        } else {
            unsafe { *p }
        }
    }

    struct Dir(*mut libc::DIR);

    impl Drop for Dir {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { libc::closedir(self.0) };
            }
        }
    }

    fn read_names(dirfd: RawFd) -> io::Result<Vec<CString>> {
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
        let dir = Dir(dir);
        let mut names = Vec::new();
        loop {
            clear_errno();
            let ent = unsafe { libc::readdir(dir.0) };
            if ent.is_null() {
                if errno_now() != 0 {
                    return Err(io::Error::last_os_error());
                }
                break;
            }
            let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(cstring_name(OsStr::from_bytes(bytes))?);
        }
        Ok(names)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fd_path(fd: RawFd) -> io::Result<PathBuf> {
        let link = CString::new(format!("/proc/self/fd/{fd}"))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut buf = vec![0u8; 256];
        loop {
            let n = unsafe { libc::readlink(link.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < buf.len() {
                buf.truncate(n);
                return Ok(PathBuf::from(OsStr::from_bytes(&buf)));
            }
            if buf.len() > 1024 * 1024 {
                return Err(io::Error::other(
                    "the directory path is too long to match a mount",
                ));
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn mount_table(look: &mut MountLook) -> io::Result<&[(u64, PathBuf)]> {
        if look.table.is_none() {
            let text = crate::trashdir::read_mountinfo()?;
            look.table = Some(mountinfo_ids(&text));
        }
        Ok(look.table.as_deref().unwrap_or(&[]))
    }

    #[cfg(any(test, target_os = "linux", target_os = "android"))]
    pub(crate) fn mountinfo_ids(text: &str) -> Vec<(u64, PathBuf)> {
        let mut out = Vec::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(id) = fields.next().and_then(|s| s.parse().ok()) else {
                continue;
            };
            let Some(point) = fields.nth(3) else {
                continue;
            };
            out.push((id, crate::trashdir::unescape_mount(point)));
        }
        out
    }

    #[cfg(any(test, target_os = "linux", target_os = "android"))]
    pub(crate) fn mount_id_at(table: &[(u64, PathBuf)], path: &Path) -> Option<u64> {
        let mut best: Option<(usize, u64)> = None;
        for (id, mp) in table {
            if path.starts_with(mp) {
                let n = mp.as_os_str().len();
                if best.map(|(b, _)| n > b).unwrap_or(true) {
                    best = Some((n, *id));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fd_mount(fd: RawFd, look: &mut MountLook) -> io::Result<MountId> {
        if !look.no_statx {
            match statx_mnt(fd, c"", AT_EMPTY_PATH | AT_NO_AUTOMOUNT)? {
                Some(id) => return Ok(id),
                None => look.no_statx = true,
            }
        }
        let path = fd_path(fd)?;
        let id = mount_id_at(mount_table(look)?, &path)
            .ok_or_else(|| io::Error::other("mountinfo has no mount id for the directory"))?;
        Ok(MountId(id, 0))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn name_mount(dirfd: RawFd, name: &CStr, look: &mut MountLook) -> io::Result<MountId> {
        if !look.no_statx {
            match statx_mnt(dirfd, name, libc::AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT)? {
                Some(id) => return Ok(id),
                None => look.no_statx = true,
            }
        }
        let path = fd_path(dirfd)?.join(OsStr::from_bytes(name.to_bytes()));
        let id = mount_id_at(mount_table(look)?, &path)
            .ok_or_else(|| io::Error::other("mountinfo has no mount id for the entry"))?;
        Ok(MountId(id, 0))
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn fsid(fd: RawFd) -> io::Result<MountId> {
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let v = unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(st.f_fsid) };
        Ok(MountId(v[0] as u32 as u64, v[1] as u32 as u64))
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn fd_mount(fd: RawFd, _look: &mut MountLook) -> io::Result<MountId> {
        fsid(fd)
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn name_mount(dirfd: RawFd, name: &CStr, look: &mut MountLook) -> io::Result<MountId> {
        let st = fstat_name(dirfd, name)?;
        if ifmt(st.st_mode) != libc::S_IFDIR as u32 {
            return fd_mount(dirfd, look);
        }
        let flags = libc::O_RDONLY
            | libc::O_DIRECTORY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NOCTTY;
        let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
        if fd < 0 {
            let e = io::Error::last_os_error();
            if denied(&e) {
                return fd_mount(dirfd, look);
            }
            return Err(e);
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        fsid(fd.as_raw_fd())
    }

    fn reject_foreign(
        dirfd: RawFd,
        dir_dev: u64,
        dir_mnt: MountId,
        name: &CStr,
        st: &libc::stat,
        look: &mut MountLook,
    ) -> io::Result<()> {
        if st.st_dev as u64 != dir_dev {
            return Err(mount_err());
        }
        if name_mount(dirfd, name, look)? != dir_mnt {
            return Err(mount_err());
        }
        Ok(())
    }

    struct AFrame {
        fd: Option<OwnedFd>,
        id: (u64, u64),
        dev: u64,
        mnt: MountId,
        pending: Vec<CString>,
        kids: Vec<Node>,
        name: CString,
        ino: u64,
        ty: u32,
        at: PathBuf,
    }

    fn frame_fd(frame: &AFrame) -> RawFd {
        frame.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1)
    }

    fn trim_a(stack: &mut [AFrame], lo: &mut usize) {
        if stack.len() - *lo <= FD_BUDGET {
            return;
        }
        stack[*lo].fd.take();
        *lo += 1;
    }

    fn restore_a(
        stack: &mut [AFrame],
        parent: usize,
        child: RawFd,
        lo: &mut usize,
    ) -> io::Result<()> {
        if stack[parent].fd.is_none() {
            stack[parent].fd = Some(reopen_parent(child, stack[parent].id)?);
            *lo = parent;
        }
        *lo = (*lo).min(stack.len());
        Ok(())
    }

    fn reopen_parent(child: RawFd, id: (u64, u64)) -> io::Result<OwnedFd> {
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
        let st = fstat_fd(fd.as_raw_fd())?;
        if (st.st_dev as u64, st.st_ino as u64) != id {
            return Err(io::Error::other(
                "the directory moved while it was being removed",
            ));
        }
        Ok(fd)
    }

    fn classify(
        root: OwnedFd,
        name: CString,
        root_st: &libc::stat,
        at: &Path,
        look: &mut MountLook,
    ) -> io::Result<Node> {
        let id = id_of(root_st);
        let mnt = fd_mount(root.as_raw_fd(), look)?;
        let pending = read_names(root.as_raw_fd()).map_err(|e| tagged(at, e))?;
        let mut stack = vec![AFrame {
            fd: Some(root),
            id: (id.dev, id.ino),
            dev: id.dev,
            mnt,
            pending,
            kids: Vec::new(),
            name,
            ino: id.ino,
            ty: id.ty,
            at: at.to_path_buf(),
        }];
        let mut lo = 1usize;
        loop {
            let top = stack.len() - 1;
            if let Some(child) = stack[top].pending.pop() {
                let fd = frame_fd(&stack[top]);
                let dir_dev = stack[top].dev;
                let dir_mnt = stack[top].mnt;
                let child_at = stack[top].at.join(OsStr::from_bytes(child.to_bytes()));
                let st = match fstat_name(fd, &child) {
                    Ok(st) => st,
                    Err(e) if missing(&e) => continue,
                    Err(e) => return Err(tagged(&child_at, e)),
                };
                if let Err(e) = reject_foreign(fd, dir_dev, dir_mnt, &child, &st, look) {
                    return Err(tagged(&child_at, e));
                }
                let cid = id_of(&st);
                if !is_dir(cid) {
                    stack[top].kids.push(Node {
                        name: child,
                        id: cid,
                        children: Vec::new(),
                    });
                    continue;
                }
                // `open_up` is set only for a delete. A directory that is still
                // denied stays in the plan with no children, so commit records
                // the error and continues with the other names, as it does for
                // a refused file. A check leaves `open_up` false and still
                // returns, so an unlistable directory fails the check.
                let cfd = match open_dir_at(fd, &child, &st, look) {
                    Ok(Some(opened)) => opened,
                    Ok(None) => continue,
                    Err(e) if look.open_up && denied(&e) => {
                        report_hold_miss(&child_at, &e);
                        stack[top].kids.push(Node {
                            name: child,
                            id: cid,
                            children: Vec::new(),
                        });
                        continue;
                    }
                    Err(e) => return Err(tagged(&child_at, e)),
                };
                let live = fstat_fd(cfd.as_raw_fd()).map_err(|e| tagged(&child_at, e))?;
                if !same(&live, cid) {
                    return Err(tagged(&child_at, changed_err()));
                }
                let cmnt = fd_mount(cfd.as_raw_fd(), look).map_err(|e| tagged(&child_at, e))?;
                if cmnt != dir_mnt {
                    return Err(tagged(&child_at, mount_err()));
                }
                let pending = read_names(cfd.as_raw_fd()).map_err(|e| tagged(&child_at, e))?;
                stack.push(AFrame {
                    fd: Some(cfd),
                    id: (cid.dev, cid.ino),
                    dev: cid.dev,
                    mnt: cmnt,
                    pending,
                    kids: Vec::new(),
                    name: child,
                    ino: cid.ino,
                    ty: cid.ty,
                    at: child_at,
                });
                trim_a(&mut stack, &mut lo);
                continue;
            }
            let Some(done) = stack.pop() else {
                return Err(io::Error::other("walk stack unexpectedly empty"));
            };
            if stack.is_empty() {
                return Ok(Node {
                    name: done.name,
                    id: Id {
                        dev: done.dev,
                        ino: done.ino,
                        ty: done.ty,
                    },
                    children: done.kids,
                });
            }
            let parent = stack.len() - 1;
            let child_fd = done.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
            restore_a(&mut stack, parent, child_fd, &mut lo).map_err(|e| tagged(&done.at, e))?;
            stack[parent].kids.push(Node {
                name: done.name,
                id: Id {
                    dev: done.dev,
                    ino: done.ino,
                    ty: done.ty,
                },
                children: done.kids,
            });
        }
    }

    fn hold_flags() -> libc::c_int {
        // `O_PATH` needs no read permission, so an unreadable file is held.
        // macOS has no `O_PATH` and opens `O_RDONLY`; a denial is refused.
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        {
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY
        }
        #[cfg(all(
            unix,
            not(any(target_os = "linux", target_os = "android", target_os = "freebsd"))
        ))]
        {
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY
        }
    }

    /// Pause in debug builds when `name` is `RTRASH_TEST_UNLINK_GATE`, after
    /// writing `RTRASH_TEST_UNLINK_READY`, until `RTRASH_TEST_UNLINK_GO`
    /// appears or five seconds pass. The pause is before the hook, so a
    /// test can open the file after the walk has reached this unlink.
    fn pause_unlink_gate(name: &CStr) {
        if !cfg!(debug_assertions) {
            return;
        }
        let Some(gate) = std::env::var_os("RTRASH_TEST_UNLINK_GATE") else {
            return;
        };
        if OsStr::from_bytes(name.to_bytes()) != gate {
            return;
        }
        if let Some(ready) = std::env::var_os("RTRASH_TEST_UNLINK_READY") {
            let _ = crate::file_replace::write_own(Path::new(&ready), b"1");
        }
        let Some(go) = std::env::var_os("RTRASH_TEST_UNLINK_GO") else {
            return;
        };
        let go = PathBuf::from(go);
        let start = std::time::Instant::now();
        while !go.exists() && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The directory itself, checked as soon as it is open and before any
    /// child is unlinked. `Err` is a stat failure. `Ok(Some)` is a refusal.
    fn held_here(
        parent: RawFd,
        node: &Node,
        at: &Path,
        hook: &mut dyn UnlinkHook,
    ) -> io::Result<Option<io::Error>> {
        let Some(st) = fresh(parent, &node.name, node.id, at)? else {
            return Ok(None);
        };
        Ok(match hook.before_unlink(parent, &node.name, &st) {
            Decision::Refuse(e) => Some(tagged(at, e)),
            _ => None,
        })
    }

    /// A direct child the hook refuses, checked now. Missing or changed
    /// names are left to the unlink loop.
    fn held_child(
        dirfd: RawFd,
        children: &[Node],
        at: &Path,
        hook: &mut dyn UnlinkHook,
    ) -> Option<io::Error> {
        for child in children {
            let child_at = at.join(OsStr::from_bytes(child.name.to_bytes()));
            let st = match fresh(dirfd, &child.name, child.id, &child_at) {
                Ok(Some(st)) => st,
                _ => continue,
            };
            if let Decision::Refuse(e) = hook.before_unlink(dirfd, &child.name, &st) {
                return Some(tagged(&child_at, e));
            }
        }
        None
    }

    fn unlink_leaf(
        dirfd: RawFd,
        dir_dev: u64,
        dir_mnt: MountId,
        node: &Node,
        at: &Path,
        hook: &mut dyn UnlinkHook,
        look: &mut MountLook,
    ) -> io::Result<bool> {
        let Some(st) = fresh(dirfd, &node.name, node.id, at)? else {
            return Ok(true);
        };
        reject_foreign(dirfd, dir_dev, dir_mnt, &node.name, &st, look)
            .map_err(|e| tagged(at, e))?;
        let held = if is_reg(node.id) {
            match open_for_hold(dirfd, &node.name, node.id) {
                Hold::Ready(Some(fd)) => Some(fd),
                Hold::Ready(None) => return Err(tagged(at, changed_err())),
                Hold::Changed(e) => return Err(tagged(at, e)),
                // A miss, or `EACCES`/`EPERM`, leaves the file. There is no
                // descriptor, so the name is not unlinked: `fresh` would
                // accept a reused inode
                // (https://github.com/HaoZeke/rtrash/issues/49).
                Hold::Missed(e) | Hold::Denied(e) => {
                    report_hold_miss(at, &e);
                    return Err(tagged(at, e));
                }
            }
        } else {
            None
        };
        pause_unlink_gate(&node.name);
        match hook.before_unlink(dirfd, &node.name, &st) {
            Decision::Unlink => {}
            Decision::Skip => return Ok(false),
            Decision::Refuse(e) => return Err(tagged(at, e)),
        }
        reject_foreign(dirfd, dir_dev, dir_mnt, &node.name, &st, look)
            .map_err(|e| tagged(at, e))?;
        if let Some(fd) = &held {
            let live = fstat_fd(fd.as_raw_fd()).map_err(|e| tagged(at, e))?;
            if !same(&live, node.id) {
                return Err(tagged(at, changed_err()));
            }
        }
        if fresh(dirfd, &node.name, node.id, at)?.is_none() {
            return Ok(true);
        }
        if let Err(e) = unlink_once(dirfd, &node.name, 0) {
            if !(look.open_up && denied(&e)) {
                return Err(tagged(at, e));
            }
            grant_open_fd(dirfd, look).map_err(|e| tagged(at, e))?;
            reject_foreign(dirfd, dir_dev, dir_mnt, &node.name, &st, look)
                .map_err(|e| tagged(at, e))?;
            if fresh(dirfd, &node.name, node.id, at)?.is_none() {
                return Ok(true);
            }
            unlink_once(dirfd, &node.name, 0).map_err(|e| tagged(at, e))?;
        }
        Ok(true)
    }

    /// What opening a regular file for the unlink produced.
    enum Hold {
        /// The descriptor of that file, or none when the open returned a
        /// different inode. None is refused before `unlinkat`.
        Ready(Option<OwnedFd>),
        /// `ELOOP`. The changed-entry error is returned and the name stays
        /// in place.
        Changed(io::Error),
        /// The open or fstat failed. The file is left in place; the path
        /// and the OS error are printed and returned.
        Missed(io::Error),
        /// `EACCES` or `EPERM` from the open. The file stays; the path and
        /// the OS error are printed and returned. The walk has no
        /// descriptor, so the name is not unlinked.
        Denied(io::Error),
    }

    /// Hold `name` across the unlink when the open returns that file.
    fn open_for_hold(dirfd: RawFd, name: &CStr, id: Id) -> Hold {
        #[cfg(test)]
        match FAIL_HOLD_OPEN.with(|c| c.replace(HoldOpenFail::Off)) {
            HoldOpenFail::Error => {
                note_hold_swap(dirfd, name);
                return hold_from_error(io::Error::from_raw_os_error(libc::EIO));
            }
            HoldOpenFail::Mismatch => {
                note_hold_swap(dirfd, name);
                return Hold::Ready(None);
            }
            HoldOpenFail::Denied => {
                note_hold_swap(dirfd, name);
                return hold_from_error(io::Error::from_raw_os_error(libc::EACCES));
            }
            HoldOpenFail::Off => {}
        }
        let fd = unsafe { libc::openat(dirfd, name.as_ptr(), hold_flags()) };
        if fd < 0 {
            return hold_from_error(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        match fstat_fd(fd.as_raw_fd()) {
            Ok(st) if same(&st, id) => Hold::Ready(Some(fd)),
            Ok(_) => Hold::Ready(None),
            Err(e) => Hold::Missed(e),
        }
    }

    #[cfg(test)]
    fn note_hold_swap(dirfd: RawFd, name: &CStr) {
        if let Some(f) = HOLD_OPEN_SWAP.with(|c| c.take()) {
            f(dirfd, name);
        }
    }

    fn hold_from_error(e: io::Error) -> Hold {
        if e.raw_os_error() == Some(libc::ELOOP) {
            Hold::Changed(changed_err())
        } else if denied(&e) {
            Hold::Denied(e)
        } else {
            Hold::Missed(e)
        }
    }

    /// The name [`crate::util::command_prog`] gives this process, the same
    /// name `main` puts on the line after a hold warning.
    fn program_name() -> String {
        let mut args = std::env::args_os();
        let argv0 = args.next();
        let name = argv0
            .as_ref()
            .and_then(|arg| Path::new(arg).file_name())
            .map(crate::util::str_from_os_ref)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "rtrash".to_string());
        let cmd = args.next().map(|arg| crate::util::str_from_os_ref(&arg));
        crate::util::command_prog(&name, cmd.as_deref())
    }

    pub(super) fn hold_warning(prog: &str, at: &Path, err: &io::Error) -> String {
        format!(
            "{prog}: warning: left '{}' in place: {err}",
            crate::util::err_path(at)
        )
    }

    pub(super) fn hold_miss_line(at: &Path, err: &io::Error) -> String {
        hold_warning(&program_name(), at, err)
    }

    fn report_hold_miss(at: &Path, err: &io::Error) {
        let line = hold_miss_line(at, err);
        #[cfg(test)]
        HOLD_MISS_LINE.with(|c| c.set(Some(line.clone())));
        eprintln!("{line}");
    }

    struct CFrame {
        fd: Option<OwnedFd>,
        id: (u64, u64),
        dev: u64,
        mnt: MountId,
        node: Node,
        next: usize,
        at: PathBuf,
        failed: Option<io::Error>,
        kept: bool,
    }

    fn frame_cfd(frame: &CFrame) -> RawFd {
        frame.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1)
    }

    fn trim_c(stack: &mut [CFrame], lo: &mut usize) {
        if stack.len() - *lo <= FD_BUDGET {
            return;
        }
        stack[*lo].fd.take();
        *lo += 1;
    }

    fn restore_c(
        stack: &mut [CFrame],
        parent: usize,
        child: RawFd,
        lo: &mut usize,
    ) -> io::Result<()> {
        if stack[parent].fd.is_none() {
            stack[parent].fd = Some(reopen_parent(child, stack[parent].id)?);
            *lo = parent;
        }
        *lo = (*lo).min(stack.len());
        Ok(())
    }

    fn open_matching(
        parent: RawFd,
        node: &Node,
        at: &Path,
        dir_dev: u64,
        dir_mnt: MountId,
        look: &mut MountLook,
    ) -> io::Result<Option<OwnedFd>> {
        let Some(st) = fresh(parent, &node.name, node.id, at)? else {
            return Ok(None);
        };
        reject_foreign(parent, dir_dev, dir_mnt, &node.name, &st, look)
            .map_err(|e| tagged(at, e))?;
        let Some(fd) = open_dir_at(parent, &node.name, &st, look).map_err(|e| tagged(at, e))?
        else {
            return Ok(None);
        };
        let live = fstat_fd(fd.as_raw_fd()).map_err(|e| tagged(at, e))?;
        if !same(&live, node.id) {
            return Err(tagged(at, changed_err()));
        }
        let mnt = fd_mount(fd.as_raw_fd(), look).map_err(|e| tagged(at, e))?;
        if mnt != dir_mnt {
            return Err(tagged(at, mount_err()));
        }
        Ok(Some(fd))
    }

    struct Place {
        fd: RawFd,
        dev: u64,
        mnt: MountId,
    }

    fn unlink_dir(
        parent: Place,
        dirfd: RawFd,
        node: &Node,
        at: &Path,
        hook: &mut dyn UnlinkHook,
        look: &mut MountLook,
    ) -> io::Result<bool> {
        let Some(st) = fresh(parent.fd, &node.name, node.id, at)? else {
            return Ok(true);
        };
        let live = fstat_fd(dirfd).map_err(|e| tagged(at, e))?;
        if !same(&live, node.id) {
            return Err(tagged(at, changed_err()));
        }
        reject_foreign(parent.fd, parent.dev, parent.mnt, &node.name, &st, look)
            .map_err(|e| tagged(at, e))?;
        match hook.before_unlink(parent.fd, &node.name, &st) {
            Decision::Unlink => {}
            Decision::Skip => return Ok(false),
            Decision::Refuse(e) => return Err(tagged(at, e)),
        }
        reject_foreign(parent.fd, parent.dev, parent.mnt, &node.name, &st, look)
            .map_err(|e| tagged(at, e))?;
        let live2 = fstat_fd(dirfd).map_err(|e| tagged(at, e))?;
        if !same(&live2, node.id) {
            return Err(tagged(at, changed_err()));
        }
        if fresh(parent.fd, &node.name, node.id, at)?.is_none() {
            return Ok(true);
        }
        if let Err(e) = unlink_once(parent.fd, &node.name, libc::AT_REMOVEDIR) {
            if !(look.open_up && denied(&e)) {
                return Err(tagged(at, e));
            }
            grant_open_fd(parent.fd, look).map_err(|e| tagged(at, e))?;
            reject_foreign(parent.fd, parent.dev, parent.mnt, &node.name, &st, look)
                .map_err(|e| tagged(at, e))?;
            let live3 = fstat_fd(dirfd).map_err(|e| tagged(at, e))?;
            if !same(&live3, node.id) {
                return Err(tagged(at, changed_err()));
            }
            if fresh(parent.fd, &node.name, node.id, at)?.is_none() {
                return Ok(true);
            }
            unlink_once(parent.fd, &node.name, libc::AT_REMOVEDIR).map_err(|e| tagged(at, e))?;
        }
        look.grants.forget(node.id.dev, node.id.ino);
        Ok(true)
    }

    fn commit(
        parent_fd: RawFd,
        parent_dev: u64,
        parent_mnt: MountId,
        root: Node,
        at: &Path,
        hook: &mut dyn UnlinkHook,
        look: &mut MountLook,
    ) -> io::Result<()> {
        let Some(root_fd) = open_matching(parent_fd, &root, at, parent_dev, parent_mnt, look)?
        else {
            return Ok(());
        };
        let root_mnt = fd_mount(root_fd.as_raw_fd(), look).map_err(|e| tagged(at, e))?;
        let mut stack = vec![CFrame {
            fd: Some(root_fd),
            id: (root.id.dev, root.id.ino),
            dev: root.id.dev,
            mnt: root_mnt,
            node: root,
            next: 0,
            at: at.to_path_buf(),
            failed: None,
            kept: false,
        }];
        let mut lo = 1usize;
        loop {
            let top = stack.len() - 1;
            if stack[top].next < stack[top].node.children.len() {
                if stack[top].next == 0 && hook.keeps_directory() {
                    let parent = if top == 0 {
                        parent_fd
                    } else {
                        frame_cfd(&stack[top - 1])
                    };
                    let at = stack[top].at.clone();
                    let held = held_here(parent, &stack[top].node, &at, hook);
                    if let Ok(Some(e)) | Err(e) = held {
                        stack[top].kept = true;
                        stack[top].failed.get_or_insert(e);
                        stack[top].next = stack[top].node.children.len();
                        continue;
                    }
                    let dirfd = frame_cfd(&stack[top]);
                    if let Some(e) = held_child(dirfd, &stack[top].node.children, &at, hook) {
                        stack[top].kept = true;
                        stack[top].failed.get_or_insert(e);
                        stack[top].next = stack[top].node.children.len();
                        continue;
                    }
                }
                let i = stack[top].next;
                stack[top].next += 1;
                let child = std::mem::take(&mut stack[top].node.children[i]);
                let dirfd = frame_cfd(&stack[top]);
                let dir_dev = stack[top].dev;
                let dir_mnt = stack[top].mnt;
                let child_at = stack[top].at.join(OsStr::from_bytes(child.name.to_bytes()));
                if !is_dir(child.id) {
                    match unlink_leaf(dirfd, dir_dev, dir_mnt, &child, &child_at, hook, look) {
                        Ok(true) => {}
                        Ok(false) => stack[top].kept = true,
                        Err(e) => {
                            stack[top].kept = true;
                            stack[top].failed.get_or_insert(e);
                        }
                    }
                    continue;
                }
                match open_matching(dirfd, &child, &child_at, dir_dev, dir_mnt, look) {
                    Ok(None) => {}
                    Ok(Some(fd)) => {
                        let mnt =
                            fd_mount(fd.as_raw_fd(), look).map_err(|e| tagged(&child_at, e))?;
                        stack.push(CFrame {
                            fd: Some(fd),
                            id: (child.id.dev, child.id.ino),
                            dev: child.id.dev,
                            mnt,
                            node: child,
                            next: 0,
                            at: child_at,
                            failed: None,
                            kept: false,
                        });
                        trim_c(&mut stack, &mut lo);
                    }
                    Err(e) => {
                        stack[top].kept = true;
                        stack[top].failed.get_or_insert(e);
                    }
                }
                continue;
            }
            let Some(done) = stack.pop() else {
                return Err(io::Error::other("walk stack unexpectedly empty"));
            };
            if stack.is_empty() {
                if done.failed.is_some() || done.kept {
                    return done.failed.map_or(Ok(()), Err);
                }
                let fd = done.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
                // The operand's parent is outside the tree.
                look.open_up = false;
                return unlink_dir(
                    Place {
                        fd: parent_fd,
                        dev: parent_dev,
                        mnt: parent_mnt,
                    },
                    fd,
                    &done.node,
                    at,
                    hook,
                    look,
                )
                .map(|_| ());
            }
            let parent = stack.len() - 1;
            let child_fd = done.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
            if let Err(e) = restore_c(&mut stack, parent, child_fd, &mut lo) {
                stack[parent].kept = true;
                stack[parent].failed.get_or_insert(tagged(&done.at, e));
                continue;
            }
            if done.failed.is_some() || done.kept {
                stack[parent].kept = true;
                if let Some(e) = done.failed {
                    stack[parent].failed.get_or_insert(e);
                }
                continue;
            }
            let pfd = frame_cfd(&stack[parent]);
            let pdev = stack[parent].dev;
            let pmnt = stack[parent].mnt;
            match unlink_dir(
                Place {
                    fd: pfd,
                    dev: pdev,
                    mnt: pmnt,
                },
                child_fd,
                &done.node,
                &done.at,
                hook,
                look,
            ) {
                Ok(true) => {}
                Ok(false) => stack[parent].kept = true,
                Err(e) => {
                    stack[parent].kept = true;
                    stack[parent].failed.get_or_insert(e);
                }
            }
        }
    }

    pub(super) fn unlink_in(
        parent: RawFd,
        name: &OsStr,
        err_at: &Path,
        hook: &mut dyn UnlinkHook,
        expect: Option<(u64, u64)>,
    ) -> io::Result<()> {
        let name_c = cstring_name(name)?;
        let st = match fstat_name(parent, &name_c) {
            Ok(st) => st,
            Err(e) if missing(&e) && expect.is_none() => return Ok(()),
            Err(e) if missing(&e) => {
                return Err(tagged(err_at, io::Error::other("it is no longer there")));
            }
            Err(e) => return Err(tagged(err_at, e)),
        };
        if let Some((dev, ino)) = expect {
            if st.st_dev as u64 != dev || st.st_ino as u64 != ino {
                return Err(tagged(err_at, io::Error::other("it is a different file")));
            }
        }
        let mut look = mount_look();
        let parent_st = fstat_fd(parent).map_err(|e| tagged(err_at, e))?;
        let parent_dev = parent_st.st_dev as u64;
        let parent_mnt = fd_mount(parent, &mut look).map_err(|e| tagged(err_at, e))?;
        reject_foreign(parent, parent_dev, parent_mnt, &name_c, &st, &mut look)
            .map_err(|e| tagged(err_at, e))?;
        let id = id_of(&st);
        if !is_dir(id) {
            let node = Node {
                name: name_c,
                id,
                children: Vec::new(),
            };
            return unlink_leaf(
                parent, parent_dev, parent_mnt, &node, err_at, hook, &mut look,
            )
            .map(|_| ());
        }
        look.operand = true;
        let opened = open_dir_at(parent, &name_c, &st, &mut look);
        look.operand = false;
        let Some(fd) = opened.map_err(|e| tagged(err_at, e))? else {
            return Ok(());
        };
        let live = fstat_fd(fd.as_raw_fd()).map_err(|e| tagged(err_at, e))?;
        if !same(&live, id) {
            return Err(tagged(err_at, changed_err()));
        }
        let opened = fd_mount(fd.as_raw_fd(), &mut look).map_err(|e| tagged(err_at, e))?;
        if opened != parent_mnt {
            return Err(tagged(err_at, mount_err()));
        }
        look.open_up = true;
        let node = classify(fd, name_c, &st, err_at, &mut look)?;
        commit(
            parent, parent_dev, parent_mnt, node, err_at, hook, &mut look,
        )
    }

    pub(super) fn unlink_tree(path: &Path, hook: &mut dyn UnlinkHook) -> io::Result<()> {
        let Some(name) = path.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to delete a path with no file name",
            ));
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent_fd = open_parent(parent).map_err(|e| tagged(path, e))?;
        unlink_in(parent_fd.as_raw_fd(), name, path, hook, None)
    }

    pub(super) fn check_tree(path: &Path) -> io::Result<()> {
        check_in(path).map_err(as_check)
    }

    /// Word a shared error as a check: a mount, or a change during the check.
    pub(super) fn as_check(err: io::Error) -> io::Error {
        let shown = err.to_string();
        let next = shown
            .replace(&format!(": {MOUNT_MSG}"), " is on another device or mount")
            .replace(CHANGED_MSG, "the entry changed during the check");
        if next == shown {
            err
        } else {
            io::Error::new(err.kind(), next)
        }
    }

    pub(super) fn check_at(parent: RawFd, name: &OsStr, err_at: &Path) -> io::Result<()> {
        let name_c = cstring_name(name)?;
        let st = match fstat_name(parent, &name_c) {
            Ok(st) => st,
            Err(e) if missing(&e) => return Ok(()),
            Err(e) => return Err(tagged(err_at, e)),
        };
        let mut look = mount_look();
        let parent_st = fstat_fd(parent).map_err(|e| tagged(err_at, e))?;
        let parent_dev = parent_st.st_dev as u64;
        let parent_mnt = fd_mount(parent, &mut look).map_err(|e| tagged(err_at, e))?;
        reject_foreign(parent, parent_dev, parent_mnt, &name_c, &st, &mut look)
            .map_err(|e| tagged(err_at, e))?;
        if !is_dir(id_of(&st)) {
            return Ok(());
        }
        let Some(opened) =
            open_dir_at(parent, &name_c, &st, &mut look).map_err(|e| tagged(err_at, e))?
        else {
            return Ok(());
        };
        let live = fstat_fd(opened.as_raw_fd()).map_err(|e| tagged(err_at, e))?;
        if !same(&live, id_of(&st)) {
            return Err(tagged(err_at, changed_err()));
        }
        let mnt = fd_mount(opened.as_raw_fd(), &mut look).map_err(|e| tagged(err_at, e))?;
        if mnt != parent_mnt {
            return Err(tagged(err_at, mount_err()));
        }
        classify(opened, name_c, &st, err_at, &mut look)?;
        Ok(())
    }

    fn check_in(path: &Path) -> io::Result<()> {
        let Some(name) = path.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a path with no file name",
            ));
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent_fd = open_parent(parent).map_err(|e| tagged(path, e))?;
        check_at(parent_fd.as_raw_fd(), name, path)
    }
}

#[cfg(windows)]
mod windows {
    use super::{Decision, UnlinkHook};
    use std::fs;
    use std::io;
    use std::path::Path;

    pub(super) fn unlink_tree(path: &Path, hook: &mut dyn UnlinkHook) -> io::Result<()> {
        if let Ok(meta) = fs::symlink_metadata(path) {
            let name = path.file_name().unwrap_or(path.as_os_str());
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            match hook.before_unlink(parent, name, &meta) {
                Decision::Unlink => {}
                Decision::Skip => return Ok(()),
                Decision::Refuse(e) => return Err(e),
            }
        }
        crate::win_recycle::remove_forcing(path)
    }
}

#[cfg(all(test, unix))]
pub(crate) use unix::{own_dir_opened_up, owned_dir_short_of_rwx};

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::unix::{mount_id_at, mountinfo_ids};
    use super::{unlink_tree, Allow, Decision, UnlinkHook};
    use std::ffi::CStr;
    use std::fs;
    use std::io;
    use std::os::fd::RawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    use std::process::Command;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rtrash-safewalk-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    struct Umount(PathBuf);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    impl Drop for Umount {
        fn drop(&mut self) {
            let _ = Command::new("sudo")
                .args(["-n", "umount"])
                .arg(&self.0)
                .status();
        }
    }

    #[test]
    fn the_longest_mount_point_wins_for_a_file_bind() {
        let text = "\
36 1 8:1 / / rw - ext4 /dev/root rw
40 36 8:1 / /tmp rw - ext4 /dev/root rw
47 40 8:1 / /tmp/tree/my\\040file rw - ext4 /dev/root rw
";
        let table = mountinfo_ids(text);
        let points: Vec<_> = table.iter().map(|(_, p)| p.clone()).collect();
        assert_eq!(
            mount_id_at(&table, Path::new("/tmp/tree/my file")),
            Some(47),
            "{points:?}"
        );
        assert_eq!(mount_id_at(&table, Path::new("/tmp/tree/other")), Some(40));
        assert_eq!(mount_id_at(&table, Path::new("/var")), Some(36));
    }

    #[test]
    fn a_tree_past_path_max_is_removed_by_descriptor() {
        let root = tmp("long");
        let tree = root.join("t");
        fs::create_dir(&tree).unwrap();
        let levels = (libc::PATH_MAX as usize) / 2 + 8;
        let c = std::ffi::CString::new(tree.as_os_str().as_bytes()).unwrap();
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            for _ in 0..levels {
                assert_eq!(libc::mkdirat(fd, c"d".as_ptr(), 0o755), 0);
                let next = libc::openat(
                    fd,
                    c"d".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                );
                assert!(next >= 0, "{}", io::Error::last_os_error());
                libc::close(fd);
                fd = next;
            }
            let f = libc::openat(fd, c"f".as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o644);
            assert!(f >= 0, "{}", io::Error::last_os_error());
            libc::close(f);
            libc::close(fd);
        }
        let mut deep = tree.clone();
        for _ in 0..levels {
            deep.push("d");
        }
        deep.push("f");
        assert!(deep.as_os_str().len() > libc::PATH_MAX as usize);
        let full = std::ffi::CString::new(deep.as_os_str().as_bytes()).unwrap();
        let opened = unsafe { libc::open(full.as_ptr(), libc::O_RDONLY) };
        assert_eq!(opened, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENAMETOOLONG)
        );
        unlink_tree(&tree, &mut Allow).unwrap();
        assert!(!tree.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlink_pointing_outside_is_unlinked_and_the_target_stays() {
        let root = tmp("link");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), b"keep").unwrap();
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(outside.join("precious"), tree.join("filelink")).unwrap();
        fs::write(tree.join("plain"), b"x").unwrap();
        unlink_tree(&tree, &mut Allow).unwrap();
        assert!(!tree.exists());
        assert_eq!(fs::read(outside.join("precious")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&root);
    }

    struct SkipOne;
    impl UnlinkHook for SkipOne {
        fn before_unlink(&mut self, _parent: RawFd, name: &CStr, _st: &libc::stat) -> Decision {
            if name.to_bytes() == b"skip" {
                Decision::Skip
            } else {
                Decision::Unlink
            }
        }
    }

    #[test]
    fn before_unlink_runs_before_each_unlink_and_can_skip() {
        let root = tmp("hook");
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("skip"), b"stay").unwrap();
        fs::write(tree.join("go"), b"bye").unwrap();
        unlink_tree(&tree, &mut SkipOne).unwrap();
        assert_eq!(fs::read(tree.join("skip")).unwrap(), b"stay");
        assert!(!tree.join("go").exists());
        let _ = fs::remove_dir_all(&root);
    }

    struct Swap;
    impl UnlinkHook for Swap {
        fn before_unlink(&mut self, parent: RawFd, name: &CStr, st: &libc::stat) -> Decision {
            let reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
            if name.to_bytes() == b"victim" && reg {
                let orig = std::ffi::CString::new("victim.orig").unwrap();
                let rc = unsafe { libc::renameat(parent, name.as_ptr(), parent, orig.as_ptr()) };
                assert_eq!(
                    rc,
                    0,
                    "the hook renames the file before unlink: {}",
                    io::Error::last_os_error()
                );
                assert_eq!(
                    unsafe { libc::mkdirat(parent, name.as_ptr(), 0o755) },
                    0,
                    "{}",
                    io::Error::last_os_error()
                );
                let dfd = unsafe {
                    libc::openat(
                        parent,
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                assert!(dfd >= 0);
                let f = unsafe {
                    libc::openat(
                        dfd,
                        c"precious".as_ptr(),
                        libc::O_CREAT | libc::O_WRONLY,
                        0o644,
                    )
                };
                assert!(f >= 0);
                assert_eq!(unsafe { libc::write(f, b"keep".as_ptr().cast(), 4) }, 4);
                unsafe {
                    libc::close(f);
                    libc::close(dfd);
                }
            }
            Decision::Unlink
        }
    }

    #[test]
    fn a_file_swapped_for_a_directory_is_left_in_place() {
        let root = tmp("swap");
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("victim"), b"was a file").unwrap();
        let err = unlink_tree(&tree, &mut Swap).unwrap_err();
        assert!(
            err.to_string().contains("changed"),
            "the recheck refuses the new directory: {err}"
        );
        assert!(tree.join("victim").is_dir());
        assert_eq!(fs::read(tree.join("victim/precious")).unwrap(), b"keep");
        assert_eq!(fs::read(tree.join("victim.orig")).unwrap(), b"was a file");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn bind_mount(src: &Path, dst: &Path) -> bool {
        Command::new("sudo")
            .args(["-n", "mount", "--bind"])
            .arg(src)
            .arg(dst)
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn file_bind_refuses(root: &Path) {
        fs::write(root.join("src"), b"source-bytes").unwrap();
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("bound"), b"placeholder").unwrap();
        fs::write(tree.join("other"), b"keep-me").unwrap();
        assert!(
            bind_mount(&root.join("src"), &tree.join("bound")),
            "bind failed"
        );
        let _um = Umount(tree.join("bound"));
        use std::os::unix::fs::MetadataExt;
        let bound = fs::symlink_metadata(tree.join("bound")).unwrap();
        let dir = fs::symlink_metadata(&tree).unwrap();
        assert_eq!(
            bound.dev(),
            dir.dev(),
            "the bind must share the tree's device"
        );
        let err = unlink_tree(&tree, &mut Allow).unwrap_err().to_string();
        assert!(
            err.contains("another device") || err.contains("mount"),
            "{err}"
        );
        assert_eq!(fs::read(tree.join("other")).unwrap(), b"keep-me");
        assert_eq!(fs::read(tree.join("bound")).unwrap(), b"source-bytes");
        assert_eq!(fs::read(root.join("src")).unwrap(), b"source-bytes");
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    struct Loop {
        mnt: PathBuf,
        img: PathBuf,
        base: PathBuf,
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    impl Drop for Loop {
        fn drop(&mut self) {
            let _ = Command::new("sudo")
                .args(["-n", "umount"])
                .arg(&self.mnt)
                .status();
            let _ = fs::remove_file(&self.img);
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn loop_fs(kind: &str) -> Option<Loop> {
        let base = tmp(kind);
        let img = base.join("img");
        let mnt = base.join("mnt");
        let xfs = kind == "xfs";
        let bytes = if xfs {
            320 * 1024 * 1024
        } else {
            32 * 1024 * 1024
        };
        let tool = if xfs { "mkfs.xfs" } else { "mkfs.ext4" };
        let flag = if xfs { "-f" } else { "-F" };
        let made = fs::create_dir(&mnt).is_ok()
            && fs::File::create(&img)
                .and_then(|f| f.set_len(bytes))
                .is_ok();
        let mk = made
            && Command::new(tool)
                .args([flag, "-q"])
                .arg(&img)
                .status()
                .is_ok_and(|s| s.success());
        let up = mk
            && Command::new("sudo")
                .args(["-n", "mount", "-o", "loop", "-t", kind])
                .arg(&img)
                .arg(&mnt)
                .status()
                .is_ok_and(|s| s.success());
        if !up {
            let _ = fs::remove_dir_all(&base);
            return None;
        }
        let _ = Command::new("sudo")
            .args(["-n", "chmod", "777"])
            .arg(&mnt)
            .status();
        Some(Loop { mnt, img, base })
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_file_bind_on_the_same_device_refuses_the_tree() {
        let mut ran = Vec::new();
        for kind in ["ext4", "xfs"] {
            match loop_fs(kind) {
                Some(fs) => {
                    file_bind_refuses(&fs.mnt);
                    ran.push(kind);
                }
                None => crate::test_skip::skip(&format!("{kind}: loop mount unavailable")),
            }
        }
        assert!(!ran.is_empty(), "neither ext4 nor xfs could be mounted");
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn reexec(
        flag: &str,
        test: &str,
        envs: &[(&str, &std::ffi::OsStr)],
    ) -> Option<std::process::Output> {
        if std::env::var_os(flag).is_some() {
            return None;
        }
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test, "--test-threads=1", "--nocapture"])
            .env(flag, "1");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Some(cmd.output().unwrap())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn built(tag: &str, source: &str) -> Option<(PathBuf, PathBuf)> {
        let dir = tmp(tag);
        let lib = dir.join("p.so");
        fs::write(dir.join("p.c"), source).unwrap();
        let cc = Command::new("gcc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(&lib)
            .arg(dir.join("p.c"))
            .arg("-ldl")
            .status();
        if cc.ok().is_some_and(|s| s.success()) {
            return Some((dir, lib));
        }
        crate::test_skip::skip("gcc could not build the preload");
        let _ = fs::remove_dir_all(&dir);
        None
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn child_passed(flag: &str, test: &str, envs: &[(&str, &std::ffi::OsStr)], dir: &Path) -> bool {
        let Some(out) = reexec(flag, test, envs) else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("test result: ok. 1 passed"),
            "status {:?}\nstdout {stdout}\nstderr {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = fs::remove_dir_all(dir);
        true
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn an_eio_on_one_entry_removes_nothing() {
        const TEST: &str = "safe_walk::tests::an_eio_on_one_entry_removes_nothing";
        const SRC: &str = r#"
        #define _GNU_SOURCE
        #include <dlfcn.h>
        #include <errno.h>
        #include <stdlib.h>
        #include <string.h>
        #include <sys/stat.h>
        int fstatat(int d, const char *p, struct stat *b, int f) {
         static int (*real)(int, const char *, struct stat *, int);
         if (!real) real = dlsym(RTLD_NEXT, "fstatat");
         const char *armed = getenv("RTRASH_INJECT_EIO_ARMED");
         const char *bad = getenv("RTRASH_INJECT_EIO_NAME");
         if (armed && *armed == '1' && bad && p && !strcmp(p, bad)) {
          errno = EIO;
          return -1;
         }
         return real(d, p, b, f);
        }
        "#;
        let Some((so, lib)) = built("eio-so", SRC) else {
            return;
        };
        if child_passed(
            "RTRASH_SAFEWALK_EIO",
            TEST,
            &[
                ("LD_PRELOAD", lib.as_os_str()),
                ("RTRASH_INJECT_EIO_NAME", std::ffi::OsStr::new("z-bad")),
            ],
            &so,
        ) {
            return;
        }
        let root = tmp("eio");
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("a-good"), b"keep").unwrap();
        fs::write(tree.join("z-bad"), b"keep-too").unwrap();
        unsafe { std::env::set_var("RTRASH_INJECT_EIO_ARMED", "1") };
        let err = unlink_tree(&tree, &mut Allow).unwrap_err();
        unsafe { std::env::remove_var("RTRASH_INJECT_EIO_ARMED") };
        let text = err.to_string();
        assert!(text.contains("z-bad"), "the error names the entry: {err}");
        assert!(
            text.contains("Input/output error"),
            "the error is EIO: {err}"
        );
        assert_eq!(fs::read(tree.join("a-good")).unwrap(), b"keep");
        assert_eq!(fs::read(tree.join("z-bad")).unwrap(), b"keep-too");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&so);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn statx_enosys_still_refuses_a_file_bind() {
        #[cfg(target_arch = "x86_64")]
        assert_eq!(libc::SYS_statx, 332, "x86_64 statx is syscall 332");
        const TEST: &str = "safe_walk::tests::statx_enosys_still_refuses_a_file_bind";
        const SRC: &str = r#"
        #define _GNU_SOURCE
        #include <dlfcn.h>
        #include <errno.h>
        #include <stdlib.h>
        long syscall(long n, long a, long b, long c, long d, long e) {
         static long (*real)(long, long, long, long, long, long);
         if (!real) real = dlsym(RTLD_NEXT, "syscall");
         const char *armed = getenv("RTRASH_STATX_ENOSYS");
         const char *nr = getenv("RTRASH_STATX_NR");
         if (armed && *armed == '1' && nr && n == atol(nr)) {
          errno = ENOSYS;
          return -1;
         }
         return real(n, a, b, c, d, e);
        }
        "#;
        let Some((so, lib)) = built("enosys-so", SRC) else {
            return;
        };
        let nr = std::ffi::OsString::from(libc::SYS_statx.to_string());
        if child_passed(
            "RTRASH_SAFEWALK_ENOSYS",
            TEST,
            &[
                ("LD_PRELOAD", lib.as_os_str()),
                ("RTRASH_STATX_NR", nr.as_os_str()),
            ],
            &so,
        ) {
            return;
        }
        let root = tmp("enosys");
        fs::write(root.join("src"), b"source-bytes").unwrap();
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("bound"), b"placeholder").unwrap();
        fs::write(tree.join("other"), b"keep-me").unwrap();
        if !bind_mount(&root.join("src"), &tree.join("bound")) {
            crate::test_skip::skip("sudo mount --bind unavailable for the ENOSYS fallback");
            let _ = fs::remove_dir_all(&root);
            let _ = fs::remove_dir_all(&so);
            return;
        }
        let _um = Umount(tree.join("bound"));
        unsafe { std::env::set_var("RTRASH_STATX_ENOSYS", "1") };
        let mut buf = [0u8; 256];
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                libc::AT_FDCWD,
                c".".as_ptr(),
                0x1000,
                0x1000,
                buf.as_mut_ptr(),
            )
        };
        assert!(rc < 0);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOSYS)
        );
        let err = unlink_tree(&tree, &mut Allow).unwrap_err();
        unsafe { std::env::remove_var("RTRASH_STATX_ENOSYS") };
        assert!(
            err.to_string().contains("mount") || err.to_string().contains("another device"),
            "mountinfo fallback still refuses the bind: {err}"
        );
        assert_eq!(fs::read(tree.join("other")).unwrap(), b"keep-me");
        assert_eq!(fs::read(tree.join("bound")).unwrap(), b"source-bytes");
        drop(_um);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&so);
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn stamp_of(path: &Path) -> (i64, i64) {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).unwrap();
        (meta.ctime(), meta.ctime_nsec())
    }

    fn count_grant(_parent: RawFd, _name: &CStr) {
        GRANTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    static GRANTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    #[test]
    fn check_tree_leaves_an_unlistable_directory_unchanged() {
        if unsafe { libc::geteuid() } == 0 {
            crate::test_skip::skip("root can list mode 0311");
            return;
        }
        let root = tmp("check-unlist");
        let hid = root.join("tree/hid");
        fs::create_dir_all(&hid).unwrap();
        fs::write(hid.join("x"), b"x").unwrap();
        set_mode(&hid, 0o311);
        let before = stamp_of(&hid);
        GRANTS.store(0, std::sync::atomic::Ordering::Relaxed);
        let _clear = ClearSeam;
        super::unix::BEFORE_GRANT.with(|c| c.set(Some(count_grant)));
        let err = super::check_tree(&root.join("tree")).unwrap_err();
        let grants = GRANTS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            (grants, mode_of(&hid), stamp_of(&hid)),
            (0, 0o311, before),
            "{err}"
        );
        set_mode(&hid, 0o755);
        fs::remove_dir_all(&root).unwrap();
    }

    struct ClearSeam;
    impl Drop for ClearSeam {
        fn drop(&mut self) {
            super::unix::BEFORE_DIR_OPEN.with(|c| c.set(None));
            super::unix::BEFORE_GRANT.with(|c| c.set(None));
            super::unix::AFTER_WIDEN.with(|c| c.set(None));
            super::unix::FAIL_GRANT_DUP.with(|c| c.set(false));
            super::unix::FAIL_HOLD_OPEN.with(|c| c.set(super::unix::HoldOpenFail::Off));
            super::unix::HOLD_OPEN_SWAP.with(|c| c.set(None));
            super::unix::HOLD_MISS_LINE.with(|c| c.set(None));
            SWAP_FOR.with(|s| *s.borrow_mut() = None);
            WIDENED.with(|c| c.set(0));
            REUSED.with(|c| c.set(None));
        }
    }

    thread_local! {
        static SWAP_FOR: std::cell::RefCell<Option<(&'static [u8], std::ffi::CString)>> =
            const { std::cell::RefCell::new(None) };
        static WIDENED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static REUSED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn snap_widened(fd: RawFd) {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd, &mut st) }, 0);
        WIDENED.with(|c| c.set((st.st_mode & 0o777) as u32));
    }

    fn swap_name_for_symlink(parent: RawFd, name: &CStr) {
        let job = SWAP_FOR.with(|s| s.borrow().clone());
        let Some((want, target)) = job else {
            return;
        };
        if name.to_bytes() != want {
            return;
        }
        let real = std::ffi::CString::new([want, b".real"].concat()).unwrap();
        assert_eq!(
            unsafe { libc::renameat(parent, name.as_ptr(), parent, real.as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_eq!(
            unsafe { libc::symlinkat(target.as_ptr(), parent, name.as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
    }

    fn arm(name: &'static [u8], target: &Path, before_open: bool) -> ClearSeam {
        let path = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
        SWAP_FOR.with(|s| *s.borrow_mut() = Some((name, path)));
        if before_open {
            super::unix::BEFORE_DIR_OPEN.with(|c| c.set(Some(swap_name_for_symlink)));
        } else {
            super::unix::BEFORE_GRANT.with(|c| c.set(Some(swap_name_for_symlink)));
        }
        ClearSeam
    }

    /// After the check has statted `name`, replace that directory with a
    /// new one so the opened descriptor is a different inode.
    fn replace_named_dir(parent: RawFd, name: &CStr) {
        let job = SWAP_FOR.with(|s| s.borrow().clone());
        let Some((want, _)) = job else {
            return;
        };
        if name.to_bytes() != want {
            return;
        }
        SWAP_FOR.with(|s| *s.borrow_mut() = None);
        let real = std::ffi::CString::new([want, b".real"].concat()).unwrap();
        assert_eq!(
            unsafe { libc::renameat(parent, name.as_ptr(), parent, real.as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_eq!(
            unsafe { libc::mkdirat(parent, name.as_ptr(), 0o755) },
            0,
            "{}",
            io::Error::last_os_error()
        );
    }

    fn arm_replaced(name: &'static [u8]) -> ClearSeam {
        let dummy = std::ffi::CString::new(".").unwrap();
        SWAP_FOR.with(|s| *s.borrow_mut() = Some((name, dummy)));
        super::unix::BEFORE_DIR_OPEN.with(|c| c.set(Some(replace_named_dir)));
        ClearSeam
    }

    #[test]
    fn an_unwritable_parent_keeps_its_mode_and_the_file() {
        let root = tmp("parent");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f"), b"x").unwrap();
        set_mode(&dir, 0o555);
        let err = unlink_tree(&dir.join("f"), &mut Allow).unwrap_err();
        let denied = io::Error::from_raw_os_error(libc::EACCES).to_string();
        assert!(
            err.to_string().contains(&denied),
            "the parent is not opened up: {err}"
        );
        assert_eq!(mode_of(&dir), 0o555);
        assert_eq!(fs::read(dir.join("f")).unwrap(), b"x");
        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unwritable_parent_keeps_its_mode_and_the_directory() {
        let root = tmp("parent-dir");
        let dir = root.join("files");
        let sub = dir.join("sub");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("f"), b"x").unwrap();
        set_mode(&dir, 0o555);
        let err = unlink_tree(&sub, &mut Allow).unwrap_err();
        let denied = io::Error::from_raw_os_error(libc::EACCES).to_string();
        assert!(err.to_string().contains(&denied), "{err}");
        assert_eq!(mode_of(&dir), 0o555);
        assert!(sub.is_dir(), "the directory operand itself stays");
        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    fn arm_hold(kind: super::unix::HoldOpenFail, swap: Option<super::unix::SeamFn>) -> ClearSeam {
        let clear = ClearSeam;
        super::unix::FAIL_HOLD_OPEN.with(|c| c.set(kind));
        super::unix::HOLD_OPEN_SWAP.with(|c| c.set(swap));
        clear
    }

    #[test]
    fn the_hold_warning_prefix_matches_put_and_empty() {
        let err = io::Error::from_raw_os_error(libc::EIO);
        let path = Path::new("held");
        let put = crate::util::command_prog("rtrash", Some("put"));
        let empty = crate::util::command_prog("rtrash", Some("empty"));
        assert_eq!(put, "rtrash");
        assert_eq!(empty, "rtrash empty");
        let put_line = super::unix::hold_warning(&put, path, &err);
        let empty_line = super::unix::hold_warning(&empty, path, &err);
        assert!(put_line.starts_with("rtrash: warning: left "), "{put_line}");
        assert!(
            empty_line.starts_with("rtrash empty: warning: left "),
            "{empty_line}"
        );
        assert!(put_line.contains(" in place"), "{put_line}");
        assert!(empty_line.contains(" in place"), "{empty_line}");
    }

    fn hold_line_names(path: &Path, err: &io::Error) {
        let line = super::unix::HOLD_MISS_LINE
            .with(|c| c.take())
            .expect("the hold failure is reported");
        assert!(
            line.contains(&path.display().to_string()),
            "the path is in the report: {line}"
        );
        assert!(
            line.contains(&err.to_string()),
            "the OS error is in the report: {line}"
        );
        assert!(
            line.contains("left ") && line.contains(" in place"),
            "the report says the file was left in place: {line}"
        );
    }

    fn file_id(path: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(path).unwrap();
        (m.dev(), m.ino())
    }

    /// Drop `name` and create it again until the same device and inode come
    /// back. `None` means 64 creates each got a new inode; the name is gone.
    fn reuse_the_inode(dirfd: RawFd, name: &CStr) -> Option<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        let (dev, ino) = (st.st_dev, st.st_ino);
        assert_eq!(unsafe { libc::unlinkat(dirfd, name.as_ptr(), 0) }, 0);
        for _ in 0..64 {
            let fd = unsafe {
                libc::openat(
                    dirfd,
                    name.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC,
                    0o644,
                )
            };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            assert_eq!(unsafe { libc::write(fd, b"POISON".as_ptr().cast(), 6) }, 6);
            let mut now: libc::stat = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::fstat(fd, &mut now) }, 0);
            unsafe { libc::close(fd) };
            if now.st_dev == dev && now.st_ino == ino {
                return Some(());
            }
            assert_eq!(unsafe { libc::unlinkat(dirfd, name.as_ptr(), 0) }, 0);
        }
        None
    }

    fn note_reused_inode(dirfd: RawFd, name: &CStr) {
        let reused = reuse_the_inode(dirfd, name);
        REUSED.with(|cell| cell.set(Some(reused.is_some())));
    }

    fn skip_without_a_reused_inode(root: &Path) -> bool {
        match REUSED.with(|cell| cell.take()) {
            Some(true) => false,
            Some(false) => {
                crate::test_skip::skip(
                    "the filesystem did not reuse the inode in 64 creates; skipping",
                );
                let _ = fs::remove_dir_all(root);
                true
            }
            None => panic!("the hold seam did not run"),
        }
    }

    fn swap_in_a_symlink(dirfd: RawFd, name: &CStr) {
        let aside = std::ffi::CString::new([name.to_bytes(), b".aside"].concat()).unwrap();
        assert_eq!(
            unsafe { libc::renameat(dirfd, name.as_ptr(), dirfd, aside.as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_eq!(
            unsafe { libc::symlinkat(aside.as_ptr(), dirfd, name.as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
    }

    #[test]
    fn a_denied_hold_is_reported_and_the_file_stays() {
        let root = tmp("holddeny");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let _clear = arm_hold(super::unix::HoldOpenFail::Denied, None);
        let err = unlink_tree(&path, &mut Allow).unwrap_err();
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        assert!(err.to_string().contains(&denied.to_string()), "{err}");
        hold_line_names(&path, &denied);
        assert_eq!(fs::read(&path).unwrap(), b"x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_hold_is_reported_and_the_file_stays() {
        let root = tmp("holdopen");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let _clear = arm_hold(super::unix::HoldOpenFail::Error, None);
        let err = unlink_tree(&path, &mut Allow).unwrap_err();
        let eio = io::Error::from_raw_os_error(libc::EIO);
        assert!(err.to_string().contains(&eio.to_string()), "{err}");
        hold_line_names(&path, &eio);
        assert_eq!(fs::read(&path).unwrap(), b"x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reused_inode_survives_a_failed_hold() {
        let root = tmp("holdreuse");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let id = file_id(&path);
        let _clear = arm_hold(super::unix::HoldOpenFail::Error, Some(note_reused_inode));
        let err = unlink_tree(&path, &mut Allow).unwrap_err();
        let eio = io::Error::from_raw_os_error(libc::EIO);
        assert!(err.to_string().contains(&eio.to_string()), "{err}");
        hold_line_names(&path, &eio);
        if skip_without_a_reused_inode(&root) {
            return;
        }
        assert_eq!(file_id(&path), id, "the reused inode is still there");
        assert_eq!(fs::read(&path).unwrap(), b"POISON");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reused_inode_survives_a_mismatched_hold() {
        let root = tmp("holdmismatch");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let id = file_id(&path);
        let _clear = arm_hold(super::unix::HoldOpenFail::Mismatch, Some(note_reused_inode));
        let err = unlink_tree(&path, &mut Allow).unwrap_err();
        assert!(
            err.to_string().contains("changed"),
            "a different inode is refused: {err}"
        );
        assert!(super::unix::HOLD_MISS_LINE.with(|c| c.take()).is_none());
        if skip_without_a_reused_inode(&root) {
            return;
        }
        assert_eq!(file_id(&path), id, "the reused inode is still there");
        assert_eq!(fs::read(&path).unwrap(), b"POISON");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlink_swapped_in_on_a_failed_hold_stays() {
        let root = tmp("holdlink");
        let dir = root.join("files");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let _clear = arm_hold(super::unix::HoldOpenFail::Error, Some(swap_in_a_symlink));
        let err = unlink_tree(&path, &mut Allow).unwrap_err();
        let eio = io::Error::from_raw_os_error(libc::EIO);
        assert!(err.to_string().contains(&eio.to_string()), "{err}");
        hold_line_names(&path, &eio);
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the swapped symlink stays"
        );
        assert_eq!(fs::read(&path).unwrap(), b"x");
        assert_eq!(fs::read(dir.join("f.aside")).unwrap(), b"x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_grant_dup_keeps_mode_0500_and_the_file() {
        let root = tmp("emfile");
        let dir = root.join("locked");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f"), b"x").unwrap();
        set_mode(&dir, 0o500);
        let _clear = ClearSeam;
        super::unix::FAIL_GRANT_DUP.with(|c| c.set(true));
        let err = unlink_tree(&dir, &mut Allow).unwrap_err();
        let emfile = io::Error::from_raw_os_error(libc::EMFILE).to_string();
        assert!(err.to_string().contains(&emfile), "{err}");
        assert_eq!(mode_of(&dir), 0o500);
        assert_eq!(fs::read(dir.join("f")).unwrap(), b"x");
        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_error_scrubs_a_control_character_in_a_name() {
        let root = tmp("esc");
        let dir = root.join("p");
        fs::create_dir(&dir).unwrap();
        let name = "a\u{1b}[2Jb";
        fs::write(dir.join(name), b"x").unwrap();
        set_mode(&dir, 0o555);
        let text = unlink_tree(&dir.join(name), &mut Allow)
            .unwrap_err()
            .to_string();
        assert!(text.chars().all(|c| !c.is_control()), "{text:?}");
        assert!(text.contains('?'), "{text:?}");
        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_is_not_followed() {
        let root = tmp("nofollow");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), b"keep").unwrap();
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::create_dir(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/f"), b"x").unwrap();
        let _clear = arm(b"sub", &outside, true);
        let text = unlink_tree(&tree, &mut Allow).unwrap_err().to_string();
        let eloop = io::Error::from_raw_os_error(libc::ELOOP).to_string();
        let notdir = io::Error::from_raw_os_error(libc::ENOTDIR).to_string();
        assert!(
            text.contains(&eloop) || text.contains(&notdir),
            "openat must not follow the swapped symlink: {text}"
        );
        assert_eq!(fs::read(outside.join("precious")).unwrap(), b"keep");
        assert!(tree.join("sub.real").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_tree_rejects_a_path_with_no_file_name() {
        for path in [Path::new("."), Path::new(".."), Path::new("/")] {
            let text = super::check_tree(path).unwrap_err().to_string();
            assert_eq!(text, "a path with no file name", "{path:?}");
        }
    }

    #[test]
    fn a_directory_replaced_before_open_changed_during_the_check() {
        let root = tmp("check-changed");
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("f"), b"keep").unwrap();
        let _clear = arm_replaced(b"tree");
        let text = super::check_tree(&tree).unwrap_err().to_string();
        assert!(
            text.contains("the entry changed during the check"),
            "{text}"
        );
        assert!(!text.contains("between the check and the unlink"), "{text}");
        assert_eq!(fs::read(root.join("tree.real").join("f")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_symlink_swapped_in_before_chmod_keeps_the_target_mode() {
        let root = tmp("chmod");
        let target = root.join("target");
        fs::write(&target, b"secret").unwrap();
        set_mode(&target, 0o600);
        let tree = root.join("tree");
        let locked = tree.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("x"), b"x").unwrap();
        set_mode(&locked, 0o000);
        let _clear = arm(b"locked", &target, false);
        super::unix::AFTER_WIDEN.with(|c| c.set(Some(snap_widened)));
        let _ = unlink_tree(&tree, &mut Allow);
        assert_eq!(
            WIDENED.with(|c| c.get()),
            0o700,
            "chmod of the held directory fd must widen that inode"
        );
        assert_eq!(
            mode_of(&target),
            0o600,
            "chmod of the swapped name must not change the target"
        );
        set_mode(&tree.join("locked.real"), 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_locked_directory_on_another_mount_keeps_mode_000() {
        let root = tmp("mode0");
        let tree = root.join("tree");
        let locked = tree.join("locked");
        let mnt = locked.join("mnt");
        fs::create_dir_all(&mnt).unwrap();
        fs::write(locked.join("secret"), b"keep").unwrap();
        let mounted = Command::new("sudo")
            .args(["-n", "mount", "-t", "tmpfs", "tmpfs"])
            .arg(&mnt)
            .status()
            .ok()
            .is_some_and(|s| s.success());
        if !mounted {
            crate::test_skip::skip("tmpfs mount unavailable, mode restore not run");
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let um = Umount(mnt);
        set_mode(&locked, 0o000);
        let err = unlink_tree(&tree, &mut Allow).unwrap_err();
        assert!(
            err.to_string().contains("mount") || err.to_string().contains("another device"),
            "{err}"
        );
        assert_eq!(mode_of(&locked), 0o000, "a refused walk restores the mode");
        set_mode(&locked, 0o755);
        assert_eq!(fs::read(locked.join("secret")).unwrap(), b"keep");
        drop(um);
        let _ = fs::remove_dir_all(&root);
    }

    /// macOS and FreeBSD cannot open a mode of 000. The walk refuses that
    /// directory and leaves the mode alone. Linux and Android open it with
    /// `O_PATH` and still widen through the held descriptor.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[test]
    fn an_unopenable_directory_is_refused_with_its_mode_unchanged() {
        let root = tmp("unopenable");
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("secret"), b"keep").unwrap();
        set_mode(&locked, 0o000);
        let c = std::ffi::CString::new(locked.as_os_str().as_bytes()).unwrap();
        let probe = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if probe >= 0 {
            unsafe { libc::close(probe) };
            set_mode(&locked, 0o755);
            crate::test_skip::skip("this user can open a mode of 000");
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let err = unlink_tree(&locked, &mut Allow).unwrap_err();
        let denied = io::Error::from_raw_os_error(libc::EACCES).to_string();
        let perm = io::Error::from_raw_os_error(libc::EPERM).to_string();
        assert!(
            err.to_string().contains(&denied) || err.to_string().contains(&perm),
            "{err}"
        );
        assert_eq!(
            mode_of(&locked),
            0o000,
            "a refused open must not widen the mode"
        );
        set_mode(&locked, 0o755);
        assert_eq!(fs::read(locked.join("secret")).unwrap(), b"keep");
        assert!(locked.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    /// A mode of 000 inside an operand stays, with its mode, and a sibling
    /// file is still removed. The refusal names that directory and returns
    /// the open error, as a refused file does.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[test]
    fn a_refused_directory_stays_and_its_sibling_is_removed() {
        let root = tmp("unopen-sib");
        let tree = root.join("tree");
        let locked = tree.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("secret"), b"keep").unwrap();
        fs::write(tree.join("sib"), b"go").unwrap();
        set_mode(&locked, 0o000);
        let c = std::ffi::CString::new(locked.as_os_str().as_bytes()).unwrap();
        let probe = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if probe >= 0 {
            unsafe { libc::close(probe) };
            set_mode(&locked, 0o755);
            crate::test_skip::skip("this user can open a mode of 000");
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let _clear = ClearSeam;
        super::unix::HOLD_MISS_LINE.with(|cell| cell.set(None));
        let err = unlink_tree(&tree, &mut Allow).unwrap_err();
        let denied = io::Error::from_raw_os_error(libc::EACCES).to_string();
        let perm = io::Error::from_raw_os_error(libc::EPERM).to_string();
        assert!(
            err.to_string().contains(&denied) || err.to_string().contains(&perm),
            "{err}"
        );
        let line = super::unix::HOLD_MISS_LINE
            .with(|cell| cell.take())
            .expect("the refusal is reported");
        assert!(
            line.contains(&locked.display().to_string()),
            "the directory is named: {line}"
        );
        assert!(
            line.contains(&denied) || line.contains(&perm),
            "the OS error is in the report: {line}"
        );
        assert!(
            line.contains("left ") && line.contains(" in place"),
            "{line}"
        );
        assert!(!tree.join("sib").exists(), "a sibling is still removed");
        assert_eq!(
            mode_of(&locked),
            0o000,
            "a refused directory is not widened"
        );
        set_mode(&locked, 0o755);
        assert_eq!(fs::read(locked.join("secret")).unwrap(), b"keep");
        assert!(
            tree.is_dir(),
            "the operand stays while it holds the directory"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
