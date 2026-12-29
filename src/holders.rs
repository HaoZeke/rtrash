//! Which live processes hold a path, the question lsof and fuser answer.
//!
//! Linux reads `/proc/PID/{fd,cwd,root,exe,maps}`; macOS asks libproc for
//! each process's open vnodes, working and root directories and executable.
//! Windows asks the Restart Manager which processes have the files open,
//! one query per path asked about, since it names no file per process.
//! Without root, other users' processes cannot be read; the snapshot counts
//! them so a caller can say the answer is partial.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One way one process holds one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub pid: u32,
    pub uid: Option<u32>,
    pub command: String,
    /// `fd N`, `cwd`, `root`, `exe` or `mmap`.
    pub how: String,
    pub path: PathBuf,
    /// The command line, arguments separated by spaces, when the
    /// platform gives one. Linux reads `/proc/PID/cmdline` and keeps at
    /// most 4096 bytes. Empty where it cannot be read.
    pub cmdline: String,
    /// Every name the process goes by: its short command name (which
    /// Linux cuts to 15 bytes), and the file names of its executable
    /// and of its first argument.
    pub names: Vec<String>,
}

impl Hold {
    /// Does the process go by `name`?
    pub fn is(&self, name: &str) -> bool {
        self.command == name || self.names.iter().any(|n| n == name)
    }
}

/// `pid 12 (vim, fd 3), pid 40 (bash, cwd)`, with at most three processes.
pub fn describe(holds: &[Hold]) -> String {
    let mut pids: Vec<u32> = holds.iter().map(|h| h.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    let mut parts: Vec<String> = pids
        .iter()
        .take(3)
        .map(|&pid| {
            let mine: Vec<&Hold> = holds.iter().filter(|h| h.pid == pid).collect();
            let mut hows: Vec<&str> = mine.iter().map(|h| h.how.as_str()).collect();
            hows.sort_unstable();
            hows.dedup();
            format!(
                "pid {pid} ({}, {})",
                crate::util::err_text(&mine[0].command),
                hows.join(", ")
            )
        })
        .collect();
    if pids.len() > 3 {
        parts.push(format!("{} more", pids.len() - 3));
    }
    parts.join(", ")
}

/// The file name of a path given as bytes or text, for the scanners of
/// Linux, macOS and Windows.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn base_name(p: &Path) -> Option<String> {
    p.file_name().map(|f| f.to_string_lossy().into_owned())
}

/// What `Snapshot::probe` found for one path.
pub struct Probe {
    pub holds: Vec<Hold>,
    /// The answer may miss a holder: some file below the path was not
    /// checked.
    pub unchecked: bool,
}

/// Every hold of every readable process at one moment, keyed by path.
#[derive(Debug, Default)]
pub struct Snapshot {
    held: BTreeMap<PathBuf, Vec<Hold>>,
    /// Processes whose descriptors could not be read (another user's, without root).
    pub unreadable: usize,
    /// False where rtrash has no way to list holders.
    pub supported: bool,
    /// Paths outside these trees are dropped (none are when it is
    /// empty); only the Linux and macOS scanners and the Windows query
    /// read it.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    roots: Vec<PathBuf>,
    /// Read memory maps (Linux only; libproc gives none).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    maps: bool,
}

impl Snapshot {
    /// Scan the running processes, leaving out this one.
    pub fn take() -> Snapshot {
        Snapshot::take_under(&[])
    }

    /// Like `take`, but keep only holds on or below one of `roots`
    /// (all of them when `roots` is empty), which saves most of the work.
    pub fn take_under(roots: &[PathBuf]) -> Snapshot {
        Snapshot::scan_under(roots, true)
    }

    /// Like `take_under`; with `maps` false, memory maps are not read,
    /// which on Linux is about half the cost of a scan.
    pub fn scan_under(roots: &[PathBuf], maps: bool) -> Snapshot {
        let mut s = Snapshot {
            supported: SUPPORTED,
            maps,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            roots: roots.iter().map(|r| resolve(r)).collect(),
            ..Snapshot::default()
        };
        // No scanner here, so nothing found needs narrowing.
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = roots;
        scan(&mut s);
        s
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wanted(&self, path: &Path) -> bool {
        self.roots.is_empty() || self.roots.iter().any(|r| path.starts_with(r))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn add(&mut self, hold: Hold) {
        if !self.wanted(&hold.path) {
            return;
        }
        let list = self.held.entry(hold.path.clone()).or_default();
        if !list.iter().any(|h| h.pid == hold.pid && h.how == hold.how) {
            list.push(hold);
        }
    }

    /// Holds on `path` or anything below it.
    /// Paths compare by component, so everything below `path` sorts
    /// right after it and before any sibling.
    #[cfg(unix)]
    pub fn under(&self, path: &Path) -> Vec<Hold> {
        let key = resolve(path);
        self.held
            .range(key.clone()..)
            .take_while(|(p, _)| p.starts_with(&key))
            .flat_map(|(_, v)| v.iter().cloned())
            .collect()
    }

    /// Holds on `path` or anything below it, asked of the Restart
    /// Manager now.
    #[cfg(windows)]
    pub fn under(&self, path: &Path) -> Vec<Hold> {
        self.probe(path).holds
    }

    /// `under`, and whether the answer covers every file below `path`. On
    /// Windows the Restart Manager answers per path, and its query can fail
    /// or stop at a file limit; elsewhere one scan covers every path.
    #[cfg(windows)]
    pub fn probe(&self, path: &Path) -> Probe {
        let _ = (&self.held, &self.roots, self.maps);
        let (holds, complete) = win::query(&resolve(path));
        Probe {
            holds,
            unchecked: !complete,
        }
    }

    /// `under`, and whether the answer covers every file below `path`.
    /// Always so here, but in debug builds `RTRASH_TEST_PARTIAL=NAME` makes
    /// a path with that last component an unchecked one, which stands in
    /// for a failed Windows query in tests.
    #[cfg(unix)]
    pub fn probe(&self, path: &Path) -> Probe {
        let unchecked = cfg!(debug_assertions)
            && std::env::var_os("RTRASH_TEST_PARTIAL")
                .is_some_and(|n| path.file_name() == Some(n.as_os_str()));
        Probe {
            holds: self.under(path),
            unchecked,
        }
    }

    /// True when a live process holds `path` or anything below it.
    pub fn holds(&self, path: &Path) -> bool {
        !self.under(path).is_empty()
    }

    /// Why an empty answer from `under` does not prove a path is free:
    /// the platform lists no holders, or some process (another user's,
    /// without root) could not be inspected. None when every process was
    /// seen. The paths a caller asked about are not counted; see `gap_of`.
    pub fn gap(&self) -> Option<String> {
        self.gap_of(0)
    }

    /// [`gap`](Snapshot::gap) for an answer in which `unchecked_paths`
    /// paths were not checked in full (`Probe::unchecked`). The count comes
    /// from the caller, so a path checked in full is never held to the
    /// failure of another.
    pub fn gap_of(&self, unchecked_paths: usize) -> Option<String> {
        if !self.supported {
            return Some("cannot tell which processes hold files on this platform".to_string());
        }
        let mut parts = Vec::new();
        if self.unreadable > 0 && !test_sees_all() {
            parts.push(format!(
                "{} could not be inspected",
                crate::util::plural(self.unreadable as u64, "process", "processes")
            ));
        }
        if unchecked_paths > 0 {
            parts.push(format!(
                "{} could not be checked in full",
                crate::util::plural(unchecked_paths as u64, "path", "paths")
            ));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// Debug builds only: a test that is not root takes the processes it could
/// not inspect for ones it did.
fn test_sees_all() -> bool {
    cfg!(debug_assertions) && std::env::var_os("RTRASH_TEST_HOLDERS_SEEN").is_some()
}

/// The path made absolute; Windows keeps it as given, since the Restart
/// Manager takes ordinary paths.
#[cfg(windows)]
pub fn resolve(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The path with its parent's symlinks resolved, as the kernel reports it,
/// but the last component kept (a symlink is not its target).
#[cfg(unix)]
pub fn resolve(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(abs),
        _ => abs,
    }
}

/// Is `pid` a live process (EPERM still means it exists)?
#[cfg(unix)]
pub fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "linux")]
const SUPPORTED: bool = true;

/// Where the process folders are: `/proc`, or in debug builds the folder
/// `RTRASH_TEST_PROC` names, so a test can stand in a few processes. A
/// process folder there that holds a file named `denied` reads as one
/// this user may not inspect, which a test run as root cannot get from
/// file modes. That mark takes the same exited-state check as a refused
/// directory of `/proc`.
#[cfg(target_os = "linux")]
fn proc_dir() -> PathBuf {
    if cfg!(debug_assertions) {
        if let Some(d) = std::env::var_os("RTRASH_TEST_PROC") {
            return PathBuf::from(d);
        }
    }
    PathBuf::from("/proc")
}

#[cfg(target_os = "linux")]
fn scan(s: &mut Snapshot) {
    scan_in(s, &proc_dir());
}

#[cfg(target_os = "linux")]
fn scan_in(s: &mut Snapshot, procs: &Path) {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    let me = std::process::id();
    let Ok(dir) = fs::read_dir(procs) else {
        s.supported = false;
        return;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        let base = entry.path();
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        let mut denied = false;
        // The `denied` file is the stand-in for a refused directory. It
        // must reach the exited-state check below, not count on its own:
        // a test run as root cannot get `PermissionDenied` from a mode.
        if procs != Path::new("/proc") && base.join("denied").exists() {
            denied = true;
        }
        for link in ["cwd", "root", "exe"] {
            match fs::read_link(base.join(link)) {
                Ok(p) => {
                    if let Some(p) = live_path(p) {
                        if !(link == "root" && p == Path::new("/")) && s.wanted(&p) {
                            found.push((link.to_string(), p));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
                Err(_) => {}
            }
        }
        match fs::read_dir(base.join("fd")) {
            Ok(fds) => {
                for fd in fds.flatten() {
                    if let Ok(p) = fs::read_link(fd.path()) {
                        if let Some(p) = live_path(p) {
                            if s.wanted(&p) {
                                let n = fd.file_name().to_string_lossy().into_owned();
                                found.push((format!("fd {n}"), p));
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
        let maps = if s.maps {
            fs::read(base.join("maps"))
        } else {
            Err(std::io::ErrorKind::Unsupported.into())
        };
        if let Ok(maps) = maps {
            let mut seen: Vec<&[u8]> = Vec::new();
            for line in maps.split(|&b| b == b'\n') {
                // address perms offset dev inode path; the path may hold spaces.
                let Some(at) = line.iter().position(|&b| b == b'/') else {
                    continue;
                };
                let p = &line[at..];
                let os = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(p);
                if !s.wanted(Path::new(os)) || seen.contains(&p) {
                    continue;
                }
                seen.push(p);
                if let Some(p) = live_path(PathBuf::from(os)) {
                    found.push(("mmap".to_string(), p));
                }
            }
        }
        if !found.is_empty() {
            // Name and owner only for a process that holds something.
            let uid = fs::metadata(&base).ok().map(|m| m.uid());
            let command = fs::read_to_string(base.join("comm"))
                .map(|c| c.trim_end_matches('\n').to_string())
                .unwrap_or_default();
            let cmdline = process_cmdline(&base);
            let mut names = Vec::new();
            if let Some(n) = fs::read_link(base.join("exe"))
                .ok()
                .and_then(live_path)
                .and_then(|e| base_name(&e))
            {
                names.push(n);
            }
            if let Ok(raw) = fs::read(base.join("cmdline")) {
                let argv0 = raw.split(|&b| b == 0).next().unwrap_or_default();
                let argv0 = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(argv0);
                if let Some(n) = base_name(Path::new(argv0)) {
                    if !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
            for (how, path) in found {
                s.add(Hold {
                    pid,
                    uid,
                    command: command.clone(),
                    how,
                    path,
                    cmdline: cmdline.clone(),
                    names: names.clone(),
                });
            }
        }
        if denied && !has_exited(&base) {
            s.unreadable += 1;
        }
    }
}

/// The command line of a process, arguments separated by spaces, at
/// most 4096 bytes. Empty when `/proc/PID/cmdline` cannot be read.
#[cfg(target_os = "linux")]
fn process_cmdline(base: &Path) -> String {
    let Ok(raw) = std::fs::read(base.join("cmdline")) else {
        return String::new();
    };
    let raw = if raw.len() > 4096 {
        &raw[..4096]
    } else {
        &raw[..]
    };
    String::from_utf8_lossy(raw)
        .trim_end_matches('\0')
        .replace('\0', " ")
}

/// A process that has exited and waits for its parent to reap it (state
/// `Z`), or is being torn down (`X`), holds nothing. The kernel refuses
/// the folder of its open files, so it must not count as one that could
/// not be inspected: any run beside a busy parent would see one now and
/// then, and `--in-use=refuse` would turn away a file nobody holds.
#[cfg(target_os = "linux")]
fn has_exited(base: &Path) -> bool {
    std::fs::read_to_string(base.join("stat")).is_ok_and(|stat| exited_state(&stat))
}

/// Whether the `/proc/PID/stat` text names an exited process. The state is
/// the field after the command name, which sits in parentheses and may
/// itself hold spaces and parentheses, so it is read after the last `)`.
#[cfg(target_os = "linux")]
fn exited_state(stat: &str) -> bool {
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| matches!(state, "Z" | "X" | "x"))
}

/// Absolute paths only (not `socket:[N]` or `anon_inode:...`), with the
/// kernel's ` (deleted)` mark dropped.
#[cfg(target_os = "linux")]
fn live_path(p: PathBuf) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let b = p.as_os_str().as_bytes();
    if b.first() != Some(&b'/') {
        return None;
    }
    let b = b.strip_suffix(b" (deleted)").unwrap_or(b);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(b)))
}

/// dust #517 and 33(h): what files that were deleted but are still open
/// hold on some file systems. The space returns only when the last
/// process closes them, which explains a gap between df and du.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenDeleted {
    /// Deleted files, each (device, inode) once however many hold it.
    pub files: u64,
    /// Their allocated bytes (`st_blocks * 512`).
    pub disk: u64,
    /// Their lengths.
    pub apparent: u64,
    /// Processes whose descriptors could not be read (another user's,
    /// without root), so the figures are lower bounds.
    pub unreadable: u64,
}

/// Does the descriptor link `target` name a file deleted since it was
/// opened? The kernel marks such a link ` (deleted)`; a socket or pipe
/// (`socket:[N]`) is no path at all.
#[cfg(any(target_os = "linux", test))]
pub fn is_deleted_link(target: &[u8]) -> bool {
    target.first() == Some(&b'/') && target.ends_with(b" (deleted)")
}

/// 33(h): the deleted files still open on the devices `devs`, from the
/// descriptor links of every process in /proc. A link marked deleted
/// counts when its file has no name left (link count 0) and lies on one
/// of `devs`. None when /proc cannot be read.
#[cfg(target_os = "linux")]
pub fn open_deleted(devs: &std::collections::HashSet<u64>) -> Option<OpenDeleted> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::fs::read_dir("/proc").ok()?;
    let procs = dir.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let pid = !name.is_empty() && name.as_bytes().iter().all(u8::is_ascii_digit);
        pid.then(|| entry.path())
    });
    Some(open_deleted_in(procs, devs))
}

/// [`open_deleted`] over the process folders `procs` (`/proc/PID`).
#[cfg(target_os = "linux")]
fn open_deleted_in(
    procs: impl Iterator<Item = PathBuf>,
    devs: &std::collections::HashSet<u64>,
) -> OpenDeleted {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut out = OpenDeleted::default();
    for proc_dir in procs {
        let fds = match std::fs::read_dir(proc_dir.join("fd")) {
            Ok(fds) => fds,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                out.unreadable = out.unreadable.saturating_add(1);
                continue;
            }
            // The process ended since the listing.
            Err(_) => continue,
        };
        for fd in fds.flatten() {
            let link = fd.path();
            let Ok(target) = std::fs::read_link(&link) else {
                continue;
            };
            if !is_deleted_link(target.as_os_str().as_bytes()) {
                continue;
            }
            // The metadata of the open file itself, through the link.
            let Ok(m) = std::fs::metadata(&link) else {
                continue;
            };
            if !m.is_file() || m.nlink() != 0 || !devs.contains(&m.dev()) {
                continue;
            }
            if seen.insert((m.dev(), m.ino())) {
                out.files = out.files.saturating_add(1);
                out.disk = out.disk.saturating_add(crate::du_fs::disk_bytes(&link, &m));
                out.apparent = out.apparent.saturating_add(m.len());
            }
        }
    }
    out
}

/// 33(h) and 35(b) on macOS: the deleted files still open on the devices
/// `devs`, from the descriptors that libproc lists for every process.
/// None when the process list cannot be read.
#[cfg(target_os = "macos")]
pub fn open_deleted(devs: &std::collections::HashSet<u64>) -> Option<OpenDeleted> {
    Some(open_deleted_of(all_pids()?, devs))
}

/// Every process ID that libproc lists; None when the list fails.
#[cfg(target_os = "macos")]
fn all_pids() -> Option<Vec<libc::c_int>> {
    use std::mem::size_of;
    // SAFETY: proc_listallpids writes at most `bytes` bytes into `pids`
    // and returns how many IDs it wrote.
    unsafe {
        let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if n <= 0 {
            return None;
        }
        let mut pids = vec![0 as libc::c_int; n as usize * 2 + 64];
        let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::c_int>()).ok()?;
        let got = libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes);
        if got <= 0 {
            return None;
        }
        pids.truncate(got as usize);
        Some(pids)
    }
}

/// [`open_deleted`] over the processes `pids`. A vnode descriptor counts
/// when its file is a regular one with no name left (link count 0) on
/// one of `devs`, each (device, inode) once. A process whose descriptors
/// this user may not list counts as unreadable; one that ended does not.
#[cfg(target_os = "macos")]
fn open_deleted_of(pids: Vec<libc::c_int>, devs: &std::collections::HashSet<u64>) -> OpenDeleted {
    use std::mem::{size_of, zeroed};
    let mut seen: std::collections::HashSet<(u32, u64)> = std::collections::HashSet::new();
    let mut out = OpenDeleted::default();
    // dev_t has 32 bits here; compare those bits however a caller widened
    // them.
    let on_devs = |dev: u32| devs.iter().any(|&d| d as u32 == dev);
    let blank = libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    };
    for pid in pids.into_iter().filter(|&p| p > 0) {
        let one = size_of::<libc::proc_fdinfo>();
        // SAFETY: as in `scan`: libproc fills a caller-sized buffer of
        // plain data and returns the bytes it wrote.
        let got = unsafe {
            let need = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
            if need > 0 {
                let mut fds = vec![blank; need as usize / one + 16];
                let cap = libc::c_int::try_from(fds.len() * one).unwrap_or(0);
                let n =
                    libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), cap);
                fds.truncate(usize::try_from(n).unwrap_or(0) / one);
                (n > 0).then_some(fds)
            } else {
                None
            }
        };
        let Some(fds) = got else {
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                out.unreadable = out.unreadable.saturating_add(1);
            }
            continue;
        };
        for fd in fds
            .iter()
            .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        {
            // SAFETY: as above; the call fills `vi`, which is plain data.
            let vi = unsafe {
                let mut vi: VnodeFdinfoWithPath = zeroed();
                let sz = size_of::<VnodeFdinfoWithPath>() as libc::c_int;
                let n = libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&mut vi as *mut VnodeFdinfoWithPath).cast(),
                    sz,
                );
                (n == sz).then_some(vi)
            };
            let Some(vi) = vi else { continue };
            let st = &vi.pvip.vip_vi.vi_stat;
            let regular = st.vst_mode & libc::S_IFMT == libc::S_IFREG;
            if !regular || st.vst_nlink != 0 || !on_devs(st.vst_dev) {
                continue;
            }
            if seen.insert((st.vst_dev, st.vst_ino)) {
                out.files = out.files.saturating_add(1);
                // libproc's stat of the open file: no name is left to stat.
                let blocks = u64::try_from(st.vst_blocks).unwrap_or(0);
                out.disk = out.disk.saturating_add(blocks.saturating_mul(512));
                let len = u64::try_from(st.vst_size).unwrap_or(0);
                out.apparent = out.apparent.saturating_add(len);
            }
        }
    }
    out
}

/// 33(h): Windows has no cheap list of every open file; there is nothing
/// to report.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn open_deleted(_devs: &std::collections::HashSet<u64>) -> Option<OpenDeleted> {
    None
}

#[cfg(target_os = "macos")]
const SUPPORTED: bool = true;

/// `struct proc_fileinfo` from sys/proc_info.h (libc does not carry it).
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcFileinfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct vnode_fdinfowithpath` from sys/proc_info.h.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdinfoWithPath {
    pfi: ProcFileinfo,
    pvip: libc::vnode_info_path,
}

#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

/// Whether a failed libproc inspection means the process exited after
/// `proc_listallpids` listed it.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn process_is_gone(error: Option<i32>) -> bool {
    error == Some(libc::ESRCH)
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(any(target_os = "macos", all(test, unix)))]
enum ZeroList {
    Empty,
    Gone,
    Unreadable,
}

/// What a zero-byte PROC_PIDLISTFDS result means after errno was cleared.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn zero_list(error: Option<i32>) -> ZeroList {
    match error {
        Some(0) => ZeroList::Empty,
        Some(libc::ESRCH) => ZeroList::Gone,
        _ => ZeroList::Unreadable,
    }
}

#[cfg(target_os = "macos")]
fn vip_path(v: &libc::vnode_info_path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: the 32x32 array is MAXPATHLEN contiguous bytes.
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(v.vip_path.as_ptr().cast::<u8>(), 1024) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let b = &bytes[..end];
    (b.first() == Some(&b'/')).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(b)))
}

#[cfg(target_os = "macos")]
fn scan(s: &mut Snapshot) {
    use std::mem::{size_of, zeroed};
    let me = std::process::id();
    // SAFETY: libproc calls fill caller-sized buffers and return the byte
    // or entry count written; every struct is plain data.
    unsafe {
        let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if n <= 0 {
            s.supported = false;
            return;
        }
        let mut pids = vec![0 as libc::c_int; n as usize * 2 + 64];
        let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::c_int>()).unwrap_or(0);
        let got = libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes);
        if got <= 0 {
            s.supported = false;
            return;
        }
        pids.truncate(got as usize);
        'processes: for &pid in &pids {
            if pid <= 0 || pid as u32 == me {
                continue;
            }
            let mut bsd: libc::proc_bsdinfo = zeroed();
            let sz = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let (uid, mut command) = if libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut bsd as *mut libc::proc_bsdinfo).cast(),
                sz,
            ) == sz
            {
                let name: Vec<u8> = bsd
                    .pbi_comm
                    .iter()
                    .take_while(|&&c| c != 0)
                    .map(|&c| c as u8)
                    .collect();
                (
                    Some(bsd.pbi_uid),
                    String::from_utf8_lossy(&name).into_owned(),
                )
            } else {
                (None, String::new())
            };
            let mut denied = false;
            let mut buf = vec![0u8; 4096];
            let len = libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32);
            let exe = if len > 0 {
                use std::os::unix::ffi::OsStrExt;
                Some(PathBuf::from(std::ffi::OsStr::from_bytes(
                    &buf[..len as usize],
                )))
            } else {
                None
            };
            if command.is_empty() {
                if let Some(e) = &exe {
                    command = e
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }
            }
            let pid_u = pid as u32;
            let names: Vec<String> = exe.as_deref().and_then(base_name).into_iter().collect();
            let hold = |how: &str, path: PathBuf| Hold {
                pid: pid_u,
                uid,
                command: command.clone(),
                how: how.to_string(),
                path,
                cmdline: String::new(),
                names: names.clone(),
            };
            let mut holds = Vec::new();
            if let Some(e) = exe {
                holds.push(hold("exe", e));
            }
            let mut vp: libc::proc_vnodepathinfo = zeroed();
            let sz = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            if libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut vp as *mut libc::proc_vnodepathinfo).cast(),
                sz,
            ) == sz
            {
                if let Some(p) = vip_path(&vp.pvi_cdir) {
                    holds.push(hold("cwd", p));
                }
                if let Some(p) = vip_path(&vp.pvi_rdir) {
                    if p != Path::new("/") {
                        holds.push(hold("root", p));
                    }
                }
            } else {
                let error = std::io::Error::last_os_error().raw_os_error();
                if process_is_gone(error) {
                    continue 'processes;
                }
                denied = true;
            }
            // An empty descriptor list is a successful zero-byte result,
            // so clear errno before distinguishing it from a failed query.
            *libc::__error() = 0;
            let need = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
            if need > 0 {
                let count = need as usize / size_of::<libc::proc_fdinfo>() + 16;
                let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(count);
                let cap = (count * size_of::<libc::proc_fdinfo>()) as libc::c_int;
                *libc::__error() = 0;
                let got =
                    libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), cap);
                if got > 0 {
                    fds.set_len(got as usize / size_of::<libc::proc_fdinfo>());
                    for fd in &fds {
                        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                            continue;
                        }
                        let mut vi: VnodeFdinfoWithPath = zeroed();
                        let sz = size_of::<VnodeFdinfoWithPath>() as libc::c_int;
                        *libc::__error() = 0;
                        let got = libc::proc_pidfdinfo(
                            pid,
                            fd.proc_fd,
                            PROC_PIDFDVNODEPATHINFO,
                            (&mut vi as *mut VnodeFdinfoWithPath).cast(),
                            sz,
                        );
                        if got == sz {
                            if let Some(p) = vip_path(&vi.pvip) {
                                holds.push(hold(&format!("fd {}", fd.proc_fd), p));
                            }
                        } else {
                            let error = std::io::Error::last_os_error().raw_os_error();
                            if process_is_gone(error) {
                                continue 'processes;
                            }
                        }
                    }
                } else {
                    let error = std::io::Error::last_os_error().raw_os_error();
                    match zero_list(error) {
                        ZeroList::Empty => {}
                        ZeroList::Gone => continue 'processes,
                        ZeroList::Unreadable => denied = true,
                    }
                }
            } else {
                let error = std::io::Error::last_os_error().raw_os_error();
                match zero_list(error) {
                    ZeroList::Empty => {}
                    ZeroList::Gone => continue 'processes,
                    ZeroList::Unreadable => denied = true,
                }
            }
            for h in holds {
                s.add(h);
            }
            if denied {
                s.unreadable += 1;
            }
        }
    }
}

#[cfg(windows)]
const SUPPORTED: bool = true;

/// Windows asks per path in `Snapshot::under` instead.
#[cfg(windows)]
fn scan(_s: &mut Snapshot) {}

/// Is `pid` a live process? A process this user may not open is taken
/// to be alive.
#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is checked and closed; the out pointer is valid.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        ok && code == STILL_ACTIVE
    }
}

/// The folder walk behind the Windows query, apart from the platform so
/// that tests on Linux can run it: which regular files lie at or below a
/// path, and whether the list is whole.
#[cfg(any(windows, test))]
mod listing {
    use std::io;
    use std::path::{Path, PathBuf};

    /// At most this many files of a directory go to one query.
    pub const MAX_FILES: usize = 4096;

    pub enum Kind {
        Dir,
        File,
        Other,
        /// The type could not be read, so the entry is neither walked nor queried.
        Unknown,
    }

    pub struct Item {
        pub path: PathBuf,
        pub kind: Kind,
    }

    pub type Items = Box<dyn Iterator<Item = Item>>;

    /// The entries of the folder `d`, as the file system gives them.
    pub fn read(d: &Path) -> io::Result<Items> {
        Ok(typed(d, std::fs::read_dir(d)?))
    }

    /// `entries`, each with its kind. An entry the listing failed to give
    /// is one more `Kind::Unknown` item, so the walk sees that something
    /// was skipped instead of taking the folder for whole.
    pub fn typed(
        dir: &Path,
        entries: impl Iterator<Item = io::Result<std::fs::DirEntry>> + 'static,
    ) -> Items {
        let dir = dir.to_path_buf();
        Box::new(entries.map(move |e| match e {
            Ok(e) => Item {
                path: e.path(),
                kind: match e.file_type() {
                    Ok(t) if t.is_dir() => Kind::Dir,
                    Ok(t) if t.is_file() => Kind::File,
                    Ok(_) => Kind::Other,
                    Err(_) => Kind::Unknown,
                },
            },
            Err(_) => Item {
                path: dir.clone(),
                kind: Kind::Unknown,
            },
        }))
    }

    /// The regular files at or below `path`, never through a link, and
    /// whether the list is whole: false when the path or a folder below it
    /// could not be read, or a file beyond `MAX_FILES` was left out.
    pub fn files(path: &Path) -> (Vec<PathBuf>, bool) {
        let m = match crate::util::look(path) {
            crate::util::Look::There(m) => m,
            crate::util::Look::Gone => return (Vec::new(), true),
            crate::util::Look::Unreachable(_) => return (Vec::new(), false),
        };
        if m.is_file() {
            return (vec![path.to_path_buf()], true);
        }
        if !m.is_dir() {
            return (Vec::new(), true);
        }
        walk(path, &read)
    }

    /// [`files`] for a folder, reading each folder below it through `read`.
    pub fn walk(dir: &Path, read: &dyn Fn(&Path) -> io::Result<Items>) -> (Vec<PathBuf>, bool) {
        let mut out = Vec::new();
        let mut whole = true;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(items) = read(&d) else {
                whole = false;
                continue;
            };
            for item in items {
                match item.kind {
                    Kind::Dir => stack.push(item.path),
                    Kind::File => {
                        if out.len() == MAX_FILES {
                            return (out, false);
                        }
                        out.push(item.path);
                    }
                    Kind::Other => {}
                    Kind::Unknown => whole = false,
                }
            }
        }
        (out, whole)
    }
}

/// How one `RmGetList` call ended, apart from the Windows types.
#[cfg(any(windows, test))]
enum Reply {
    /// It filled this many entries.
    Done(usize),
    /// The buffer was too small; this many entries are needed.
    More(usize),
    Failed,
}

/// The entries `get` fills, asking up to four times and growing a buffer of
/// `blank` entries when it says more are needed. Entries come back only from
/// a call that finished: a list that kept outgrowing the buffer gives None,
/// not a buffer of blank entries.
#[cfg(any(windows, test))]
fn fill_list<T>(blank: impl Fn() -> T, mut get: impl FnMut(&mut [T]) -> Reply) -> Option<Vec<T>> {
    let mut buf: Vec<T> = Vec::new();
    for _ in 0..4 {
        match get(&mut buf) {
            Reply::Done(n) => {
                buf.truncate(n);
                return Some(buf);
            }
            Reply::More(need) => buf = (0..need + 4).map(|_| blank()).collect(),
            Reply::Failed => return None,
        }
    }
    None
}

#[cfg(windows)]
mod win {
    use super::{base_name, fill_list, Hold, Reply};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
        RM_PROCESS_INFO,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn wide_str(w: &[u16]) -> String {
        let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
        std::ffi::OsString::from_wide(&w[..end])
            .to_string_lossy()
            .into_owned()
    }

    /// The full path of a process's executable, when this user may ask.
    fn exe_of(pid: u32) -> Option<PathBuf> {
        // SAFETY: the handle is checked and closed; the buffer outlives the call.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            ok.then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize])))
        }
    }

    /// The processes that have `path`, or a file below it, open, and
    /// whether the Restart Manager answered for every file it was given.
    pub fn query(path: &Path) -> (Vec<Hold>, bool) {
        let (files, mut complete) = super::listing::files(path);
        if files.is_empty() {
            return (Vec::new(), complete);
        }
        let wide: Vec<Vec<u16>> = files
            .iter()
            .map(|f| crate::util::win_path(f.as_path()))
            .collect();
        let ptrs: Vec<*const u16> = wide.iter().map(|w| w.as_ptr()).collect();
        let me = std::process::id();
        let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();
        let mut answered = false;
        // SAFETY: every pointer handed over points into a live buffer of
        // the stated length, and the session always ends.
        unsafe {
            let mut session = 0u32;
            let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
            if RmStartSession(&mut session, 0, key.as_mut_ptr()) != ERROR_SUCCESS {
                return (Vec::new(), false);
            }
            let n = u32::try_from(ptrs.len()).unwrap_or(u32::MAX);
            if RmRegisterResources(
                session,
                n,
                ptrs.as_ptr(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
            ) == ERROR_SUCCESS
            {
                let got = fill_list(
                    || std::mem::zeroed::<RM_PROCESS_INFO>(),
                    |buf| {
                        let mut needed = 0u32;
                        let mut count = buf.len() as u32;
                        let mut reasons = 0u32;
                        match RmGetList(
                            session,
                            &mut needed,
                            &mut count,
                            buf.as_mut_ptr(),
                            &mut reasons,
                        ) {
                            ERROR_SUCCESS => Reply::Done(count as usize),
                            ERROR_MORE_DATA => Reply::More(needed as usize),
                            _ => Reply::Failed,
                        }
                    },
                );
                answered = got.is_some();
                infos = got.unwrap_or_default();
            }
            RmEndSession(session);
        }
        complete &= answered;
        let mut out: Vec<Hold> = Vec::new();
        for info in &infos {
            let pid = info.Process.dwProcessId;
            if pid == me || out.iter().any(|h| h.pid == pid) {
                continue;
            }
            let app = wide_str(&info.strAppName);
            let exe = exe_of(pid);
            let exe_name = exe.as_deref().and_then(base_name);
            let mut names = vec![app.clone()];
            if let Some(n) = &exe_name {
                names.push(n.clone());
                if let Some(stem) = Path::new(n).file_stem() {
                    names.push(stem.to_string_lossy().into_owned());
                }
            }
            out.push(Hold {
                pid,
                uid: None,
                command: exe_name.unwrap_or(app),
                how: "open".to_string(),
                path: path.to_path_buf(),
                cmdline: String::new(),
                names,
            });
        }
        (out, complete)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
const SUPPORTED: bool = false;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn scan(_s: &mut Snapshot) {}

/// A process other than this one that has `dev`/`ino` open or as its
/// working directory, read from `/proc` now. The scan ignores its own
/// process: the deletion walk holds the descriptor it is about to unlink.
/// Another user's process that cannot be read is not a holder.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn holder_of(dev: u64, ino: u64) -> Option<Hold> {
    let me = std::process::id();
    let dir = std::fs::read_dir("/proc").ok()?;
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        let base = entry.path();
        let how = if same_file(&base.join("cwd"), dev, ino) {
            Some("cwd".to_string())
        } else {
            open_fd(&base.join("fd"), dev, ino)
        };
        let Some(how) = how else { continue };
        let command = std::fs::read_to_string(base.join("comm"))
            .map(|c| c.trim_end_matches('\n').to_string())
            .unwrap_or_default();
        return Some(Hold {
            pid,
            uid: None,
            command: if command.is_empty() {
                "unknown".to_string()
            } else {
                command
            },
            how,
            path: PathBuf::new(),
            cmdline: String::new(),
            names: Vec::new(),
        });
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn same_file(path: &Path, dev: u64, ino: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| m.dev() == dev && m.ino() == ino)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_fd(dir: &Path, dev: u64, ino: u64) -> Option<String> {
    let fds = std::fs::read_dir(dir).ok()?;
    for fd in fds.flatten() {
        if same_file(&fd.path(), dev, ino) {
            return Some(format!("fd {}", fd.file_name().to_string_lossy()));
        }
    }
    None
}

/// A process other than this one that has `name` in the directory `parent`
/// open or as its working directory. macOS has no `/proc`; this asks the
/// same libproc scan [`Snapshot`] uses and keeps a hold of this path only
/// (`cwd` or an open file), not a file inside a directory.
#[cfg(target_os = "macos")]
pub(crate) fn holder_at(parent: std::os::fd::RawFd, name: &std::ffi::CStr) -> Option<Hold> {
    use std::os::unix::ffi::OsStrExt;
    let dir = fd_path(parent)?;
    let path = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let snap = Snapshot::scan_under(std::slice::from_ref(&path), false);
    let want = resolve(&path);
    snap.under(&path)
        .into_iter()
        .find(|h| h.path == want && (h.how == "cwd" || h.how.starts_with("fd ")))
}

#[cfg(target_os = "macos")]
fn fd_path(fd: std::os::fd::RawFd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; 1024];
    // SAFETY: F_GETPATH writes a NUL-terminated path into `buf`.
    let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
    if rc == -1 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..end])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn process_list_errors_tell_empty_from_gone_and_unreadable() {
        assert_eq!(zero_list(Some(0)), ZeroList::Empty);
        assert_eq!(zero_list(Some(libc::ESRCH)), ZeroList::Gone);
        assert_eq!(zero_list(Some(libc::EPERM)), ZeroList::Unreadable);
        assert_eq!(zero_list(Some(libc::EACCES)), ZeroList::Unreadable);
        assert!(process_is_gone(Some(libc::ESRCH)));
        assert!(!process_is_gone(Some(libc::EPERM)));
    }

    /// 33(h): only a path the kernel marked deleted counts.
    #[test]
    fn a_deleted_mark_on_a_path_names_a_deleted_file() {
        assert!(is_deleted_link(b"/tmp/a.log (deleted)"));
        assert!(!is_deleted_link(b"/tmp/a.log"));
        assert!(!is_deleted_link(b"socket:[123] (deleted)"));
        assert!(!is_deleted_link(b""));
    }

    /// 33(h) and 35(b): a file this test deletes while it holds it open
    /// twice counts once, at its length, on its own device only. Linux
    /// reads /proc/self; macOS asks libproc about this process.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_deleted_file_held_open_here_is_counted() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("rtrash-open-deleted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("held.bin");
        std::fs::write(&file, vec![b'x'; 1 << 20]).unwrap();
        let held = std::fs::File::open(&file).unwrap();
        let again = std::fs::File::open(&file).unwrap();
        let dev = held.metadata().unwrap().dev();
        std::fs::remove_file(&file).unwrap();
        let devs = std::collections::HashSet::from([dev]);
        let got = held_here(&devs);
        assert!(got.files >= 1, "{got:?}");
        assert!(got.apparent >= 1 << 20, "{got:?}");
        // Two descriptors, one file: counted once.
        assert!(got.apparent < 2 << 20, "{got:?}");
        let other = std::collections::HashSet::from([dev.wrapping_add(1)]);
        assert_eq!(held_here(&other).files, 0);
        assert!(open_deleted(&devs).is_some_and(|all| all.apparent >= 1 << 20));
        drop((held, again));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The deleted files this process holds open on `devs`.
    #[cfg(target_os = "linux")]
    fn held_here(devs: &std::collections::HashSet<u64>) -> OpenDeleted {
        open_deleted_in(std::iter::once(PathBuf::from("/proc/self")), devs)
    }

    /// The deleted files this process holds open on `devs` (libproc).
    #[cfg(target_os = "macos")]
    fn held_here(devs: &std::collections::HashSet<u64>) -> OpenDeleted {
        let me = libc::c_int::try_from(std::process::id()).unwrap();
        open_deleted_of(vec![me], devs)
    }

    #[cfg(unix)]
    #[test]
    fn an_open_file_and_its_parents_are_held_but_a_sibling_is_not() {
        if !SUPPORTED {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rtrash-holders-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let file = dir.join("a/held");
        std::fs::write(&file, b"x").unwrap();
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exec 3<\"$1\"; exec sleep 30")
            .arg("sh")
            .arg(&file)
            .spawn()
            .unwrap();
        let mut found = false;
        for _ in 0..100 {
            let snap = Snapshot::take();
            if snap
                .under(&file)
                .iter()
                .any(|h| h.pid == child.id() && h.how.starts_with("fd "))
            {
                assert!(snap.holds(&dir.join("a")));
                assert!(snap.holds(&dir));
                assert!(!snap.holds(&dir.join("a-b")));
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found, "the child's descriptor was never seen");
    }

    #[test]
    fn a_snapshot_names_the_gap_that_an_empty_answer_hides() {
        let none = Snapshot::default();
        assert!(none.gap().unwrap().contains("on this platform"));
        let mut s = Snapshot {
            supported: true,
            ..Snapshot::default()
        };
        assert_eq!(s.gap(), None);
        s.unreadable = 1;
        assert_eq!(s.gap().unwrap(), "1 process could not be inspected");
        s.unreadable = 7;
        assert_eq!(s.gap().unwrap(), "7 processes could not be inspected");
    }

    #[test]
    fn unchecked_paths_are_counted_by_the_caller_not_the_snapshot() {
        let s = Snapshot {
            supported: true,
            ..Snapshot::default()
        };
        assert_eq!(s.gap_of(0), None);
        assert_eq!(s.gap_of(1).unwrap(), "1 path could not be checked in full");
        // One path's failure leaves no mark behind for the next one.
        assert_eq!(s.gap(), None);
        let mut blind = Snapshot {
            supported: true,
            ..Snapshot::default()
        };
        blind.unreadable = 2;
        assert_eq!(
            blind.gap_of(3).unwrap(),
            "2 processes could not be inspected, 3 paths could not be checked in full"
        );
    }

    /// A process folder this user may not enter counts as unreadable, and
    /// one it may read does not. Root passes every mode, so it has no
    /// folder to be refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_folder_the_user_may_not_read_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rtrash-proc-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shut = dir.join("4000001");
        std::fs::create_dir_all(shut.join("fd")).unwrap();
        std::fs::create_dir_all(dir.join("4000002/fd")).unwrap();
        std::fs::set_permissions(shut.join("fd"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut s = Snapshot {
            supported: true,
            ..Snapshot::default()
        };
        scan_in(&mut s, &dir);
        std::fs::set_permissions(shut.join("fd"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(s.unreadable, 1);
    }

    /// A refused fd directory counts only while the process is live.
    /// `Z`, `X` and `x` do not; `S`, `R` and `D` do. The refusal is mode
    /// 000, which is `PermissionDenied` for this user and not for root.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exited_process_with_a_refused_fd_directory_is_not_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rtrash-proc-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // pid, stat state, whether the refused directory counts.
        let cases = [
            (4_100_001, "Z", false),
            (4_100_002, "X", false),
            (4_100_003, "x", false),
            (4_100_004, "S", true),
            (4_100_005, "R", true),
            (4_100_006, "D", true),
        ];
        let mut fds = Vec::new();
        for (pid, state, _) in cases {
            let base = dir.join(state).join(pid.to_string());
            let fd = base.join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            std::fs::write(base.join("stat"), format!("1 (cmd) {state} 0\n")).unwrap();
            std::fs::set_permissions(&fd, std::fs::Permissions::from_mode(0o000)).unwrap();
            fds.push(fd);
        }
        let mut got = Vec::new();
        for (pid, state, counts) in cases {
            let mut s = Snapshot {
                supported: true,
                ..Snapshot::default()
            };
            scan_in(&mut s, &dir.join(state));
            got.push((pid, state, counts, s.unreadable));
        }
        for fd in &fds {
            let _ = std::fs::set_permissions(fd, std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&dir);
        for (pid, state, counts, unread) in got {
            assert_eq!(unread, usize::from(counts), "pid {pid} state {state}");
        }
    }

    /// The state letter is read after the last `)`, so a command name with
    /// spaces and parentheses does not move it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_state_of_an_exited_process_is_read_after_the_command_name() {
        assert!(exited_state("12 (rtrash) Z 1 12 12 0 -1 4210700 1"));
        assert!(exited_state("12 (a) b) Z 1 12"));
        assert!(exited_state("12 (x) X 1"));
        assert!(!exited_state("12 (rtrash) S 1 12 12 0 -1"));
        assert!(!exited_state("12 (Z) R 1 12"));
        assert!(!exited_state("12 (Z (Z) S 1"));
        assert!(!exited_state(""));
        assert!(!exited_state("12 (rtrash)"));
    }

    /// A child that has exited and is not yet waited for is a zombie in
    /// `/proc`: `has_exited` says so, and says no for a live process.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_has_exited_and_a_live_process_has_not() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let base = PathBuf::from(format!("/proc/{}", child.id()));
        // The child ends within moments; five seconds only guards a hang.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !has_exited(&base) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(has_exited(&base), "no zombie at {}", base.display());
        assert!(!has_exited(Path::new("/proc/self")));
        child.wait().unwrap();
        assert!(!has_exited(&base), "the reaped child still has a folder");
    }

    fn item(path: &str, kind: listing::Kind) -> listing::Item {
        listing::Item {
            path: PathBuf::from(path),
            kind,
        }
    }

    #[test]
    fn a_list_that_keeps_outgrowing_its_buffer_gives_no_blank_entries() {
        let mut asks = 0;
        let got = fill_list(
            || 0u32,
            |_| {
                asks += 1;
                Reply::More(3)
            },
        );
        assert_eq!(got, None);
        assert_eq!(asks, 4);
    }

    #[test]
    fn a_list_that_fits_after_one_growth_is_cut_to_what_was_filled() {
        let mut sizes = Vec::new();
        let got = fill_list(
            || 0u32,
            |buf| {
                sizes.push(buf.len());
                if buf.is_empty() {
                    return Reply::More(2);
                }
                buf[0] = 7;
                buf[1] = 8;
                Reply::Done(2)
            },
        );
        assert_eq!(got, Some(vec![7, 8]));
        assert_eq!(sizes, [0, 6]);
        assert_eq!(fill_list(|| 0u32, |_| Reply::Done(0)), Some(vec![]));
        assert_eq!(fill_list(|| 0u32, |_| Reply::Failed), None);
    }

    #[test]
    fn a_walk_lists_the_files_at_every_depth() {
        let dir = std::env::temp_dir().join(format!("rtrash-walk-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("top"), b"x").unwrap();
        std::fs::write(dir.join("a/b/deep"), b"x").unwrap();
        let (mut files, whole) = listing::files(&dir);
        let one = listing::files(&dir.join("top"));
        let none = listing::files(&dir.join("absent"));
        let _ = std::fs::remove_dir_all(&dir);
        files.sort();
        assert_eq!(files, [dir.join("a/b/deep"), dir.join("top")]);
        assert!(whole);
        assert_eq!(one, (vec![dir.join("top")], true));
        assert_eq!(none, (Vec::new(), true));
    }

    #[test]
    fn a_walk_that_stops_at_the_file_limit_says_so() {
        let many = |_: &Path| -> std::io::Result<listing::Items> {
            Ok(Box::new(
                (0..listing::MAX_FILES + 5).map(|i| item(&format!("/w/f{i}"), listing::Kind::File)),
            ))
        };
        let (files, whole) = listing::walk(Path::new("/w"), &many);
        assert_eq!(files.len(), listing::MAX_FILES);
        assert!(!whole);
    }

    #[test]
    fn a_walk_of_exactly_the_file_limit_is_whole() {
        let exact = |_: &Path| -> std::io::Result<listing::Items> {
            Ok(Box::new(
                (0..listing::MAX_FILES).map(|i| item(&format!("/w/f{i}"), listing::Kind::File)),
            ))
        };
        let (files, whole) = listing::walk(Path::new("/w"), &exact);
        assert_eq!(files.len(), listing::MAX_FILES);
        assert!(whole);
    }

    #[test]
    fn a_folder_that_cannot_be_read_leaves_the_walk_incomplete() {
        let read = |d: &Path| -> std::io::Result<listing::Items> {
            if d == Path::new("/w") {
                Ok(Box::new(
                    [
                        item("/w/shut", listing::Kind::Dir),
                        item("/w/a", listing::Kind::File),
                    ]
                    .into_iter(),
                ))
            } else {
                Err(std::io::ErrorKind::PermissionDenied.into())
            }
        };
        let (files, whole) = listing::walk(Path::new("/w"), &read);
        assert_eq!(files, [PathBuf::from("/w/a")]);
        assert!(!whole);
    }

    #[test]
    fn an_entry_whose_type_cannot_be_read_leaves_the_walk_incomplete() {
        let read = |_: &Path| -> std::io::Result<listing::Items> {
            Ok(Box::new(
                [
                    item("/w/odd", listing::Kind::Unknown),
                    item("/w/a", listing::Kind::File),
                    item("/w/pipe", listing::Kind::Other),
                ]
                .into_iter(),
            ))
        };
        let (files, whole) = listing::walk(Path::new("/w"), &read);
        assert_eq!(files, [PathBuf::from("/w/a")]);
        assert!(!whole);
    }

    #[test]
    fn an_error_in_a_folder_listing_leaves_the_walk_incomplete() {
        let dir = std::env::temp_dir().join(format!("rtrash-walk-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("one"), b"x").unwrap();
        std::fs::write(dir.join("two"), b"x").unwrap();
        // The listing fails after its entries, as a read of the folder can.
        let read = |d: &Path| -> std::io::Result<listing::Items> {
            let broken = std::fs::read_dir(d)?
                .chain(std::iter::once(Err(std::io::Error::other("read failed"))));
            Ok(listing::typed(d, broken))
        };
        let (mut files, whole) = listing::walk(&dir, &read);
        let clean = listing::files(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        files.sort();
        assert_eq!(files, [dir.join("one"), dir.join("two")]);
        assert!(!whole);
        assert!(clean.1);
    }

    #[test]
    fn this_process_is_alive_and_pid_zero_is_not() {
        assert!(alive(std::process::id()));
        assert!(!alive(0));
        // Larger than any pid the kernel will hand out.
        assert!(!alive(i32::MAX as u32));
    }

    #[test]
    fn a_hold_matches_its_command_or_one_of_its_names() {
        let hold = Hold {
            pid: 1,
            uid: None,
            command: "vim".into(),
            how: "fd 1".into(),
            path: PathBuf::from("note"),
            cmdline: String::new(),
            names: vec!["vi".into()],
        };
        assert!(hold.is("vim"));
        assert!(hold.is("vi"));
        assert!(!hold.is("emacs"));
    }
}
