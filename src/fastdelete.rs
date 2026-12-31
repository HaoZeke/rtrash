//! Fast tree deletion for trash payloads.
//!
//! A file, a symlink and a directory tree go through [`crate::safe_walk`].
//! Each directory is opened with `openat` and each name is checked
//! against its parent before it is unlinked. A full empty still removes
//! the top-level children of `files/` and `info/` in parallel. The
//! operand, or a top-level payload, that is a btrfs subvolume is destroyed
//! with `BTRFS_IOC_SNAP_DESTROY` before that walk. A nested subvolume
//! usually shares the parent's device and mount id, so the walk does not
//! refuse it.

use rayon::prelude::*;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const BTRFS_SUPER_MAGIC: i64 = 0x9123683E;
pub(crate) const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
const BTRFS_IOCTL_MAGIC: u8 = 0x94;
const BTRFS_SUBVOL_NAME_MAX: usize = 4039;
const BTRFS_IOC_SNAP_DESTROY: libc::c_ulong = {
    const SIZE: libc::c_ulong = 4096;
    (1u64 << 30) | ((SIZE) << 16) | ((BTRFS_IOCTL_MAGIC as u64) << 8) | 15
};
const BTRFS_IOC_SNAP_DESTROY_V2: libc::c_ulong = {
    const SIZE: libc::c_ulong = 4096;
    (1u64 << 30) | ((SIZE) << 16) | ((BTRFS_IOCTL_MAGIC as u64) << 8) | 63
};

#[repr(C)]
struct BtrfsIoctlVolArgs {
    fd: i64,
    name: [u8; 4088],
}
const _: () = assert!(std::mem::size_of::<BtrfsIoctlVolArgs>() == 4096);

#[repr(C)]
struct BtrfsIoctlVolArgsV2 {
    fd: i64,
    transid: u64,
    flags: u64,
    unused: [u64; 4],
    name: [u8; BTRFS_SUBVOL_NAME_MAX + 1],
}
const _: () = assert!(std::mem::size_of::<BtrfsIoctlVolArgsV2>() == 4096);

struct DirEnt {
    name: OsString,
}

/// Refuses a name a test has marked, and, when [`arm_refuse_in_use`] is
/// on, a name another process has open or as its working directory.
/// The holder is read inside this call, for this inode. `dry` reports
/// that refusal and unlinks nothing.
struct Deletion {
    dry: bool,
}

static REFUSE_IN_USE: AtomicBool = AtomicBool::new(false);

/// Turn in-use refusal on for the rest of this guard's life.
pub fn arm_refuse_in_use(on: bool) -> RefuseGuard {
    REFUSE_IN_USE.store(on, Ordering::SeqCst);
    RefuseGuard
}

/// Clears the in-use refusal, including when the command returns early.
pub struct RefuseGuard;

impl Drop for RefuseGuard {
    fn drop(&mut self) {
        REFUSE_IN_USE.store(false, Ordering::SeqCst);
    }
}

pub(crate) fn refuse_in_use() -> bool {
    REFUSE_IN_USE.load(Ordering::SeqCst)
}

fn held_now(parent: RawFd, name: &CStr, st: &libc::stat) -> Option<crate::holders::Hold> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = (parent, name);
        crate::holders::holder_of(st.st_dev as _, st.st_ino as _)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = st;
        crate::holders::holder_at(parent, name)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        let _ = (parent, name, st);
        None
    }
}

impl crate::safe_walk::UnlinkHook for Deletion {
    fn before_unlink(
        &mut self,
        parent: RawFd,
        name: &CStr,
        st: &libc::stat,
    ) -> crate::safe_walk::Decision {
        #[cfg(test)]
        if tests::fails(OsStr::from_bytes(name.to_bytes())) {
            return crate::safe_walk::Decision::Refuse(io::Error::from_raw_os_error(libc::EPERM));
        }
        if let Some(hold) = refuse_in_use()
            .then(|| held_now(parent, name, st))
            .flatten()
        {
            let who = crate::holders::describe(std::slice::from_ref(&hold));
            return crate::safe_walk::Decision::Refuse(io::Error::other(format!(
                "in use by {who}"
            )));
        }
        if self.dry {
            return crate::safe_walk::Decision::Skip;
        }
        crate::safe_walk::Decision::Unlink
    }

    fn keeps_directory(&self) -> bool {
        refuse_in_use()
    }
}

/// Remove a file, symlink, or directory tree. Missing paths are success.
pub fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            if try_btrfs_subvolume_delete(path)? {
                return Ok(());
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    remove_dir_tree(path)
}

pub fn is_btrfs(path: &Path) -> bool {
    statfs_type(path)
        .map(|t| t == BTRFS_SUPER_MAGIC)
        .unwrap_or(false)
}

/// [`is_btrfs`] of an open directory, so the check does not follow a path.
pub(crate) fn is_btrfs_fd(fd: RawFd) -> bool {
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: fstatfs(2) on an open descriptor.
    if unsafe { libc::fstatfs(fd, &mut buf) } != 0 {
        return false;
    }
    buf.f_type as i64 == BTRFS_SUPER_MAGIC
}

fn statfs_type(path: &Path) -> io::Result<i64> {
    let c = cstring_path(path)?;
    unsafe {
        let mut buf: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut buf) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buf.f_type as i64)
    }
}

pub fn try_btrfs_subvolume_delete(path: &Path) -> io::Result<bool> {
    if !is_btrfs(path) {
        return Ok(false);
    }
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() || meta.ino() != BTRFS_FIRST_FREE_OBJECTID {
        return Ok(false);
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Ok(false),
    };
    let name = match path.file_name() {
        Some(n) => n,
        None => return Ok(false),
    };
    let name_bytes = name.as_bytes();
    if name_bytes.len() >= 4087 {
        return Ok(false);
    }

    let parent_c = cstring_path(parent)?;
    let parent_fd = unsafe { libc::open(parent_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if parent_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let parent_fd = unsafe { OwnedFd::from_raw_fd(parent_fd) };

    Ok(ioctl_btrfs_subvol_destroy(
        parent_fd.as_raw_fd(),
        name_bytes,
    ))
}

/// Ask the kernel to destroy subvolume `name_bytes` under open directory
/// `parent_fd`, trying `BTRFS_IOC_SNAP_DESTROY_V2` first and falling back
/// to `BTRFS_IOC_SNAP_DESTROY` on older kernels. Returns `false` on
/// refusal (`EPERM`/`EACCES` when `user_subvol_rm_allowed` is off, or
/// unsupported ioctl) so callers fall back cleanly to the recursive walk.
fn ioctl_btrfs_subvol_destroy(parent_fd: RawFd, name_bytes: &[u8]) -> bool {
    if name_bytes.len() <= BTRFS_SUBVOL_NAME_MAX {
        let mut args_v2 = BtrfsIoctlVolArgsV2 {
            fd: 0,
            transid: 0,
            flags: 0,
            unused: [0; 4],
            name: [0; BTRFS_SUBVOL_NAME_MAX + 1],
        };
        args_v2.name[..name_bytes.len()].copy_from_slice(name_bytes);
        // musl types ioctl request as c_int; glibc as c_ulong — cast for both.
        let rc = unsafe {
            libc::ioctl(
                parent_fd,
                BTRFS_IOC_SNAP_DESTROY_V2 as _,
                &args_v2 as *const _ as *mut libc::c_void,
            )
        };
        if rc == 0 {
            return true;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOTTY) {
            return false;
        }
    }
    if name_bytes.len() >= 4087 {
        return false;
    }
    let mut args = BtrfsIoctlVolArgs {
        fd: 0,
        name: [0; 4088],
    };
    args.name[..name_bytes.len()].copy_from_slice(name_bytes);
    let rc = unsafe {
        libc::ioctl(
            parent_fd,
            BTRFS_IOC_SNAP_DESTROY as _,
            &args as *const _ as *mut libc::c_void,
        )
    };
    rc == 0
}

fn remove_dir_tree(path: &Path) -> io::Result<()> {
    unlink_with(path, false)
}

/// The refusal a real removal would report for `path`, without unlinking.
/// `Ok(())` when the flag is off or nothing held would stop the removal.
pub fn preview(path: &Path) -> io::Result<()> {
    if !refuse_in_use() {
        return Ok(());
    }
    unlink_with(path, true)
}

fn unlink_with(path: &Path, dry: bool) -> io::Result<()> {
    crate::safe_walk::unlink_tree(path, &mut Deletion { dry })
}

/// Owned directory fds one walk keeps open. Deeper frames close their
/// shallowest ancestors and reopen them through `..` on the way back up.
const FD_BUDGET: usize = 16;

/// Device and inode of an open fd.
fn fd_id(fd: RawFd) -> io::Result<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Open the parent of `child_fd` through `..` and check it is the
/// directory recorded as `id`, so a tree moved during the walk is never
/// mistaken for its old parent.
fn reopen_parent(child_fd: RawFd, id: (u64, u64)) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            child_fd,
            c"..".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if fd_id(fd.as_raw_fd())? != id {
        return Err(io::Error::other(
            "the directory moved while it was being removed",
        ));
    }
    Ok(fd)
}

/// Remove one child of `dirfd`. A btrfs subvolume at the top of a wipe is
/// destroyed first. Anything else goes through the safe walk, which
/// checks the mount again and runs the hook before each unlink.
fn remove_entry(dirfd: RawFd, path: &Path, ent: &DirEnt, depth: u32) -> io::Result<()> {
    if depth == 0 && try_btrfs_subvol_at(dirfd, &ent.name)? {
        return Ok(());
    }
    let child = path.join(&ent.name);
    crate::safe_walk::unlink_in(dirfd, &ent.name, &child, &mut Deletion { dry: false })
}

pub(crate) fn try_btrfs_subvol_at(parent_fd: RawFd, name: &OsStr) -> io::Result<bool> {
    let name_c = CString::new(name.as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent_fd,
            name_c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Ok(false);
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_ino != BTRFS_FIRST_FREE_OBJECTID {
        return Ok(false);
    }
    let name_bytes = name.as_bytes();
    if name_bytes.len() >= 4087 {
        return Ok(false);
    }
    Ok(ioctl_btrfs_subvol_destroy(parent_fd, name_bytes))
}

fn read_dirfd_entries(dirfd: RawFd) -> io::Result<Vec<DirEnt>> {
    let dup = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    // A dup shares the directory offset. An earlier listing of this same
    // descriptor leaves it at the end, and the next read would see nothing.
    if unsafe { libc::lseek(dup, 0, libc::SEEK_SET) } < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(e);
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
        let d_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = d_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(DirEnt {
            name: OsString::from(OsStr::from_bytes(bytes)),
        });
    }
    unsafe { libc::closedir(dir) };
    Ok(names)
}

/// Allocated disk usage of `path` in bytes, as `du -sB1` counts it: the
/// blocks (`st_blocks * 512`) of every file and directory in the tree, so
/// sparse files report reclaimable space rather than logical length. A
/// file with several hard links in the tree counts once.
///
/// Symlinks count only the link inode (not the target). Missing paths are 0.
pub fn disk_usage(path: &Path) -> u64 {
    let seen = std::sync::Mutex::new(std::collections::HashSet::new());
    usage_in(path, &seen, 0)
}

/// One directory of [`deep_usage`]'s walk.
struct UsageFrame {
    fd: Option<OwnedFd>,
    /// Device and inode, recorded when `fd` is closed.
    id: (u64, u64),
    entries: Vec<DirEnt>,
}

/// Bytes below the directory at `path` (its own blocks not included),
/// walked by descriptor with an explicit stack: any depth, at most
/// [`FD_BUDGET`] open directories, each reopened through `..` only after
/// checking it is the same one. What cannot be read counts as nothing.
fn deep_usage(path: &Path, seen: &Seen) -> u64 {
    let Ok(c) = cstring_path(path) else {
        return 0;
    };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    if fd < 0 {
        return 0;
    }
    let root = unsafe { OwnedFd::from_raw_fd(fd) };
    let Ok(entries) = read_dirfd_entries(root.as_raw_fd()) else {
        return 0;
    };
    let mut stack = vec![UsageFrame {
        fd: Some(root),
        id: (0, 0),
        entries,
    }];
    // Frames below `lo` have their descriptors closed; the root never.
    let mut lo = 1;
    let mut total = 0u64;
    while let Some(top) = stack.len().checked_sub(1) {
        let Some(ent) = stack[top].entries.pop() else {
            let Some(done) = stack.pop() else {
                break;
            };
            let Some(p) = top.checked_sub(1) else {
                break;
            };
            if stack[p].fd.is_none() {
                let cfd = done.fd.as_ref().map_or(-1, |f| f.as_raw_fd());
                match reopen_parent(cfd, stack[p].id) {
                    Ok(fd) => stack[p].fd = Some(fd),
                    // The tree moved: count no further.
                    Err(_) => break,
                }
                lo = p;
            }
            lo = lo.min(stack.len());
            continue;
        };
        let dirfd = stack[top].fd.as_ref().map_or(-1, |f| f.as_raw_fd());
        let Ok(name_c) = CString::new(ent.name.as_bytes()) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dirfd, name_c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
        {
            continue;
        }
        let own = (st.st_blocks as u64).saturating_mul(512);
        if (st.st_mode as libc::mode_t & libc::S_IFMT) != libc::S_IFDIR {
            if !counted_before(seen, st.st_nlink as u64, st.st_dev as u64, st.st_ino as u64) {
                total = total.saturating_add(own);
            }
            continue;
        }
        total = total.saturating_add(own);
        let fd = unsafe { libc::openat(dirfd, name_c.as_ptr(), flags) };
        if fd < 0 {
            continue;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let Ok(entries) = read_dirfd_entries(fd.as_raw_fd()) else {
            continue;
        };
        stack.push(UsageFrame {
            fd: Some(fd),
            id: (0, 0),
            entries,
        });
        if stack.len() - lo > FD_BUDGET {
            let f = &mut stack[lo];
            if let Some(old) = f.fd.take() {
                match fd_id(old.as_raw_fd()) {
                    Ok(id) => f.id = id,
                    Err(_) => break,
                }
            }
            lo += 1;
        }
    }
    total
}

type Seen = std::sync::Mutex<std::collections::HashSet<(u64, u64)>>;

/// Levels [`usage_in`] recurses through by path before handing a subtree
/// to [`deep_usage`].
const USAGE_PATH_DEPTH: usize = 256;

/// Whether a hard-linked file was counted already; records it if not.
fn counted_before(seen: &Seen, nlink: u64, dev: u64, ino: u64) -> bool {
    nlink > 1
        && !seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((dev, ino))
}

fn usage_in(path: &Path, seen: &Seen, depth: usize) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    let own = crate::du_fs::disk_bytes(path, &meta);
    if !meta.is_dir() {
        let repeat = counted_before(seen, meta.nlink(), meta.dev(), meta.ino());
        return if repeat { 0 } else { own };
    }
    // Near PATH_MAX, paths stop opening, and deep trees would grow the
    // stack: walk the rest by descriptor, without recursion.
    let limit = (libc::PATH_MAX as usize).saturating_sub(256);
    if depth >= USAGE_PATH_DEPTH || path.as_os_str().len() >= limit {
        return own.saturating_add(deep_usage(path, seen));
    }
    // Directory tree: sum children (parallel at this level when wide).
    let Ok(rd) = fs::read_dir(path) else {
        return own;
    };
    let children: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    let child_sum: u64 = if children.len() >= 4 {
        children
            .par_iter()
            .map(|p| usage_in(p, seen, depth + 1))
            .sum()
    } else {
        children.iter().map(|p| usage_in(p, seen, depth + 1)).sum()
    };
    own.saturating_add(child_sum)
}

pub use crate::util::format_bytes;

/// What wiping the children of one directory did.
#[derive(Debug, Default)]
pub struct Wipe {
    /// Top-level children removed.
    pub removed: u64,
    /// Top-level children left behind, each with the first error under it
    /// (the error names the path where it happened).
    pub failed: Vec<(OsString, io::Error)>,
    /// Top-level children a stop left untouched (a Ctrl-C during
    /// [`wipe_two_parallel`]); they keep their records.
    pub not_reached: Vec<OsString>,
}

/// Wipe every top-level child of `dir` in parallel. Missing `dir` is success.
/// A child that cannot be removed is left and reported in [`Wipe::failed`];
/// the rest still go. An error means `dir` itself could not be read.
pub fn wipe_children_parallel(dir: &Path) -> io::Result<Wipe> {
    wipe_children_except(dir, |_| false)
}

/// Test seam, in debug builds only: a wipe refuses to remove the child
/// named `RTRASH_TEST_FAIL_DELETE`, so a test can make a full empty fail
/// partway as an undeletable payload would.
fn test_fails(name: &OsStr) -> bool {
    cfg!(debug_assertions) && std::env::var_os("RTRASH_TEST_FAIL_DELETE").is_some_and(|n| n == name)
}

/// [`wipe_children_parallel`], leaving the children `keep` names.
pub fn wipe_children_except(dir: &Path, keep: impl Fn(&OsStr) -> bool + Sync) -> io::Result<Wipe> {
    wipe_children_with(dir, keep, || false, |_| {})
}

/// `dir` opened as a directory, never through a symlink posing as files/
/// or info/ (full-empty footgun). `None` when `dir` is missing.
fn open_dir_nofollow(dir: &Path) -> io::Result<Option<OwnedFd>> {
    let dir_c = cstring_path(dir)?;
    // SAFETY: open(2) on a NUL-terminated path; the fd is owned below.
    let fd = unsafe {
        libc::open(
            dir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(e);
    }
    // SAFETY: a fresh fd that nothing else owns.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Names in `dirfd`, without `.` or `..`. The descriptor stays open.
pub(crate) fn dir_names(dirfd: RawFd) -> io::Result<Vec<OsString>> {
    Ok(read_dirfd_entries(dirfd)?
        .into_iter()
        .map(|e| e.name)
        .collect())
}

/// Remove `name` only when it is still device `dev` and inode `ino`.
/// A different inode or a missing name deletes nothing. A btrfs subvolume
/// is destroyed only after that same check.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn remove_name_pinned(
    parent: RawFd,
    dir: &Path,
    name: &OsStr,
    dev: u64,
    ino: u64,
) -> io::Result<()> {
    let name_c = CString::new(name.as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(parent, name_c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::NotFound {
            return Err(io::Error::other("it is no longer there"));
        }
        return Err(e);
    }
    if st.st_dev as u64 != dev || st.st_ino as u64 != ino {
        return Err(io::Error::other("it is a different file"));
    }
    let dir_bit = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    if dir_bit && ino == BTRFS_FIRST_FREE_OBJECTID && try_btrfs_subvol_at(parent, name)? {
        return Ok(());
    }
    crate::safe_walk::unlink_in_if(
        parent,
        name,
        &dir.join(name),
        &mut Deletion { dry: false },
        dev,
        ino,
    )
}

/// [`wipe_children_except`] that asks `stop` before each child, leaving
/// the children not started in [`Wipe::not_reached`], and calls `gone`
/// with the name of each child once it is removed.
fn wipe_children_with(
    dir: &Path,
    keep: impl Fn(&OsStr) -> bool + Sync,
    stop: impl Fn() -> bool + Sync,
    gone: impl Fn(&OsStr) + Sync,
) -> io::Result<Wipe> {
    let Some(fd) = open_dir_nofollow(dir)? else {
        return Ok(Wipe::default());
    };
    wipe_fd(fd.as_raw_fd(), dir, keep, stop, gone)
}

fn wipe_fd(
    fd: RawFd,
    dir: &Path,
    keep: impl Fn(&OsStr) -> bool + Sync,
    stop: impl Fn() -> bool + Sync,
    gone: impl Fn(&OsStr) + Sync,
) -> io::Result<Wipe> {
    let entries: Vec<DirEnt> = read_dirfd_entries(fd)?
        .into_iter()
        .filter(|e| !keep(&e.name))
        .collect();
    // Always parallelise top-level wipe (full empty of files/ or info/).
    let results: Vec<Option<io::Result<()>>> = entries
        .par_iter()
        .map(|e| {
            if stop() {
                return None;
            }
            if test_fails(&e.name) {
                return Some(Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refused by RTRASH_TEST_FAIL_DELETE",
                )));
            }
            let r = remove_entry(fd, dir, e, 0);
            if r.is_ok() {
                gone(&e.name);
            }
            Some(r)
        })
        .collect();
    let mut out = Wipe::default();
    for (e, r) in entries.into_iter().zip(results) {
        match r {
            Some(Ok(())) => out.removed += 1,
            Some(Err(err)) => out.failed.push((e.name, err)),
            None => out.not_reached.push(e.name),
        }
    }
    Ok(out)
}

/// Wipe `files/`, then `info/` except the `.trashinfo` of each payload that
/// stayed behind, so a payload that could not go keeps its record instead
/// of turning into an orphan. Both roots are always tried.
///
/// A payload that `keep` names stays, with its record, and so does a
/// record that `keep_record` names: an empty leaves what it never counted
/// (round 245).
///
/// The first Ctrl-C stops the wipe before the next payload; see
/// [`wipe_pair`].
pub fn wipe_two_parallel(
    files: &Path,
    info: &Path,
    keep: impl Fn(&OsStr) -> bool + Sync,
    keep_record: impl Fn(&OsStr) -> bool + Sync,
) -> (io::Result<Wipe>, io::Result<Wipe>) {
    wipe_pair(files, info, crate::interrupt::requested, keep, keep_record)
}

/// After the `files/` pass: stop when a payload was not started, keep the
/// record of one that failed, and add the records already unlinked to the
/// `info/` count. Both wipe entry points share this so the pairing cannot
/// drift.
fn paired_info(
    ra: io::Result<Wipe>,
    taken: u64,
    wipe_info: impl FnOnce(&std::collections::HashSet<OsString>) -> io::Result<Wipe>,
) -> (io::Result<Wipe>, io::Result<Wipe>) {
    if matches!(&ra, Ok(w) if !w.not_reached.is_empty()) {
        return (
            ra,
            Ok(Wipe {
                removed: taken,
                ..Wipe::default()
            }),
        );
    }
    let kept: std::collections::HashSet<OsString> = match &ra {
        Ok(w) => w
            .failed
            .iter()
            .map(|(n, _)| {
                let mut i = n.clone();
                i.push(".trashinfo");
                i
            })
            .collect(),
        // files/ unreadable: keep every record.
        Err(_) => return (ra, Ok(Wipe::default())),
    };
    let rb = wipe_info(&kept).map(|mut w| {
        w.removed += taken;
        w
    });
    (ra, rb)
}

/// [`wipe_two_parallel`], asking `stop` before each payload. Each
/// payload's record goes right after it, in an
/// [`crate::interrupt::critical`] section, so a Ctrl-C never leaves a
/// record whose payload is gone. Once `stop` says so, the payloads not
/// started keep their records, and the rest of `info/` (strays, records
/// without a payload) stays as it was.
fn wipe_pair(
    files: &Path,
    info: &Path,
    stop: impl Fn() -> bool + Sync,
    keep: impl Fn(&OsStr) -> bool + Sync,
    keep_record: impl Fn(&OsStr) -> bool + Sync,
) -> (io::Result<Wipe>, io::Result<Wipe>) {
    let info_fd = open_dir_nofollow(info);
    let records = std::sync::atomic::AtomicU64::new(0);
    let ra = wipe_children_with(files, &keep, stop, |name| {
        let Ok(Some(fd)) = &info_fd else {
            return;
        };
        let mut rec = name.to_os_string();
        rec.push(".trashinfo");
        let Ok(rec_c) = CString::new(rec.as_bytes()) else {
            return;
        };
        let section = crate::interrupt::critical();
        // SAFETY: unlinkat(2) on a NUL-terminated name in an open dir. A
        // record that will not go is left to the info/ pass below, which
        // reports it.
        if unsafe { libc::unlinkat(fd.as_raw_fd(), rec_c.as_ptr(), 0) } == 0 {
            records.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        drop(section);
        crate::interrupt::test_seam("after-item");
    });
    let taken = records.load(std::sync::atomic::Ordering::Relaxed);
    paired_info(ra, taken, |kept| {
        // The record of a payload kept on purpose stays with it.
        let kept_payload = |n: &OsStr| {
            n.as_bytes()
                .strip_suffix(b".trashinfo")
                .is_some_and(|stem| keep(OsStr::from_bytes(stem)))
        };
        wipe_children_except(info, |n| {
            kept.contains(n) || kept_payload(n) || keep_record(n)
        })
    })
}

/// [`wipe_pair`] on directory descriptors already open. `files` and `info`
/// are those directories' paths, used only in errors. Neither descriptor
/// is closed.
pub(crate) fn wipe_pair_fds(
    files_fd: RawFd,
    info_fd: RawFd,
    files: &Path,
    info: &Path,
    stop: impl Fn() -> bool + Sync,
    keep: impl Fn(&OsStr) -> bool + Sync,
    keep_record: impl Fn(&OsStr) -> bool + Sync,
) -> (io::Result<Wipe>, io::Result<Wipe>) {
    let records = std::sync::atomic::AtomicU64::new(0);
    let ra = wipe_fd(files_fd, files, &keep, &stop, |name| {
        let mut rec = name.to_os_string();
        rec.push(".trashinfo");
        let Ok(rec_c) = CString::new(rec.as_bytes()) else {
            return;
        };
        let section = crate::interrupt::critical();
        // SAFETY: unlinkat(2) on a NUL-terminated name in the open info/.
        if unsafe { libc::unlinkat(info_fd, rec_c.as_ptr(), 0) } == 0 {
            records.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        drop(section);
        crate::interrupt::test_seam("after-item");
    });
    let taken = records.load(std::sync::atomic::Ordering::Relaxed);
    paired_info(ra, taken, |kept| {
        let kept_payload = |n: &OsStr| {
            n.as_bytes()
                .strip_suffix(b".trashinfo")
                .is_some_and(|stem| keep(OsStr::from_bytes(stem)))
        };
        wipe_fd(
            info_fd,
            info,
            |n| kept.contains(n) || kept_payload(n) || keep_record(n),
            || false,
            |_| {},
        )
    })
}

fn cstring_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// Make every later removal refuse entries named `name`, as it would an
/// item no ordinary user can make undeletable. Tests elsewhere in the
/// crate use it to fail a removal partway.
#[cfg(test)]
pub(crate) fn refuse_in_tests(name: &OsStr) {
    tests::FAIL.lock().unwrap().push(name.to_os_string());
}

/// Undo one [`refuse_in_tests`] so a later test is not refused that name.
#[cfg(test)]
pub(crate) fn accept_in_tests(name: &OsStr) {
    tests::FAIL.lock().unwrap().retain(|n| n != name);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// Entry names [`remove_entry`] refuses, to stand in for an item no
    /// ordinary user can make undeletable.
    pub(super) static FAIL: std::sync::Mutex<Vec<OsString>> = std::sync::Mutex::new(Vec::new());

    pub(super) fn fails(name: &OsStr) -> bool {
        FAIL.lock().unwrap().iter().any(|n| n == name)
    }

    fn chmod(p: &Path, mode: u32) {
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn owned_dirs_without_owner_access_are_opened_up_and_removed() {
        // A makepkg tree: `pkg` at 0311 (no read), plus no-write and
        // no-access directories, each holding files.
        let root = tmp_root("locked");
        let files = root.join("files");
        let tree = files.join("linux-6.1");
        for d in ["pkg/linux/usr", "ro/sub", "none"] {
            fs::create_dir_all(tree.join(d)).unwrap();
        }
        fs::write(tree.join("pkg/linux/usr/f"), b"x").unwrap();
        fs::write(tree.join("pkg/g"), b"x").unwrap();
        fs::write(tree.join("ro/sub/f"), b"x").unwrap();
        fs::write(tree.join("none/f"), b"x").unwrap();
        chmod(&tree.join("pkg/linux"), 0o311);
        chmod(&tree.join("pkg"), 0o311);
        chmod(&tree.join("ro/sub"), 0o500);
        chmod(&tree.join("ro"), 0o500);
        // Linux and Android open mode 000 with `O_PATH`, and the tree is
        // removed. The 0100 arm is every target other than Linux and
        // Android. macOS and FreeBSD remove that directory through an
        // `O_SEARCH` hold. The asserts below still require an empty
        // `failed` list and a removed tree on that whole arm.
        let none_mode = if cfg!(any(target_os = "linux", target_os = "android")) {
            0o000
        } else {
            0o100
        };
        chmod(&tree.join("none"), none_mode);
        let w = wipe_children_parallel(&files).unwrap();
        assert!(w.failed.is_empty(), "{:?}", w.failed);
        assert_eq!(w.removed, 1);
        assert!(!tree.exists());
        // remove_path takes the same route for a single payload, top
        // directory included.
        fs::create_dir_all(tree.join("a")).unwrap();
        fs::write(tree.join("a/f"), b"x").unwrap();
        chmod(&tree.join("a"), 0o311);
        chmod(&tree, 0o311);
        remove_path(&tree).unwrap();
        assert!(!tree.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_up_leaves_other_modes_and_files_alone() {
        let root = tmp_root("modes");
        fs::write(root.join("f"), b"x").unwrap();
        chmod(&root.join("f"), 0o000);
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        // Not a directory: untouched.
        assert!(!crate::safe_walk::own_dir_opened_up(
            libc::AT_FDCWD,
            &c(&root.join("f"))
        ));
        assert_eq!(fs::metadata(root.join("f")).unwrap().mode() & 0o7777, 0o000);
        // Our directory: owner rwx added, the other bits kept. A sandbox
        // can refuse a bit: the Nix build sandbox answers EPERM to chmod
        // with setuid or setgid, so a bit the system will not set is
        // skipped, and at least one must be tested.
        let mut tried = 0;
        for (special, name) in [(0o2000, "setgid"), (0o1000, "sticky")] {
            let d = root.join(name);
            fs::create_dir(&d).unwrap();
            let set = fs::set_permissions(&d, fs::Permissions::from_mode(special | 0o311));
            if let Err(e) = set {
                crate::test_skip::skip(&format!(
                    "{name} bit not tested: chmod refused it here: {e}"
                ));
                continue;
            }
            if fs::metadata(&d).unwrap().mode() & special == 0 {
                crate::test_skip::skip(&format!(
                    "{name} bit not tested: chmod did not keep it here"
                ));
                continue;
            }
            tried += 1;
            assert!(
                crate::safe_walk::own_dir_opened_up(libc::AT_FDCWD, &c(&d)),
                "{name}"
            );
            assert_eq!(
                fs::metadata(&d).unwrap().mode() & 0o7777,
                special | 0o711,
                "{name}"
            );
            // Already rwx for the owner: nothing to do.
            assert!(
                !crate::safe_walk::own_dir_opened_up(libc::AT_FDCWD, &c(&d)),
                "{name}"
            );
        }
        assert!(tried > 0, "no special mode bit could be set here");
        // A directory someone else owns is never changed.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = (libc::S_IFDIR | 0o311) as _;
        st.st_uid = unsafe { libc::geteuid() };
        assert!(crate::safe_walk::owned_dir_short_of_rwx(&st));
        st.st_uid = st.st_uid.wrapping_add(1);
        assert!(!crate::safe_walk::owned_dir_short_of_rwx(&st));
        chmod(&root.join("f"), 0o600);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wipe_keeps_going_and_keeps_the_record_of_what_stayed() {
        let root = tmp_root("keep");
        let (files, info) = (root.join("files"), root.join("info"));
        fs::create_dir_all(files.join("tree/deep")).unwrap();
        fs::create_dir_all(&info).unwrap();
        let stuck = format!("stuck-{}", std::process::id());
        fs::write(files.join("tree/deep").join(&stuck), b"x").unwrap();
        fs::write(files.join("tree/other"), b"x").unwrap();
        for n in ["a", "b"] {
            fs::write(files.join(n), b"x").unwrap();
        }
        for n in ["a", "b", "tree"] {
            fs::write(info.join(format!("{n}.trashinfo")), b"x").unwrap();
        }
        FAIL.lock().unwrap().push(stuck.clone().into());
        let (wf, wi) = wipe_two_parallel(&files, &info, |_| false, |_| false);
        FAIL.lock().unwrap().retain(|n| n != stuck.as_str());
        let (wf, wi) = (wf.unwrap(), wi.unwrap());
        assert_eq!(wf.removed, 2);
        assert_eq!(wf.failed.len(), 1);
        assert_eq!(wf.failed[0].0, "tree");
        // The error names the deepest path, once.
        let msg = wf.failed[0].1.to_string();
        let deep = files.join("tree/deep").join(&stuck);
        assert_eq!(
            msg,
            format!(
                "{}: {}",
                deep.display(),
                io::Error::from_raw_os_error(libc::EPERM)
            )
        );
        // Siblings of the stuck file went; the stuck one and its record stay.
        assert!(!files.join("tree/other").exists());
        assert!(deep.exists());
        assert_eq!(wi.removed, 2);
        assert!(info.join("tree.trashinfo").exists());
        assert!(!info.join("a.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rtrash-fastdelete-{}-{}-{}",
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

    /// Levels in the deep-tree tests. On macOS each step down a chain
    /// costs more the deeper it lies: in CI, 4099 levels take over a
    /// minute there and 20000 levels ran past 25 minutes, so it stops
    /// at 1000, still past its 1024-byte `PATH_MAX` and the fd budget.
    /// Elsewhere 4096 levels of a two-byte name pass `PATH_MAX` and the
    /// budget of 16, and still overflow the old 2 MiB stack.
    const DEEP: usize = if cfg!(target_os = "macos") {
        1000
    } else {
        4_096
    };
    const _: () = assert!(DEEP * 2 > libc::PATH_MAX as usize && DEEP > FD_BUDGET * 4);

    /// A chain of `levels` directories named `d` under `root`, with a
    /// file at every level in `files` and the level `locked` left at
    /// mode 0500 once the chain is built. Built with `mkdirat`, since its paths pass `PATH_MAX`.
    fn deep_chain(root: &Path, levels: usize, files: &[usize], locked: usize) {
        let c = CString::new(root.as_os_str().as_bytes()).unwrap();
        // SAFETY: plain descriptor calls on NUL-terminated names; each
        // descriptor is closed once the next one is open.
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(fd >= 0);
            let mut lock = -1;
            for i in 0..levels {
                assert_eq!(libc::mkdirat(fd, c"d".as_ptr(), 0o755), 0);
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                assert!(next >= 0);
                libc::close(fd);
                fd = next;
                if files.contains(&i) {
                    let f = libc::openat(fd, c"f".as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o644);
                    assert!(f >= 0);
                    libc::close(f);
                }
                if i == locked {
                    lock = libc::dup(fd);
                }
            }
            libc::close(fd);
            if lock >= 0 {
                assert_eq!(libc::fchmod(lock, 0o500), 0);
                libc::close(lock);
            }
        }
    }

    /// `sudo -n mount -t tmpfs` onto `mnt`. False when this host cannot.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn mount_tmpfs(mnt: &Path) -> bool {
        std::process::Command::new("sudo")
            .args(["-n", "mount", "-t", "tmpfs", "tmpfs"])
            .arg(mnt)
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn umount(mnt: &Path) {
        let _ = std::process::Command::new("sudo")
            .args(["-n", "umount"])
            .arg(mnt)
            .status();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    struct Umount<'a>(&'a Path);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    impl Drop for Umount<'_> {
        fn drop(&mut self) {
            umount(self.0);
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn removal_opens_owned_dirs_and_stops_at_another_device() {
        // 0500 and 0000 are directories this user owns but cannot search.
        // The symlink and the mount must both stay out of the walk.
        let root = tmp_root("cross");
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("precious"), b"keep").unwrap();
        let tree = root.join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("gone"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, tree.join("link")).unwrap();
        for (name, mode) in [("locked", 0o500), ("none", 0o000)] {
            let d = tree.join(name);
            fs::create_dir(&d).unwrap();
            fs::write(d.join("f"), b"x").unwrap();
            chmod(&d, mode);
        }
        let mnt = tree.join("mnt");
        fs::create_dir(&mnt).unwrap();
        if !mount_tmpfs(&mnt) {
            crate::test_skip::skip("tmpfs mount unavailable");
            for name in ["locked", "none"] {
                chmod(&tree.join(name), 0o755);
            }
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let _umount = Umount(&mnt);
        fs::write(mnt.join("precious"), b"keep-mnt").unwrap();
        let err = remove_path(&tree).unwrap_err();
        assert!(
            err.to_string().contains("another device"),
            "reported the mount: {err}"
        );
        assert!(tree.join("gone").exists());
        assert!(tree.join("locked").exists());
        assert!(tree.join("none").exists());
        assert!(tree.join("link").exists());
        assert_eq!(fs::read(real.join("precious")).unwrap(), b"keep");
        assert_eq!(fs::read(mnt.join("precious")).unwrap(), b"keep-mnt");
        drop(_umount);
        for name in ["locked", "none"] {
            chmod(&tree.join(name), 0o755);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deep_trees_go_without_recursion_or_an_fd_per_level() {
        // Paths pass PATH_MAX. 4096 levels with a frame per level would
        // overflow a 2 MiB rayon stack and need far more than 16 fds.
        let root = tmp_root("deep");
        let one = root.join("one");
        fs::create_dir(&one).unwrap();
        let locked = DEEP * 3 / 4;
        deep_chain(&one, DEEP, &[0, 99, locked, DEEP - 1], locked);
        remove_path(&one).unwrap();
        assert!(!one.exists());
        // The parallel wipe runs the same walk on rayon worker threads.
        let files = root.join("files");
        fs::create_dir(&files).unwrap();
        for n in ["a", "b"] {
            fs::create_dir(files.join(n)).unwrap();
            deep_chain(&files.join(n), DEEP, &[DEEP - 1], usize::MAX);
        }
        let w = wipe_children_parallel(&files).unwrap();
        assert!(w.failed.is_empty(), "{:?}", w.failed);
        assert_eq!(w.removed, 2);
        assert!(fs::read_dir(&files).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_usage_counts_trees_past_path_max() {
        // Files near the top and at the bottom: paths pass PATH_MAX,
        // where opening by path used to fail and count nothing.
        let root = tmp_root("deep-usage");
        let tree = root.join("t");
        fs::create_dir(&tree).unwrap();
        let levels = DEEP;
        deep_chain(&tree, levels, &[5, levels - 1], usize::MAX);
        // The expected sum, from one more walk down the chain.
        let c = CString::new(tree.as_os_str().as_bytes()).unwrap();
        let mut want = fs::symlink_metadata(&tree).unwrap().blocks() * 512;
        // SAFETY: plain descriptor calls on NUL-terminated names.
        unsafe {
            let mut fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            for i in 0..levels {
                let next = libc::openat(fd, c"d".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
                libc::close(fd);
                fd = next;
                let mut st: libc::stat = std::mem::zeroed();
                assert_eq!(libc::fstat(fd, &mut st), 0);
                want += st.st_blocks as u64 * 512;
                if i == 5 || i == levels - 1 {
                    let f = libc::openat(fd, c"f".as_ptr(), libc::O_WRONLY);
                    assert_eq!(libc::write(f, [1u8; 9000].as_ptr().cast(), 9000), 9000);
                    assert_eq!(libc::fsync(f), 0);
                    assert_eq!(libc::fstat(f, &mut st), 0);
                    libc::close(f);
                    want += st.st_blocks as u64 * 512;
                }
            }
            libc::close(fd);
        }
        assert!(want > 0);
        assert_eq!(disk_usage(&tree), want);
        remove_path(&tree).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reopened_parent_must_be_the_same_directory() {
        let root = tmp_root("reopen");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir(root.join("c")).unwrap();
        let open = |p: &Path| {
            let c = CString::new(p.as_os_str().as_bytes()).unwrap();
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert!(fd >= 0);
            unsafe { OwnedFd::from_raw_fd(fd) }
        };
        let a = fd_id(open(&root.join("a")).as_raw_fd()).unwrap();
        let b = open(&root.join("a/b"));
        assert_eq!(
            fd_id(reopen_parent(b.as_raw_fd(), a).unwrap().as_raw_fd()).unwrap(),
            a
        );
        // Moved under another parent: `..` now leads elsewhere.
        fs::rename(root.join("a/b"), root.join("c/b")).unwrap();
        let err = reopen_parent(b.as_raw_fd(), a).unwrap_err();
        assert!(err.to_string().contains("moved"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_nested_tree() {
        let root = tmp_root("nest");
        let tree = root.join("t");
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::write(tree.join("a/b/c"), b"x").unwrap();
        fs::write(tree.join("a/d"), b"y").unwrap();
        fs::write(tree.join("e"), b"z").unwrap();
        remove_path(&tree).unwrap();
        assert!(!tree.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wipe_children_clears_dir_keeps_root() {
        let root = tmp_root("wipe");
        fs::write(root.join("f1"), b"1").unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/x"), b"2").unwrap();
        let w = wipe_children_parallel(&root).unwrap();
        assert_eq!(w.removed, 2);
        assert!(w.failed.is_empty());
        assert!(root.is_dir());
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wipe_two_parallel_both() {
        let root = tmp_root("two");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        for i in 0..20 {
            fs::write(a.join(format!("f{i}")), b"x").unwrap();
            fs::write(b.join(format!("g{i}")), b"y").unwrap();
        }
        let (wa, wb) = wipe_two_parallel(&a, &b, |_| false, |_| false);
        assert_eq!(wa.unwrap().removed, 20);
        assert_eq!(wb.unwrap().removed, 20);
        assert!(fs::read_dir(&a).unwrap().next().is_none());
        assert!(fs::read_dir(&b).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// A wipe stopped partway leaves each payload it did not reach with
    /// its record, takes the record of each payload it removed, and leaves
    /// the rest of info/ alone.
    #[test]
    fn a_stopped_wipe_keeps_every_record_whose_payload_stays() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let root = tmp_root("stop");
        let (files, info) = (root.join("files"), root.join("info"));
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        for i in 0..64 {
            fs::write(files.join(format!("p{i}")), b"x").unwrap();
            fs::write(info.join(format!("p{i}.trashinfo")), b"x").unwrap();
        }
        fs::write(info.join("stray.txt"), b"x").unwrap();
        // The first three payloads asked about go; every later one stays.
        let asked = AtomicU64::new(0);
        let (wf, wi) = wipe_pair(
            &files,
            &info,
            || asked.fetch_add(1, Ordering::SeqCst) >= 3,
            |_| false,
            |_| false,
        );
        let (wf, wi) = (wf.unwrap(), wi.unwrap());
        assert_eq!(wf.removed, 3);
        assert_eq!(wf.not_reached.len(), 61);
        assert_eq!(wi.removed, 3);
        for i in 0..64 {
            let payload = files.join(format!("p{i}")).exists();
            let record = info.join(format!("p{i}.trashinfo")).exists();
            assert_eq!(payload, record, "p{i}: payload {payload}, record {record}");
        }
        assert!(info.join("stray.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_is_ok() {
        let root = tmp_root("miss");
        remove_path(&root.join("nope")).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_usage_counts_hard_links_once_like_du_b1() {
        let root = tmp_root("du-links");
        let d = root.join("d");
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("a"), vec![b'x'; 50_000]).unwrap();
        fs::hard_link(d.join("a"), d.join("sub/a-link")).unwrap();
        fs::write(d.join("sub/b"), vec![b'y'; 9000]).unwrap();
        let one = fs::symlink_metadata(d.join("a")).unwrap().blocks() * 512;
        let dirs = fs::symlink_metadata(&d).unwrap().blocks() * 512
            + fs::symlink_metadata(d.join("sub")).unwrap().blocks() * 512;
        let b = fs::symlink_metadata(d.join("sub/b")).unwrap().blocks() * 512;
        assert_eq!(disk_usage(&d), dirs + one + b);
        // Compare against GNU du only: on macOS, `du -sB1` printed
        // 512-byte blocks in CI.
        let gnu = std::process::Command::new("du")
            .args(["-sB1"])
            .arg(&d)
            .output()
            .ok()
            .filter(|o| o.status.success() && cfg!(target_os = "linux"));
        if let Some(o) = gnu {
            let n: u64 = String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if n > 0 {
                assert_eq!(disk_usage(&d), n);
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_usage_file_and_tree() {
        let root = tmp_root("du");
        let f = root.join("f");
        fs::write(&f, vec![b'x'; 4096]).unwrap();
        let file_u = disk_usage(&f);
        assert!(file_u >= 4096, "allocated size at least payload: {file_u}");
        let d = root.join("d");
        fs::create_dir(&d).unwrap();
        fs::write(d.join("a"), vec![b'y'; 2048]).unwrap();
        fs::write(d.join("b"), vec![b'z'; 2048]).unwrap();
        let tree_u = disk_usage(&d);
        assert!(tree_u >= 4096, "tree at least children: {tree_u}");
        assert_eq!(format_bytes(512), "512 B");
        assert!(format_bytes(1536).contains("KiB"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wide_tree_parallel_remove() {
        let root = tmp_root("wide");
        let tree = root.join("w");
        fs::create_dir_all(&tree).unwrap();
        for i in 0..64 {
            let sub = tree.join(format!("s{i}"));
            fs::create_dir_all(&sub).unwrap();
            for j in 0..8 {
                fs::write(sub.join(format!("f{j}")), b"z").unwrap();
            }
        }
        remove_path(&tree).unwrap();
        assert!(!tree.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
