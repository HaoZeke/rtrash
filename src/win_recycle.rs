//! Windows system Recycle Bin backend.
//!
//! This is **not** FreeDesktop. Put/list/restore/empty use the OS Recycle Bin
//! (shell APIs via the `trash` crate on Windows). Host-free pure helpers for
//! `$I` metadata parsing are always compiled so Linux CI can unit-test them.

use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::io;

#[cfg(windows)]
use crate::platform;
#[cfg(windows)]
use crate::util;

/// Metadata from a Vista+ `$I…` Recycle Bin index file (on-disk companion to `$R…`).
///
/// Format (version 2, Windows 10+):
/// - `0x00` u64 version (=2)
/// - `0x08` u64 file size
/// - `0x10` u64 FILETIME (100ns since 1601-01-01 UTC)
/// - `0x18` u32 path byte length (UTF-16LE bytes including NUL)
/// - `0x1C` UTF-16LE path
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleIMeta {
    pub version: u64,
    pub size: u64,
    pub delete_filetime: u64,
    pub original: PathBuf,
}

/// FILETIME units between 1601-01-01 and 1970-01-01 UTC.
pub const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
/// 100-nanosecond intervals per second.
pub const HUNDRED_NS_PER_SEC: u64 = 10_000_000;

/// Convert Windows FILETIME to unix epoch seconds (saturating).
pub fn filetime_to_unix_epoch(ft: u64) -> i64 {
    if ft < FILETIME_UNIX_EPOCH {
        return 0;
    }
    ((ft - FILETIME_UNIX_EPOCH) / HUNDRED_NS_PER_SEC) as i64
}

/// Parse a Vista+ `$I` index buffer. Returns `None` if the header is too short
/// or the UTF-16 path is malformed.
pub fn parse_recycle_i(bytes: &[u8]) -> Option<RecycleIMeta> {
    if bytes.len() < 0x18 {
        return None;
    }
    let version = u64::from_le_bytes(bytes[0x00..0x08].try_into().ok()?);
    let size = u64::from_le_bytes(bytes[0x08..0x10].try_into().ok()?);
    let delete_filetime = u64::from_le_bytes(bytes[0x10..0x18].try_into().ok()?);

    let original = if version >= 2 {
        // Version 2: a u32 count of UTF-16 units (the trailing NUL
        // included) at 0x18, then the path at 0x1C. The count is in
        // characters, not bytes.
        if bytes.len() < 0x1C + 2 {
            return None;
        }
        let units = u32::from_le_bytes(bytes[0x18..0x1C].try_into().ok()?) as usize;
        let end = 0x1C_usize
            .saturating_add(units.saturating_mul(2))
            .min(bytes.len());
        decode_utf16le_path(&bytes[0x1C..end])?
    } else {
        // Version 1: fixed 260 wchar (520 byte) buffer at 0x18.
        if bytes.len() < 0x18 + 2 {
            return None;
        }
        let end = (0x18 + 520).min(bytes.len());
        decode_utf16le_path(&bytes[0x18..end])?
    };

    Some(RecycleIMeta {
        version,
        size,
        delete_filetime,
        original,
    })
}

fn decode_utf16le_path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.len() < 2 {
        return None;
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    // The path ends at the first NUL; what follows is padding.
    if let Some(n) = units.iter().position(|&u| u == 0) {
        units.truncate(n);
    }
    plain_units(&mut units);
    if units.is_empty() {
        return None;
    }
    // NTFS names are UTF-16 units, not checked text, so a name may hold
    // an unpaired surrogate. Windows keeps it exact; elsewhere such a
    // path has no form and is skipped.
    if !is_plausible_original(&String::from_utf16_lossy(&units)) {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_wide(&units)))
    }
    #[cfg(not(windows))]
    {
        String::from_utf16(&units).ok().map(PathBuf::from)
    }
}

/// A record's path without a verbatim prefix, as
/// [`crate::util::verbatim_to_plain`] reads it, on the UTF-16 units so a
/// name that is not valid text keeps every unit, on any host.
fn plain_units(units: &mut Vec<u16>) {
    let starts = |p: &str| {
        units.len() >= p.len()
            && units
                .iter()
                .copied()
                .zip(p.encode_utf16())
                .all(|(a, b)| a == b)
    };
    let unc = starts(r"\\?\UNC\");
    let drive = starts(r"\\?\")
        && units
            .get(4)
            .is_some_and(|&c| u8::try_from(c).is_ok_and(|b| b.is_ascii_alphabetic()))
        && units.get(5) == Some(&u16::from(b':'));
    if unc {
        // `\\?\UNC\srv` keeps its first two units: `\\srv`.
        units.drain(2..8);
    } else if drive {
        units.drain(..4);
    }
}

/// An original path from a `$I` record looks right: absolute (`C:\\` or
/// `\\\\server\\share`) and free of control characters.
fn is_plausible_original(s: &str) -> bool {
    let b = s.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    (drive || s.starts_with(r"\\")) && !s.chars().any(char::is_control)
}

/// Build a minimal version-2 `$I` buffer for tests (round-trip with [`parse_recycle_i`]).
pub fn encode_recycle_i_v2(original: &Path, size: u64, delete_filetime: u64) -> Vec<u8> {
    let path_utf16: Vec<u16> = original
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let units = path_utf16.len() as u32;
    let mut out = Vec::with_capacity(0x1C + path_utf16.len() * 2);
    out.extend_from_slice(&2u64.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&delete_filetime.to_le_bytes());
    out.extend_from_slice(&units.to_le_bytes());
    for u in path_utf16 {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// The `$I` index file beside the `$R` payload at `payload`: same
/// folder, same name after the first two characters. `None` when the
/// name does not start with `$R`.
pub fn index_file_for(payload: &Path) -> Option<PathBuf> {
    let name = payload.file_name()?.to_str()?;
    let rest = name.strip_prefix("$R")?;
    Some(payload.with_file_name(format!("$I{rest}")))
}

/// Move a Recycle Bin payload back to `dest`, its original path, and
/// drop the `$I` record beside it. The shell's restore names the result
/// after the display name, which loses a known extension, so rtrash moves
/// the payload itself. Another volume gets a copy, then the payload goes.
/// Any other failed move is the error: a payload another process holds
/// open would copy and then fail to go, leaving it both restored and in
/// the bin.
pub fn restore_payload(payload: &Path, dest: &Path) -> std::io::Result<()> {
    crate::allow_roots::check(dest)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    move_payload(payload, dest)?;
    remove_index(payload)
}

fn move_payload(payload: &Path, dest: &Path) -> std::io::Result<()> {
    match std::fs::rename(payload, dest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            // scratch: a move; the copy is whole first.
            copy_tree(payload, dest)?;
            let meta = std::fs::symlink_metadata(payload)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(payload)?;
            } else {
                std::fs::remove_file(payload)?;
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

fn remove_index(payload: &Path) -> std::io::Result<()> {
    if let Some(index) = index_file_for(payload) {
        match std::fs::remove_file(&index) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Copy a file or directory tree for a restore to another volume. A link
/// arrives as a link to the same target ([`copy_link`]), never as a copy
/// of what it names (34(i)): a junction copied through would duplicate
/// its target or fail half way. A link of a kind rtrash cannot make again
/// stops the copy before it starts ([`remakeable_links`]), and a copy
/// that fails part way leaves nothing behind at `dst`. A list of the
/// pairs still to copy stands in for recursion, so a deep folder cannot
/// overflow the 1 MiB main-thread stack Windows gives.
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    remakeable_links(src)?;
    let was_there = crate::util::is_there(dst);
    let copied = copy_tree_pairs(src, dst);
    if copied.is_err() && !was_there {
        // remove_dir_all removes a link without entering it.
        let _ = std::fs::remove_dir_all(dst).or_else(|_| std::fs::remove_file(dst));
    }
    copied
}

/// The walk of [`copy_tree`]: each folder made, each file copied and
/// each link made again.
fn copy_tree_pairs(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut todo = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((src, dst)) = todo.pop() {
        let meta = std::fs::symlink_metadata(&src)?;
        if meta.is_symlink() {
            copy_link(&src, &dst)?;
        } else if meta.is_dir() {
            std::fs::create_dir(&dst)?;
            for e in std::fs::read_dir(&src)? {
                let e = e?;
                todo.push((e.path(), dst.join(e.file_name())));
            }
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Every link in the tree at `src` is one [`copy_link`] can make again;
/// else the error names the first other one. Links are not entered.
fn remakeable_links(src: &Path) -> std::io::Result<()> {
    let mut todo = vec![src.to_path_buf()];
    while let Some(p) = todo.pop() {
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.is_symlink() {
            if !can_remake_link(&p) {
                return Err(std::io::Error::other(format!(
                    "'{}' is a link of a kind rtrash cannot make on another volume \
                     (only junctions and symbolic links); restore it by hand",
                    crate::util::err_path(&p)
                )));
            }
        } else if meta.is_dir() {
            for e in std::fs::read_dir(&p)? {
                todo.push(e?.path());
            }
        }
    }
    Ok(())
}

/// Unix (the WSL view of the bin): every link is a symlink.
#[cfg(unix)]
fn can_remake_link(_link: &Path) -> bool {
    true
}

/// Unix: `dst` as a symlink to what `src` names.
#[cfg(unix)]
fn copy_link(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)
}

/// Windows: a junction to a folder, or a symbolic link. A volume mount
/// point (a junction to `\\?\Volume{..}`) names a volume, not a folder;
/// it and every other link kind are refused.
#[cfg(windows)]
fn can_remake_link(link: &Path) -> bool {
    !matches!(link_kind(link), LinkKind::Other)
}

/// Windows: `dst` as a link of the kind of `src` to the same target. A
/// junction needs no rights; a symbolic link needs the right to make one
/// (Developer Mode or an administrator), and its error says so.
#[cfg(windows)]
fn copy_link(src: &Path, dst: &Path) -> std::io::Result<()> {
    let target = std::fs::read_link(src)?;
    match link_kind(src) {
        LinkKind::Junction => make_junction(dst, &target),
        LinkKind::SymlinkDir => std::os::windows::fs::symlink_dir(&target, dst),
        LinkKind::SymlinkFile => std::os::windows::fs::symlink_file(&target, dst),
        LinkKind::Other => Err(std::io::Error::other(format!(
            "'{}' is a link of a kind rtrash cannot make on another volume",
            crate::util::err_path(src)
        ))),
    }
}

/// The kinds of link [`copy_link`] tells apart.
#[cfg(windows)]
enum LinkKind {
    Junction,
    SymlinkDir,
    SymlinkFile,
    Other,
}

// winnt.h: a junction or volume mount point, and a symbolic link.
#[cfg(windows)]
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
#[cfg(windows)]
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// What kind of link `link` is, by its reparse tag: the tag decides which
/// link to make again, while std's `is_symlink` (the name-surrogate bit,
/// as du_fs::fileid::is_link) decides that it is a link.
#[cfg(windows)]
fn link_kind(link: &Path) -> LinkKind {
    use std::os::windows::fs::FileTypeExt;
    let Ok(meta) = std::fs::symlink_metadata(link) else {
        return LinkKind::Other;
    };
    match reparse_tag(link) {
        Some(IO_REPARSE_TAG_MOUNT_POINT) => match std::fs::read_link(link) {
            Ok(t) if !names_a_volume(&t) => LinkKind::Junction,
            _ => LinkKind::Other,
        },
        Some(IO_REPARSE_TAG_SYMLINK) if meta.file_type().is_symlink_dir() => LinkKind::SymlinkDir,
        Some(IO_REPARSE_TAG_SYMLINK) => LinkKind::SymlinkFile,
        _ => LinkKind::Other,
    }
}

/// Whether a junction target is a volume (`\\?\Volume{..}\`), as a volume
/// mount point names one.
#[cfg(windows)]
fn names_a_volume(target: &Path) -> bool {
    let t = target.to_string_lossy().to_ascii_lowercase();
    t.starts_with(r"\\?\volume{") || t.starts_with(r"\??\volume{")
}

/// The reparse tag of `p`, which is a reparse point.
#[cfg(windows)]
fn reparse_tag(p: &Path) -> Option<u32> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_TAG_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<FILE_ATTRIBUTE_TAG_INFO>::uninit();
    // SAFETY: the buffer holds exactly one FILE_ATTRIBUTE_TAG_INFO.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle() as _,
            FileAttributeTagInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so it filled `info`.
    Some(unsafe { info.assume_init() }.ReparseTag)
}

/// The REPARSE_DATA_BUFFER of a junction to the folder `target`: the
/// tag, the data length, then the `\??\` name the system follows and the
/// plain name it prints, each NUL-terminated.
#[cfg(windows)]
fn junction_data(target: &Path) -> std::io::Result<Vec<u8>> {
    // read_link gives `\\?\C:\..`; a raw `\??\C:\..` comes back plain too.
    let raw = target.to_string_lossy();
    let plain = match raw.strip_prefix(r"\??\") {
        Some(rest) => PathBuf::from(rest),
        None => crate::util::plain_path(target),
    };
    let mut nt = std::ffi::OsString::from(r"\??\");
    nt.push(plain.as_os_str());
    let sub = crate::util::win_text(&nt);
    let print = crate::util::win_text(plain.as_os_str());
    let sub_len = (sub.len() - 1) * 2;
    let print_len = (print.len() - 1) * 2;
    let names = (sub.len() + print.len()) * 2;
    let too_long = || std::io::Error::other("the junction target is too long");
    let data_len = u16::try_from(8 + names).map_err(|_| too_long())?;
    let mut buf = Vec::with_capacity(8 + usize::from(data_len));
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    for v in [0, sub_len, sub_len + 2, print_len] {
        buf.extend_from_slice(&(v as u16).to_le_bytes());
    }
    for u in sub.iter().chain(&print) {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    Ok(buf)
}

/// A junction at `link` (which must not exist) to the folder `target`,
/// as `mklink /J` makes one: an empty folder that gets the reparse data.
#[cfg(windows)]
fn make_junction(link: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
    let data = junction_data(target)?;
    std::fs::create_dir(link)?;
    let set = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .and_then(|f| crate::du_dupes::fsctl(&f, FSCTL_SET_REPARSE_POINT, &data, &mut []));
    if set.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    set
}

/// A Recycle Bin item a scan listed, checked again just before rtrash
/// acts on it (round 246). Its `$R` payload must still be there, and its
/// `$I` record must still give the deletion time `deleted` and an original
/// path that `same_original` accepts. Gone when either file is gone;
/// Changed when the record reads otherwise, so another item took the
/// payload's name. rm, restore and empty on Windows, and the WSL view of
/// the bin, check each item here.
pub fn recheck_bin_item(
    payload: &Path,
    deleted: i64,
    same_original: impl Fn(&Path) -> bool,
) -> Result<(), crate::util::Stale> {
    use crate::util::Stale;
    if crate::util::is_gone(payload) {
        return Err(Stale::Gone);
    }
    recheck_bin_record(payload, deleted, same_original)
}

fn recheck_bin_record(
    payload: &Path,
    deleted: i64,
    same_original: impl Fn(&Path) -> bool,
) -> Result<(), crate::util::Stale> {
    use crate::util::Stale;
    let Some(index) = index_file_for(payload) else {
        return Err(Stale::Changed);
    };
    if crate::util::is_gone(&index) {
        return Err(Stale::Gone);
    }
    match read_bin_index(&index) {
        IndexRead::Record(meta)
            if filetime_to_unix_epoch(meta.delete_filetime) == deleted
                && same_original(&meta.original) =>
        {
            Ok(())
        }
        _ => Err(Stale::Changed),
    }
}

/// [`recheck_bin_item`] for an item that [`list_items_in`] built: the
/// record must give the parent and name it gave then.
#[cfg(windows)]
pub(crate) fn recheck_item(it: &trash::TrashItem) -> Result<(), crate::util::Stale> {
    recheck_bin_item(Path::new(&it.id), it.time_deleted, |o| {
        o.file_name().unwrap_or_default() == std::ffi::OsStr::new(&it.name)
            && o.parent().unwrap_or(Path::new("")) == it.original_parent.as_path()
    })
}

#[cfg(windows)]
fn recheck_item_record(it: &trash::TrashItem) -> Result<(), crate::util::Stale> {
    recheck_bin_record(Path::new(&it.id), it.time_deleted, |o| {
        o.file_name().unwrap_or_default() == std::ffi::OsStr::new(&it.name)
            && o.parent().unwrap_or(Path::new("")) == it.original_parent.as_path()
    })
}

/// One Recycle Bin item read from its `$I` record, paired with its `$R`
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinRecord {
    /// The `$R` payload.
    pub payload: PathBuf,
    /// The original path, as the record holds it.
    pub original: PathBuf,
    /// Deletion time, Unix seconds.
    pub deleted: i64,
    /// The size the record gives, in bytes.
    pub size: u64,
}

/// Every item in one user's Recycle Bin folder (`X:\$Recycle.Bin\SID`):
/// each `$I` record that parses and still has its `$R` payload, oldest
/// first. Names stay exact, so one odd name cannot hide the rest. A
/// missing or unreadable folder gives none.
pub fn scan_bin_dir(dir: &Path) -> Vec<BinRecord> {
    scan_bin_dir_counted(dir).records
}

/// What [`scan_bin_dir_counted`] reads from one Recycle Bin folder.
#[derive(Debug, Default)]
pub struct BinScan {
    /// The items list, rm and restore can show, oldest first.
    pub records: Vec<BinRecord>,
    /// The entries left out, one for each problem `status --check` finds:
    /// a `$I` that is not a record file (a folder or a link), one that
    /// cannot be read or stat'd, is too large or cannot be parsed, one
    /// whose `$R` payload is gone or cannot be reached, and a `$R` with
    /// no `$I`. Other names (`desktop.ini`) are the shell's and do not count.
    pub skipped: u64,
}

/// [`scan_bin_dir`], counting what it leaves out, so `list` can point at
/// `status --check`, which names each one.
pub fn scan_bin_dir_counted(dir: &Path) -> BinScan {
    let mut scan = BinScan::default();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return scan;
    };
    let out = &mut scan.records;
    let mut payloads = Vec::new();
    for e in rd.flatten() {
        let kept = crate::util::str_from_os(e.file_name());
        if let Some(rest) = kept.strip_prefix("$R") {
            payloads.push(rest.to_string());
            continue;
        }
        let Some(rest) = kept.strip_prefix("$I") else {
            continue;
        };
        // What the check reports is left out here too.
        let IndexRead::Record(meta) = read_bin_index(&e.path()) else {
            scan.skipped += 1;
            continue;
        };
        let payload = dir.join(crate::util::os_from_str(&format!("$R{rest}")));
        if !matches!(crate::util::look(&payload), crate::util::Look::There(_)) {
            scan.skipped += 1;
            continue;
        }
        out.push(BinRecord {
            payload,
            original: meta.original,
            deleted: filetime_to_unix_epoch(meta.delete_filetime),
            size: meta.size,
        });
    }
    let index = |rest: &str| dir.join(crate::util::os_from_str(&format!("$I{rest}")));
    let orphans = payloads
        .iter()
        .filter(|rest| crate::util::is_gone(&index(rest)))
        .count();
    scan.skipped += orphans as u64;
    scan.records.sort_by(|a, b| {
        a.deleted
            .cmp(&b.deleted)
            .then_with(|| a.payload.cmp(&b.payload))
    });
    scan
}

/// The stderr line `list` prints after its rows when `skipped` Recycle
/// Bin entries could not be listed; None when there are none. stdout is
/// left as it was, so scripts reading the rows see no change.
pub fn unlisted_hint(prog: &str, skipped: u64) -> Option<String> {
    crate::util::unlisted_hint(prog, skipped, "Recycle Bin entry", "Recycle Bin entries")
}

/// The largest `$I` record: a version 2 header and a path of 32767
/// UTF-16 units with its NUL. A bigger file is not a record.
pub const I_RECORD_CAP: u64 = 0x1C + 2 * 32_768;

/// What one `$I` name in a Recycle Bin folder holds, read the one way
/// both `status --check` and [`scan_bin_dir_counted`] read it.
#[derive(Debug, PartialEq, Eq)]
pub enum IndexRead {
    /// A record file that parses.
    Record(RecycleIMeta),
    /// Not a record file: a folder, a link or a junction, which Windows
    /// reports as a link and the check as `stray:`. It is not followed.
    /// A stat that fails is [`IndexRead::Unread`], not this.
    NotAFile,
    /// A record file that is larger than [`I_RECORD_CAP`] or cannot be
    /// parsed, and why (`bad record:`). A file that cannot be read is
    /// [`IndexRead::Unread`]: it is not a record `--fix` removes.
    Bad(String),
    /// The file could not be read. It stays, so a filter or a permission
    /// failure is not taken for a corrupt record.
    Unread(String),
}

/// Read the `$I` name `record` as [`IndexRead`] says. Only a regular
/// file, the link itself not followed, is opened, and at most
/// [`I_RECORD_CAP`] bytes of it are read.
pub fn read_bin_index(record: &Path) -> IndexRead {
    match crate::util::look(record) {
        crate::util::Look::There(meta) if meta.file_type().is_file() => {}
        crate::util::Look::There(_) => return IndexRead::NotAFile,
        // A missing name and a stat that failed (permission, I/O) are
        // both unreadable. A folder or a link is the only stray.
        crate::util::Look::Gone => {
            return IndexRead::Unread("cannot be read (not found)".to_string());
        }
        crate::util::Look::Unreachable(e) => {
            return IndexRead::Unread(format!("cannot be read ({e})"));
        }
    }
    let body = match read_index(record) {
        IndexLoad::Bytes(b) => b,
        IndexLoad::Unread(why) => return IndexRead::Unread(why),
        IndexLoad::TooBig => return IndexRead::Bad("larger than any $I record".to_string()),
    };
    match parse_recycle_i(&body) {
        Some(meta) => IndexRead::Record(meta),
        None => IndexRead::Bad("cannot be parsed as a $I record".to_string()),
    }
}

/// One finding of `status --check` in a Recycle Bin folder.
#[derive(Debug, PartialEq, Eq)]
pub enum BinProblem {
    /// A `$I` record whose `$R` payload is gone; the original path it names.
    Dangling { record: PathBuf, origin: PathBuf },
    /// A `$I` record that was read and cannot be parsed, or is too big, and why.
    BadRecord { record: PathBuf, why: String },
    /// A `$I` file that cannot be read. `--fix` leaves it.
    Unread { record: PathBuf, why: String },
    /// A `$I` record whose `$R` cannot be reached. `--fix` leaves it.
    /// The line uses the same `unreadable: ... (kept)` shape as [`Self::Unread`].
    Unreached { record: PathBuf, why: String },
    /// A `$R` payload with no `$I` record.
    Orphan { payload: PathBuf },
    /// A `$I` name that is a folder or a link, not a record file.
    Stray { path: PathBuf },
}

impl BinProblem {
    /// The record `--fix` removes, when it removes one.
    pub fn fix_target(&self) -> Option<&Path> {
        match self {
            BinProblem::Dangling { record, .. } | BinProblem::BadRecord { record, .. } => {
                Some(record.as_path())
            }
            _ => None,
        }
    }

    /// The report line, the same with and without `--fix`; the prefixes
    /// are those of the FreeDesktop check.
    pub fn line(&self) -> String {
        let t = crate::util::term_path::<std::path::PathBuf>;
        match self {
            BinProblem::Dangling { record, .. } => {
                format!("dangling: {} (the payload is gone)", t(record))
            }
            BinProblem::BadRecord { record, why } => format!("bad record: {}: {why}", t(record)),
            BinProblem::Unread { record, why } => {
                format!("unreadable: {} (kept; {why})", t(record))
            }
            BinProblem::Unreached { record, why } => format!(
                "unreadable: {} (kept; the payload cannot be reached ({why}))",
                t(record)
            ),
            BinProblem::Orphan { payload } => format!(
                "orphan: {} (kept; with no record, list and rm do not show it)",
                t(payload)
            ),
            BinProblem::Stray { path } => {
                format!("stray: {} (kept; not a record file)", t(path))
            }
        }
    }
}

/// What [`read_index`] got from a `$I` file.
enum IndexLoad {
    Bytes(Vec<u8>),
    /// The open or the read failed. Not a parse failure.
    Unread(String),
    TooBig,
}

/// Read a `$I` record, refusing one larger than [`I_RECORD_CAP`].
/// A symlink is not a record: the open does not follow it. A data
/// reparse point is read through its filter, by [`open_regular_nofollow`].
fn read_index(path: &Path) -> IndexLoad {
    use std::io::Read;
    let unread = |e: std::io::Error| IndexLoad::Unread(format!("cannot be read ({e})"));
    let mut body = Vec::new();
    let mut file = match crate::util::open_regular_nofollow(path) {
        Ok(f) => f,
        Err(e) => return unread(e),
    };
    if let Err(e) = file.by_ref().take(I_RECORD_CAP + 1).read_to_end(&mut body) {
        return unread(e);
    }
    if body.len() as u64 > I_RECORD_CAP {
        return IndexLoad::TooBig;
    }
    IndexLoad::Bytes(body)
}

/// The problems in one user's Recycle Bin folder (`X:\$Recycle.Bin\SID`):
/// the `$I` records in name order, then the `$R` payloads with no record.
/// Each `$I` is read through [`read_bin_index`], as [`scan_bin_dir`]
/// reads it, and a `$R` that is gone or cannot be reached is reported
/// here, so the scan skips exactly what this reports.
/// Other names (`desktop.ini`) are the shell's and are not looked at.
pub fn check_bin_dir(dir: &Path) -> Vec<BinProblem> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| crate::util::str_from_os(e.file_name()))
        .collect();
    names.sort();
    let at = |name: &str| dir.join(crate::util::os_from_str(name));
    let mut out = Vec::new();
    for name in &names {
        let Some(rest) = name.strip_prefix("$I") else {
            continue;
        };
        let record = at(name);
        let meta = match read_bin_index(&record) {
            IndexRead::Record(meta) => meta,
            IndexRead::NotAFile => {
                out.push(BinProblem::Stray { path: record });
                continue;
            }
            IndexRead::Bad(why) => {
                out.push(BinProblem::BadRecord { record, why });
                continue;
            }
            IndexRead::Unread(why) => {
                out.push(BinProblem::Unread { record, why });
                continue;
            }
        };
        // Gone is dangling. Unreachable is its own kept line, so `--fix`
        // does not remove the `$I` (`is_gone` stays false there).
        match crate::util::look(&at(&format!("$R{rest}"))) {
            crate::util::Look::There(_) => {}
            crate::util::Look::Gone => {
                out.push(BinProblem::Dangling {
                    record,
                    origin: meta.original,
                });
            }
            crate::util::Look::Unreachable(e) => {
                out.push(BinProblem::Unreached {
                    record,
                    why: e.to_string(),
                });
            }
        }
    }
    for name in &names {
        let Some(rest) = name.strip_prefix("$R") else {
            continue;
        };
        // An unreachable `$I` is not "no record": the `$R` stays unreported.
        if crate::util::is_gone(&at(&format!("$I{rest}"))) {
            out.push(BinProblem::Orphan { payload: at(name) });
        }
    }
    out
}

/// `status --check`, and `--fix` with or without `-n`, over the Recycle
/// Bin folders `dirs`, as [`crate::trash_check`] does for FreeDesktop
/// trashes. `--fix` removes dangling and bad `$I` records only. A record
/// that cannot be read is reported and kept. Removals go through
/// [`crate::permanent_guard::remove`]: `RTRASH_NO_PERMANENT` refuses it,
/// `RTRASH_MAX_PERMANENT` caps it before the first removal, and with
/// `RTRASH_ALLOW_ROOTS` set a dangling record must name a path under a
/// root while a bad record, whose origin is unknown, refuses the run.
/// A payload a bad record named stays, as an orphan. Exit 0 when nothing
/// is found or every removal went through; 1 when a check or a preview
/// finds problems, or a removal failed; 2 when a guard refuses the fix.
/// With the code come the folders of `dirs` a record was removed from,
/// for the `fix` history line; a check, a dry run or a refused fix
/// gives none.
pub fn check_bins(prog: &str, dirs: &[PathBuf], fix: bool, dry_run: bool) -> (i32, Vec<PathBuf>) {
    let found: Vec<BinProblem> = dirs
        .iter()
        .map(PathBuf::as_path)
        .flat_map(check_bin_dir)
        .collect();
    let fixable = found.iter().filter(|p| p.fix_target().is_some()).count() as u64;
    let total = found.len() as u64;
    let acting = fix && !dry_run;
    if acting && fixable > 0 {
        let scoped: Vec<(PathBuf, Option<PathBuf>)> = found
            .iter()
            .filter_map(|p| match p {
                BinProblem::Dangling { record, origin } => {
                    Some((record.clone(), Some(origin.clone())))
                }
                BinProblem::BadRecord { record, .. } => Some((record.clone(), None)),
                _ => None,
            })
            .collect();
        if let Some(code) = crate::allow_roots::refuse_outside_or_unplaced(prog, &scoped) {
            return (code, Vec::new());
        }
        if let Some(code) = crate::permanent_guard::check_count(prog, fixable) {
            return (code, Vec::new());
        }
    }
    let (mut removed, mut failed) = (0u64, 0u64);
    let mut fixed: Vec<PathBuf> = Vec::new();
    for p in &found {
        println!("{}", p.line());
        let Some(record) = p.fix_target().filter(|_| fix) else {
            continue;
        };
        if dry_run {
            println!("would remove {}", crate::util::term_path(record));
            continue;
        }
        match crate::permanent_guard::remove(record) {
            Ok(()) => {
                println!("removed {}", crate::util::term_path(record));
                removed += 1;
                let dir = dirs.iter().find(|d| record.parent() == Some(d.as_path()));
                if let Some(d) = dir.filter(|d| !fixed.contains(*d)) {
                    fixed.push(d.clone());
                }
            }
            Err(e) => {
                eprintln!(
                    "{prog}: cannot remove '{}': {e}",
                    crate::util::err_path(record)
                );
                failed += 1;
            }
        }
    }
    let plural = crate::util::plural;
    if acting {
        eprintln!(
            "{prog}: removed {}; {} left to review",
            plural(removed, "record", "records"),
            plural(total - fixable, "problem", "problems")
        );
    } else {
        eprintln!(
            "{prog}: {} found, {} --fix would remove",
            plural(total, "problem", "problems"),
            plural(fixable, "record", "records")
        );
    }
    (i32::from(failed > 0 || (!acting && total > 0)), fixed)
}

/// The volume root of a Recycle Bin folder laid out as
/// `ROOT\$Recycle.Bin\SID`, whose history file [`crate::trash_history`]
/// keeps; None for a folder not laid out so, such as a bare test folder.
pub fn bin_dir_root(dir: &Path) -> Option<PathBuf> {
    let bin = dir.parent()?;
    let named = bin
        .file_name()?
        .to_str()?
        .eq_ignore_ascii_case("$Recycle.Bin");
    named.then_some(bin.parent()?.to_path_buf())
}

/// The volume roots of the Recycle Bin folders `dirs`, each once, in
/// order: the histories a `status --fix` that removed records from those
/// folders appends to.
pub fn bin_dir_roots(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for root in dirs.iter().filter_map(|d| bin_dir_root(d.as_path())) {
        if !out.contains(&root) {
            out.push(root);
        }
    }
    out
}

/// Windows: the current user's SID as text (`S-1-5-21-…`).
#[cfg(windows)]
pub fn current_user_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; `tok` receives a handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
        return None;
    }
    let mut len = 0u32;
    // SAFETY: a size query with no buffer.
    unsafe { GetTokenInformation(tok, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    // u64 units keep TOKEN_USER aligned.
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    // SAFETY: `buf` holds at least `len` bytes.
    let ok = unsafe { GetTokenInformation(tok, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) };
    // SAFETY: `tok` came from OpenProcessToken and is closed once.
    unsafe { CloseHandle(tok) };
    if ok == 0 {
        return None;
    }
    // SAFETY: the call filled `buf` with a TOKEN_USER.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `sid` points into `buf`, alive here; `text` receives a LocalAlloc string.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
        return None;
    }
    // SAFETY: `text` is NUL-terminated, and freed once after the copy.
    let out = unsafe {
        let n = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        s
    };
    Some(out)
}

/// Test seam, in debug builds only: `RTRASH_TEST_BIN_DIR=DIR` stands in
/// for every Recycle Bin of the user. [`bin_dirs`] reads DIR alone, a put
/// moves its items into DIR ([`test_bin_put`]), and the du trash summary
/// counts DIR, so a test never reads or changes the real bin.
/// `common::rtrash` in the tests sets it for every run.
#[cfg(windows)]
pub fn test_bin_dir() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var_os("RTRASH_TEST_BIN_DIR").map(PathBuf::from)
}

#[cfg(windows)]
fn on_disk_entry(abs: &Path) -> PathBuf {
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return abs.to_path_buf();
    };
    let want = name.to_string_lossy().to_lowercase();
    let Ok(rd) = std::fs::read_dir(parent) else {
        return abs.to_path_buf();
    };
    for entry in rd.flatten() {
        let found = entry.file_name();
        if found.to_string_lossy().to_lowercase() == want {
            return parent.join(found);
        }
    }
    abs.to_path_buf()
}

/// The put of [`test_bin_dir`]: `p` moves into `dir` as `$R<ID><ext>`,
/// beside a version-2 `$I<ID><ext>` record of its path, size and time,
/// the layout of a real bin, so list, restore and du read it back.
#[cfg(windows)]
pub fn test_bin_put(dir: &Path, p: &Path) -> io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    // The plain form with on-disk name casing, as the shell records it,
    // even for a `\\?\` operand or a differently cased path. The last
    // component keeps a trailing dot or space.
    let abs = crate::util::plain_path(&crate::util::absolute_keep_tail(p));
    let original = on_disk_entry(&abs);
    let fixed = if cfg!(debug_assertions) {
        std::env::var("RTRASH_TEST_BIN_TIME")
            .ok()
            .and_then(|v| v.parse().ok())
    } else {
        None
    };
    let secs = fixed.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    });
    let record = encode_recycle_i_v2(
        &original,
        tree_bytes(p),
        FILETIME_UNIX_EPOCH + secs * HUNDRED_NS_PER_SEC,
    );
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut n = 0u32;
    let id = loop {
        let id = format!("T{n:05}{ext}");
        let open = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(format!("$I{id}")));
        match open {
            Ok(mut f) => {
                f.write_all(&record)?;
                break id;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 99_999 => n += 1,
            Err(e) => return Err(e),
        }
    };
    if let Err(e) = std::fs::rename(p, dir.join(format!("$R{id}"))) {
        let _ = std::fs::remove_file(dir.join(format!("$I{id}")));
        return Err(e);
    }
    Ok(())
}

/// The current user's Recycle Bin folders that exist, one per drive and
/// per volume mounted on a folder, for `list`, `status --check` and
/// [`list_items`], which rm, restore and empty read; the folder of
/// [`test_bin_dir`] alone when that is set. None without a SID.
#[cfg(windows)]
fn bin_dirs() -> Option<Vec<PathBuf>> {
    if let Some(d) = test_bin_dir() {
        return Some(vec![d]);
    }
    let sid = current_user_sid()?;
    Some(
        crate::trash_history::bin_roots()
            .into_iter()
            .map(|r| r.join("$Recycle.Bin").join(&sid))
            .filter(|d| d.is_dir())
            .collect(),
    )
}

/// Windows: every item in the current user's Recycle Bins, on the drives
/// and on folder-mounted volumes, oldest first. Reads the `$I` records
/// itself: the `trash` crate's list fails as a whole when one name holds
/// an unpaired surrogate.
#[cfg(windows)]
pub fn list_items() -> io::Result<Vec<trash::TrashItem>> {
    let dirs = bin_dirs().ok_or_else(|| io::Error::other("cannot read the user's SID"))?;
    Ok(list_items_in(&dirs).0)
}

/// The items in the Recycle Bin folders `dirs`, oldest first, and how many
/// entries [`scan_bin_dir_counted`] left out of them.
#[cfg(windows)]
pub fn list_items_in(dirs: &[PathBuf]) -> (Vec<trash::TrashItem>, u64) {
    let mut recs = Vec::new();
    let mut skipped = 0u64;
    for dir in dirs {
        let scan = scan_bin_dir_counted(dir);
        recs.extend(scan.records);
        skipped = skipped.saturating_add(scan.skipped);
    }
    recs.sort_by(|a, b| {
        a.deleted
            .cmp(&b.deleted)
            .then_with(|| a.payload.cmp(&b.payload))
    });
    let items: Vec<trash::TrashItem> = recs
        .into_iter()
        .map(|r| trash::TrashItem {
            id: r.payload.into_os_string(),
            name: r
                .original
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default(),
            original_parent: r
                .original
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            time_deleted: r.deleted,
        })
        .collect();
    (items, skipped)
}

/// The drive root (`C:\`) a Recycle Bin path such as
/// `C:\$Recycle.Bin\S-1-5-21-…\$R1A2B3C.txt` lies on.
pub fn drive_root_of(path: &Path) -> Option<PathBuf> {
    let s = path.to_str()?;
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        .then(|| PathBuf::from(format!("{}:\\", char::from(b[0].to_ascii_uppercase()))))
}

/// A key for the volume that holds `path`, for telling drives apart where
/// there are no device numbers: the drive letter for `C:\\...`, a hash of
/// `\\\\server\\share` for a network path, else 0. A relative path counts
/// from the current directory.
pub fn drive_key(path: &Path) -> u64 {
    match key_of(&path.to_string_lossy()) {
        0 => std::path::absolute(path).map_or(0, |a| key_of(&a.to_string_lossy())),
        k => k,
    }
}

/// Windows: a key for the volume that holds `path`, by its serial number,
/// so a volume mounted on a folder (`C:\\mnt\\data`) counts apart from the
/// drive that holds the folder. Falls back to [`drive_key`] when the
/// volume cannot be asked.
#[cfg(windows)]
pub fn volume_key(path: &Path) -> u64 {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let Some(root) = volume_root(path) else {
        return drive_key(path);
    };
    let root = crate::util::win_path(&root);
    let mut serial = 0u32;
    // SAFETY: `root` is NUL-terminated; the other outputs are null or a u32.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 || serial == 0 {
        return drive_key(path);
    }
    serial_key(serial)
}

/// Windows: the root of the volume that holds `path`: `C:\\` for a
/// plain drive, or the folder a volume is mounted on (`C:\\mnt\\data\\`).
#[cfg(windows)]
pub fn volume_root(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let w = crate::util::win_path(&abs);
    let mut root = [0u16; 1024];
    // SAFETY: `w` is NUL-terminated and `root` is as long as the length passed.
    if unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let n = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    // A long path went in verbatim, and its root comes back so: `\\?\C:\`.
    let root = PathBuf::from(std::ffi::OsString::from_wide(&root[..n]));
    Some(crate::util::plain_path(&root))
}

/// Windows: the root of the volume whose Recycle Bin holds the item at
/// `id`: its drive, or the folder its volume is mounted on.
#[cfg(windows)]
pub fn bin_root_of(id: &Path) -> Option<PathBuf> {
    volume_root(id)
        .map(|r| {
            let s = r.to_string_lossy();
            s.strip_prefix(r"\\?\")
                .map_or_else(|| r.clone(), PathBuf::from)
        })
        .or_else(|| drive_root_of(id))
}

/// The `put --verbose` line for `name`: it names the Recycle Bin the item
/// went to, by its volume root, so an item on a volume mounted on a folder
/// shows the bin of that volume, not the bin of the drive above it.
pub fn removed_line(name: &str, bin: Option<&Path>) -> String {
    match bin {
        Some(root) => format!("removed '{name}' (Recycle Bin of {})", root.display()),
        None => format!("removed '{name}'"),
    }
}

/// Windows: the folders that volumes are mounted on (not drive roots),
/// each with a trailing backslash, for the history of their Recycle Bins.
#[cfg(windows)]
pub fn mounted_volumes() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNamesForVolumeNameW,
    };
    let mut out = Vec::new();
    let mut name = [0u16; 64];
    // SAFETY: `name` is as long as the length passed.
    let h = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let mut paths = vec![0u16; 4096];
        let mut len = 0u32;
        // SAFETY: `name` is NUL-terminated; `paths` is as long as passed.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                paths.as_mut_ptr(),
                paths.len() as u32,
                &mut len,
            )
        };
        if ok != 0 {
            // A list of NUL-terminated strings, ending in an empty one.
            for p in paths.split(|&c| c == 0).take_while(|p| !p.is_empty()) {
                let p = PathBuf::from(std::ffi::OsString::from_wide(p));
                if mounted_folder(&p.to_string_lossy()) {
                    out.push(p);
                }
            }
        }
        // SAFETY: `h` came from FindFirstVolumeW; `name` as above.
        if unsafe { FindNextVolumeW(h, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: `h` came from FindFirstVolumeW and is closed once.
    unsafe { FindVolumeClose(h) };
    out.sort();
    out
}

/// Windows: each volume's GUID path (`\\?\Volume{…}\`) with the first
/// folder or drive it is mounted on, so a path the shell wrote through the
/// GUID can be read back as the path the user typed.
#[cfg(windows)]
pub fn volume_mounts() -> Vec<(String, String)> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNamesForVolumeNameW,
    };
    let mut out = Vec::new();
    let mut name = [0u16; 64];
    // SAFETY: `name` is as long as the length passed.
    let h = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let mut paths = vec![0u16; 4096];
        let mut len = 0u32;
        // SAFETY: `name` is NUL-terminated; `paths` is as long as passed.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                paths.as_mut_ptr(),
                paths.len() as u32,
                &mut len,
            )
        };
        if ok != 0 {
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let guid = std::ffi::OsString::from_wide(&name[..end])
                .to_string_lossy()
                .into_owned();
            if let Some(first) = paths.split(|&c| c == 0).find(|p| !p.is_empty()) {
                let mount = std::ffi::OsString::from_wide(first)
                    .to_string_lossy()
                    .into_owned();
                out.push((guid, mount));
            }
        }
        // SAFETY: `h` came from FindFirstVolumeW; `name` as above.
        if unsafe { FindNextVolumeW(h, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: `h` came from FindFirstVolumeW and is closed once.
    unsafe { FindVolumeClose(h) };
    out
}

/// NTFS compares by a one-to-one uppercase table, not by Unicode case
/// folding. `k` and U+212A KELVIN SIGN both lowercase to `k`, and `ß`
/// uppercases to `SS`; either fold would merge names NTFS keeps apart.
/// A character whose simple uppercase is a single character maps to it,
/// and every other character stays as it is.
fn ntfs_fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let mut upper = c.to_uppercase();
        let Some(first) = upper.next() else {
            out.push(c);
            continue;
        };
        if upper.next().is_none() {
            out.push(first);
        } else {
            out.push(c);
        }
    }
    out
}

/// A comparison key for a Windows path: the verbatim prefix gone, a volume
/// GUID path read as its mount point (`mounts` from `volume_mounts`),
/// forward slashes turned back, no trailing separator, and folded with
/// [`ntfs_fold`].
pub fn path_key(path: &str, mounts: &[(String, String)]) -> String {
    let mut s = path.replace('/', "\\");
    let lower = s.to_ascii_lowercase();
    for (guid, mount) in mounts {
        let g = guid.trim_end_matches('\\').to_ascii_lowercase();
        if lower == g || lower.starts_with(&format!("{g}\\")) {
            let rest = s[g.len()..].trim_start_matches('\\').to_string();
            s = format!("{}\\{rest}", mount.trim_end_matches('\\'));
            break;
        }
    }
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{rest}");
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_string();
    }
    let t = s.trim_end_matches('\\');
    // Keep `c:\` for a drive root.
    let t = if t.len() == 2 && t.ends_with(':') {
        s.as_str()
    } else {
        t
    };
    ntfs_fold(t)
}

/// The forms of `abs` that exact and prefix matching share: the path as
/// given, and the same final component under its parent once that parent
/// is resolved. The last component stays as named, so a junction or
/// symlink there is not followed.
#[cfg(any(windows, test))]
fn forms_keeping_last(abs: &Path, parent_canon: Option<&Path>) -> Vec<PathBuf> {
    let mut forms = vec![abs.to_path_buf()];
    if let (Some(dir), Some(name)) = (parent_canon, abs.file_name()) {
        forms.push(crate::util::plain_path(dir).join(name));
    }
    forms
}

/// The 8.3 path of `path`, when the volume has one. None when the path is
/// gone or the call fails. A directory that still exists can be asked
/// after a file inside it has moved; the file's own short name cannot,
/// because that directory entry is gone and a `$I` record stores one path.
#[cfg(windows)]
pub fn short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide = crate::util::win_path(path);
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buf` is as long as the length passed.
    let mut n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n as usize >= buf.len() {
        buf.resize(n as usize, 0);
        // SAFETY: as above, with the size the first call asked for.
        n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    }
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buf[..n as usize],
    )))
}

/// The long path of `path`, when it is on disk. None when the path is
/// gone or the call fails. This is the other spelling of [`short_path`].
#[cfg(windows)]
pub fn long_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide = crate::util::win_path(path);
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buf` is as long as the length passed.
    let mut n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n as usize >= buf.len() {
        buf.resize(n as usize, 0);
        // SAFETY: as above, with the size the first call asked for.
        n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    }
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buf[..n as usize],
    )))
}

/// Whether a [`path_key`] names a whole volume: a drive root (`c:` or
/// `c:\`), a UNC share root (`\\server\share`, or a server with nothing
/// below it) or an empty key. A prefix match on one of these takes every
/// Recycle Bin item on that volume. Canonicalizing follows a junction, so
/// a junction to a drive root contributes that root beside the path as typed.
/// The key of an already-canonical path when that path is a volume root.
/// The volume-root check canonicalizes first, so a junction to a drive
/// root contributes the root and the path as typed does not.
#[cfg(any(windows, test))]
pub(crate) fn canonical_volume_key(canon: &Path, mounts: &[(String, String)]) -> Option<String> {
    let key = path_key(&crate::util::plain_path(canon).to_string_lossy(), mounts);
    mass_canonical_key(&key).then_some(key)
}

pub(crate) fn mass_canonical_key(key: &str) -> bool {
    if key.is_empty() {
        return true;
    }
    let b = key.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return b[2..].iter().all(|c| *c == b'\\');
    }
    let Some(rest) = key.strip_prefix(r"\\") else {
        return false;
    };
    let parts = rest.split('\\').filter(|part| !part.is_empty()).count();
    (1..=2).contains(&parts)
}

/// Whether a Recycle Bin item's normalized [`path_key`] matches any of
/// `want_keys` under `Match::Exact` or `Match::Prefix`.
pub fn win_path_matches(kind: crate::filters::Match, orig_key: &str, want_keys: &[String]) -> bool {
    match kind {
        crate::filters::Match::Exact => want_keys.iter().any(|k| k.as_str() == orig_key),
        crate::filters::Match::Prefix => want_keys.iter().any(|k| {
            let prefix = k.trim_end_matches('\\');
            orig_key == k
                || (!prefix.is_empty()
                    && orig_key
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('\\')))
        }),
        _ => false,
    }
}

/// A volume path that is a folder rather than a drive root (`C:\\`).
pub fn mounted_folder(path: &str) -> bool {
    let b = path.as_bytes();
    let root = b.len() <= 3 && b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    !root && !path.is_empty()
}

/// The name of the history file for the Recycle Bin of volume `root`:
/// `C.txt` for a drive root, else `vol-SERIAL.txt` from its volume key.
pub fn history_name(root: &str, key: u64) -> String {
    match root.as_bytes() {
        [l, b':', ..] if !mounted_folder(root) && l.is_ascii_alphabetic() => {
            format!("{}.txt", char::from(l.to_ascii_uppercase()))
        }
        _ => format!("vol-{:08x}.txt", key & 0xffff_ffff),
    }
}

/// The indices of the Recycle Bin items in `ids` whose volume, by `key`,
/// is `want`: the items a purge on that volume may take. An unknown
/// volume (key 0) matches nothing.
pub fn on_volume(ids: &[PathBuf], key: impl Fn(&Path) -> u64, want: u64) -> Vec<usize> {
    if want == 0 {
        return Vec::new();
    }
    (0..ids.len()).filter(|&i| key(&ids[i]) == want).collect()
}

/// The key [`volume_key`] gives a volume serial number: the high bit
/// below the share flag set, so it never equals a drive letter's key or a
/// share's.
pub fn serial_key(serial: u32) -> u64 {
    u64::from(serial) | 1 << 62
}

fn key_of(s: &str) -> u64 {
    let s = s.replace('/', "\\");
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return u64::from(b[0].to_ascii_uppercase());
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        let share: Vec<&str> = rest.splitn(3, '\\').take(2).collect();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for c in ntfs_fold(&share.join("\\")).bytes() {
            h = (h ^ u64::from(c)).wrapping_mul(0x100_0000_01b3);
        }
        return h | 1 << 63;
    }
    0
}

/// Bytes each destination drive must take for a restore: items whose bin
/// (`id`) sits on another drive than their original path are copied, so
/// their size counts against that drive. Items on the same drive move.
pub fn cross_drive_needs(items: &[(PathBuf, PathBuf, u64)]) -> Vec<(PathBuf, u64)> {
    cross_volume_needs(items, drive_root_of)
}

/// [`cross_drive_needs`] with the volume of each path from `root_of`: a
/// volume mounted on a folder counts apart from the drive above it, so a
/// restore onto it checks its own free space.
pub fn cross_volume_needs(
    items: &[(PathBuf, PathBuf, u64)],
    root_of: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<(PathBuf, u64)> {
    let mut out: std::collections::BTreeMap<PathBuf, u64> = std::collections::BTreeMap::new();
    for (bin, dest, size) in items {
        let (Some(from), Some(to)) = (root_of(bin), root_of(dest)) else {
            continue;
        };
        if from != to {
            let e = out.entry(to).or_default();
            *e = e.saturating_add(*size);
        }
    }
    out.into_iter().collect()
}

/// The age and size filters the Recycle Bin `list`, `status` and `rm`
/// take, with the FreeDesktop commands' flags and meanings.
#[derive(Debug, Default)]
pub struct BinFilters {
    pub age: crate::filters::AgeFilter,
    pub size: crate::filters::SizeFilter,
}

impl BinFilters {
    pub fn is_set(&self) -> bool {
        self.age.is_set() || self.size.is_set()
    }

    /// The items that pass: `when` gives an item's deletion time (Unix
    /// seconds), `size` its bytes, asked only when a size bound is set.
    pub fn apply<T>(
        &self,
        items: Vec<T>,
        when: impl Fn(&T) -> i64,
        size: impl Fn(&T) -> u64,
    ) -> Vec<T> {
        let now = crate::util::now_epoch();
        items
            .into_iter()
            .filter(|it| self.age.keeps_at(Some(when(it)), now))
            .filter(|it| !self.size.is_set() || self.size.keeps(size(it)))
            .collect()
    }
}

/// What `rm` reads from its arguments before the shared parser: the options
/// with `-m KIND`, `--match KIND` and `-m=KIND` spelled `--match=KIND`, then
/// the operands after a `--`, which stay as typed (so `-m` after it is a
/// name), then the error for a `-m` with no value.
#[cfg(any(windows, test))]
fn rm_option_args(args: &[String]) -> (Vec<String>, Vec<String>, Option<String>) {
    let (opts, operands) = match args.iter().position(|a| a == "--") {
        Some(at) => (&args[..at], args[at + 1..].to_vec()),
        None => (args, Vec::new()),
    };
    let (mut rest, mut error) = (
        Vec::new(),
        operands
            .iter()
            .any(String::is_empty)
            .then(|| "'' is not a path".to_string()),
    );
    let mut i = 0usize;
    while i < opts.len() {
        let arg = &opts[i];
        match arg.as_str() {
            "-m" | "--match" => {
                i += 1;
                match opts.get(i) {
                    Some(value) => rest.push(format!("--match={value}")),
                    None => error = Some(format!("{arg} requires a match kind")),
                }
            }
            a if a.starts_with("-m=") => rest.push(format!("--match={}", &a[3..])),
            _ => rest.push(arg.clone()),
        }
        i += 1;
    }
    (rest, operands, error)
}

/// Parse the filter flags out of `args`, handing every other argument to
/// `other`, which returns an exit status to stop with. A bad filter
/// value prints its message and stops with 2.
pub fn parse_with_filters(
    prog: &str,
    args: &[String],
    mut other: impl FnMut(&str) -> Option<i32>,
) -> Result<BinFilters, i32> {
    let mut f = BinFilters::default();
    let mut i = 0usize;
    while i < args.len() {
        let taken = f
            .age
            .take(args, &mut i)
            .or_else(|| f.size.take(args, &mut i));
        match taken {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                eprintln!("{prog}: {e}");
                return Err(2);
            }
            None => {
                if let Some(code) = other(&args[i]) {
                    return Err(code);
                }
            }
        }
        i += 1;
    }
    if let Err(e) = f.size.check() {
        eprintln!("{prog}: {e}");
        return Err(2);
    }
    Ok(f)
}

/// One Recycle Bin item, as trash-stats shows it.
#[cfg(windows)]
pub struct BinStat {
    pub name: String,
    pub original: PathBuf,
    pub epoch: i64,
    pub bytes: u64,
    /// Files and directories in its `$R` payload.
    pub files: u64,
}

/// Indices of `items` (deletion time, bytes, files), oldest first, to
/// purge until at least `need` (bytes, files) goes; all of them when that
/// is more than they hold.
pub fn pick_oldest(items: &[(i64, u64, u64)], need: (u64, u64)) -> Vec<usize> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| items[i].0);
    let (mut bytes, mut files) = (0u64, 0u64);
    order
        .into_iter()
        .take_while(|&i| {
            let more = bytes < need.0 || files < need.1;
            bytes = bytes.saturating_add(items[i].1);
            files = files.saturating_add(items[i].2);
            more
        })
        .collect()
}

/// The `empty --json` summary, in the Unix fields: whole days as an
/// integer, any other age as a fraction, and the exact seconds too.
pub fn empty_summary_json(
    dry_run: bool,
    removed: u64,
    bytes: u64,
    older_secs: Option<i64>,
    max_size: Option<u64>,
) -> String {
    let days = match older_secs {
        Some(s) if s % 86_400 == 0 => (s / 86_400).to_string(),
        Some(s) => format!("{}", s as f64 / 86_400.0),
        None => "null".into(),
    };
    let opt = |v: Option<String>| v.unwrap_or_else(|| "null".into());
    format!(
        r#"{{"dry_run":{dry_run},"removed":{removed},"bytes":{bytes},"days":{days},"older_than_secs":{},"max_size":{}}}"#,
        opt(older_secs.map(|s| s.to_string())),
        opt(max_size.map(|m| m.to_string()))
    )
}

pub use crate::budget::pick_budget;

/// What a Recycle Bin item takes, from its `$R` payload path: the size
/// its `$I` record holds (Windows writes a folder's total there), else
/// the bytes of the files under the payload.
pub fn recycled_size(payload: &Path) -> u64 {
    index_file_for(payload)
        .and_then(|i| std::fs::read(i).ok())
        .and_then(|b| parse_recycle_i(&b))
        .map(|m| m.size)
        .unwrap_or_else(|| tree_bytes(payload))
}

/// Files and directories at or below `root`, without following links.
#[cfg(windows)]
fn tree_files(root: &Path) -> u64 {
    let mut n = 0u64;
    let mut todo = vec![root.to_path_buf()];
    while let Some(p) = todo.pop() {
        let Ok(md) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        n += 1;
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                todo.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
    n
}

/// Bytes of the files under `root` (or of `root` itself), without
/// following links, walked with a stack.
fn tree_bytes(root: &Path) -> u64 {
    tree_bytes_upto(root, u64::MAX)
}

/// [`tree_bytes`], with the walk stopped once the total passes `limit`:
/// the answer is then some total over `limit`.
fn tree_bytes_upto(root: &Path, limit: u64) -> u64 {
    let mut total = 0u64;
    let mut todo = vec![root.to_path_buf()];
    while let Some(p) = todo.pop() {
        if total > limit {
            break;
        }
        let Ok(md) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                todo.extend(rd.flatten().map(|e| e.path()));
            }
        } else {
            total = total.saturating_add(md.len());
        }
    }
    total
}

/// Remove `path`, clearing the read-only attribute once and retrying when
/// the delete is refused. A symlink is removed as a link. A directory on
/// another volume is left in place and reported.
#[cfg(windows)]
pub(crate) fn remove_forcing(path: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_dir() {
        return remove_retry(path, false);
    }
    let root_vol = volume_serial(path);
    let mut stack = vec![WinFrame {
        path: path.to_path_buf(),
        kids: Vec::new(),
        listed: false,
    }];
    loop {
        let top = stack.len() - 1;
        if !stack[top].listed {
            match std::fs::read_dir(&stack[top].path) {
                Ok(rd) => {
                    stack[top].kids = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                    stack[top].listed = true;
                }
                Err(e) if access_denied(&e) && clear_readonly(&stack[top].path) => {
                    let rd = std::fs::read_dir(&stack[top].path)?;
                    stack[top].kids = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                    stack[top].listed = true;
                }
                Err(e) => return Err(e),
            }
            continue;
        }
        if let Some(child) = stack[top].kids.pop() {
            match std::fs::symlink_metadata(&child) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(m) => {
                    let ft = m.file_type();
                    if ft.is_symlink() || !ft.is_dir() {
                        remove_retry(&child, false)?;
                        continue;
                    }
                    if root_vol.is_some()
                        && volume_serial(&child).is_some_and(|v| Some(v) != root_vol)
                    {
                        return Err(io::Error::other(
                            "refusing to enter a directory on another device",
                        ));
                    }
                    stack.push(WinFrame {
                        path: child,
                        kids: Vec::new(),
                        listed: false,
                    });
                }
            }
            continue;
        }
        let done = stack.pop().expect("frame");
        remove_retry(&done.path, true)?;
        if stack.is_empty() {
            return Ok(());
        }
    }
}

#[cfg(windows)]
struct WinFrame {
    path: PathBuf,
    kids: Vec<PathBuf>,
    listed: bool,
}

#[cfg(windows)]
fn access_denied(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
}

#[cfg(windows)]
fn clear_readonly(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY, INVALID_FILE_ATTRIBUTES,
    };
    let wide = crate::util::win_path(path);
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES || attrs & FILE_ATTRIBUTE_READONLY == 0 {
        return false;
    }
    unsafe { SetFileAttributesW(wide.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) != 0 }
}

#[cfg(windows)]
fn remove_retry(path: &Path, dir: bool) -> io::Result<()> {
    let once = || {
        if dir {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
        }
    };
    match once() {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if access_denied(&e) => {
            let _ = clear_readonly(path);
            if let Some(parent) = path.parent() {
                let _ = clear_readonly(parent);
            }
            match once() {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn volume_serial(path: &Path) -> Option<u32> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    (ok != 0).then_some(info.dwVolumeSerialNumber)
}

/// Absolute path of an operand that may be a symlink. The parent is
/// resolved and the final component stays as given, so the symlink itself
/// remains the operand. `canonicalize` would follow it and attribute a
/// repository behind the link to that other path.
#[cfg(any(windows, test))]
pub(crate) fn operand_path(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().filter(|n| !n.is_empty()) else {
        return std::fs::canonicalize(path)
            .map(|p| crate::util::plain_path(&p))
            .unwrap_or_else(|_| path.to_path_buf());
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => match std::fs::canonicalize(p) {
            Ok(c) => c,
            Err(_) => return path.to_path_buf(),
        },
        _ => match std::env::current_dir() {
            Ok(c) => c,
            Err(_) => return path.to_path_buf(),
        },
    };
    crate::util::plain_path(&parent.join(name))
}

/// Device and file index of `path`, when they can be read. On Unix that is
/// the device and inode; on Windows the volume serial and the file index.
#[cfg(any(windows, test))]
pub(crate) fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        // The reparse point itself, as symlink_metadata reads a link on Unix:
        // an operand that is a link must not take the identity of its target.
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return None;
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Some((u64::from(info.dwVolumeSerialNumber), index))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        Some((m.dev(), m.ino()))
    }
}

/// The warning for a repository with git work that a put moved into the
/// bin. `restore --batch=last` brings it back only when the last-put record
/// was written; without it the line says to restore from the bin, so the
/// work is named either way.
#[cfg(any(windows, test))]
pub(crate) fn risky_put_line(
    prog: &str,
    path: &Path,
    work: crate::du_git::RiskyGit,
    recorded: bool,
) -> String {
    let how = if recorded {
        "`rtrash restore --batch=last` brings it back"
    } else {
        "restore it from the Recycle Bin"
    };
    format!(
        "{prog}: warning: '{}' contains a git repository with {} work; {how}",
        crate::util::err_path(path),
        work.label()
    )
}

/// `RTRASH_TEST_RETARGET=LINK|TARGET` replaces `LINK` with a directory
/// symlink to `TARGET` after the operand's identity was read. Debug builds
/// only. The handoff uses the path resolved before this runs.
#[cfg(windows)]
pub(crate) fn retarget_seam() {
    if cfg!(debug_assertions) {
        if let Ok(spec) = std::env::var("RTRASH_TEST_RETARGET") {
            if let Some((link, target)) = spec.split_once('|') {
                let link = Path::new(link);
                let _ = std::fs::remove_file(link);
                let _ = std::os::windows::fs::symlink_dir(target, link);
            }
        }
    }
}

/// True when `path` is not the file `before` named. A side that cannot be
/// read, either one, is a change: the handoff must not proceed on a path
/// whose identity it never had or can no longer check.
#[cfg(any(windows, test))]
pub(crate) fn identity_changed(before: Option<(u64, u64)>, path: &Path) -> bool {
    match (before, file_identity(path)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

/// Merge `extra` risky repository notes into `owned` without duplicating
/// paths already scanned in the Recycle Bin.
#[cfg(any(windows, test))]
pub(crate) fn merge_git_risks(
    owned: &mut Vec<(PathBuf, crate::du_git::RiskyGit)>,
    extra: impl IntoIterator<Item = (PathBuf, crate::du_git::RiskyGit)>,
) {
    for (path, work) in extra {
        if let Some((_, existing)) = owned.iter_mut().find(|(p, _)| same_git_risk_path(p, &path)) {
            *existing = existing.union(work);
        } else {
            owned.push((path, work));
        }
    }
}

/// Whether two spellings name one Windows path. Resolving the existing
/// parent expands 8.3 names; the key also drops verbatim prefixes and case.
#[cfg(any(windows, test))]
fn same_git_risk_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let normalized =
            |p: &Path| crate::allow_roots::resolve(p).unwrap_or_else(|| crate::util::plain_path(p));
        let mounts = volume_mounts();
        path_key(&normalized(a).to_string_lossy(), &mounts)
            == path_key(&normalized(b).to_string_lossy(), &mounts)
    }
    #[cfg(not(windows))]
    {
        path_key(&a.to_string_lossy(), &[]) == path_key(&b.to_string_lossy(), &[])
    }
}

/// The item a put just moved: its file identity when the file system keeps
/// that through the move, else the newest matching record from this put.
#[cfg(any(windows, test))]
fn moved_item_index<T>(
    items: &[T],
    seen: Option<(u64, u64)>,
    started: i64,
    same_original: impl Fn(&T) -> bool,
    identity_of: impl Fn(&T) -> Option<(u64, u64)>,
    deleted: impl Fn(&T) -> i64,
) -> Option<usize> {
    if let Some(seen) = seen.filter(|(_, file_index)| *file_index != 0) {
        if let Some((index, _)) = items
            .iter()
            .enumerate()
            .filter(|(_, item)| same_original(item) && deleted(item) >= started)
            .filter(|(_, item)| identity_of(item).is_some_and(|(_, file_index)| file_index != 0))
            .filter(|(_, item)| identity_of(item) == Some(seen))
            .max_by_key(|(_, item)| deleted(item))
        {
            return Some(index);
        }
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| same_original(item) && deleted(item) >= started)
        .max_by_key(|(_, item)| deleted(item))
        .map(|(index, _)| index)
}

// ---- Windows CLI surface (system Recycle Bin via `trash` crate) ----

#[cfg(windows)]
mod os {
    use super::*;
    use crate::filters::AgeFilter;
    use trash::os_limited;
    use trash::TrashItem;

    fn err_msg(e: impl std::fmt::Display) -> String {
        e.to_string()
    }

    /// Where `it` came from, as its `$I` record holds it. The shell's
    /// display name, which `TrashItem::original_path` builds on, hides
    /// the extension of known file types, so `a.txt` would show as `a`.
    fn original_of(it: &TrashItem) -> PathBuf {
        index_file_for(Path::new(&it.id))
            .and_then(|i| std::fs::read(i).ok())
            .and_then(|b| parse_recycle_i(&b))
            .map(|m| m.original)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| it.original_path())
    }

    type PayloadFiles =
        std::collections::HashMap<std::ffi::OsString, Option<crate::util::Fingerprint>>;

    /// The file each item's `$R` payload is now, by `$R` path: what a
    /// match reads, to be held against later.
    fn payload_files(items: &[TrashItem]) -> PayloadFiles {
        items
            .iter()
            .map(|it| (it.id.clone(), crate::util::fingerprint(Path::new(&it.id))))
            .collect()
    }

    /// The items whose `$R` payload is still the file in `seen`, and how
    /// many were swapped for another (named on stderr). The `$I` record can
    /// stay as it was while another payload takes the name, so
    /// [`rechecked`] does not see it.
    fn payload_unchanged(
        prog: &str,
        items: Vec<TrashItem>,
        seen: &PayloadFiles,
    ) -> (Vec<TrashItem>, usize) {
        let mut changed = 0usize;
        let kept: Vec<TrashItem> = items
            .into_iter()
            .filter(|it| {
                let now = crate::util::fingerprint(Path::new(&it.id));
                let same = seen.get(&it.id).is_none_or(|was| *was == now);
                if !same {
                    eprintln!(
                        "{prog}: '{}' changed in the Recycle Bin after it was read; left as it is",
                        crate::util::err_path(&original_of(it))
                    );
                    changed += 1;
                }
                same
            })
            .collect();
        (kept, changed)
    }

    /// The items of `items` that [`super::recheck_item`] passes just before
    /// rtrash acts on them, and how many changed. A changed item is named
    /// on stderr; one already gone is dropped quietly.
    fn rechecked(prog: &str, items: Vec<TrashItem>) -> (Vec<TrashItem>, usize) {
        let mut changed = 0usize;
        let kept: Vec<TrashItem> = items
            .into_iter()
            .filter(|it| match super::recheck_item(it) {
                Ok(()) => true,
                Err(crate::util::Stale::Gone) => false,
                Err(s) => {
                    eprintln!(
                        "{prog}: {}",
                        s.reason(&crate::util::err_path(&original_of(it)))
                    );
                    changed += 1;
                    false
                }
            })
            .collect();
        (kept, changed)
    }

    /// Debug-only seam: make one item's `$I` deletion time differ by at
    /// least one whole second after rm's git probes, so the final all-item
    /// recheck (which compares whole seconds) can be exercised.
    fn rm_recheck_seam(items: &[TrashItem]) {
        if !cfg!(debug_assertions) {
            return;
        }
        let Some(payload) = std::env::var_os("RTRASH_TEST_RM_RECHECK").map(PathBuf::from) else {
            return;
        };
        // The seam path may differ in letter case, separators or verbatim
        // prefix from the listed `$R` name. Compare with path_key semantics.
        let mounts = volume_mounts();
        let want = path_key(&payload.to_string_lossy(), &mounts);
        if !items
            .iter()
            .any(|it| path_key(&it.id.to_string_lossy(), &mounts) == want)
        {
            return;
        }
        let Some(index) = index_file_for(&payload) else {
            return;
        };
        let Ok(mut body) = std::fs::read(&index) else {
            return;
        };
        let Some(raw) = body.get(16..24) else {
            return;
        };
        let mut ticks = [0u8; 8];
        ticks.copy_from_slice(raw);
        let shifted = u64::from_le_bytes(ticks).wrapping_add(HUNDRED_NS_PER_SEC);
        body[16..24].copy_from_slice(&shifted.to_le_bytes());
        let _ = crate::file_replace::write_own(&index, &body);
    }

    /// `list --depth=N`: what a deleted folder's `$R` payload holds, N
    /// levels down, indented by level, folders with a trailing `\`, names
    /// in order; links are not followed. A file or depth 0 prints nothing.
    fn write_tree(out: &mut impl std::io::Write, dir: &Path, depth: usize) -> std::io::Result<()> {
        let is_dir = std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
        if depth == 0 || !is_dir {
            return Ok(());
        }
        write_tree_below(out, dir, 0, depth)
    }

    /// The rest of [`write_tree`], from `level` down.
    fn write_tree_below(
        out: &mut impl std::io::Write,
        dir: &Path,
        level: usize,
        depth: usize,
    ) -> std::io::Result<()> {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        let mut kids: Vec<(String, PathBuf, bool)> = rd
            .flatten()
            .map(|e| {
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                let name = e.file_name().to_string_lossy().into_owned();
                (name, e.path(), is_dir)
            })
            .collect();
        kids.sort();
        for (name, path, is_dir) in kids {
            let slash = if is_dir { "\\" } else { "" };
            let indent = "  ".repeat(level);
            writeln!(out, "    {indent}{name}{slash}")?;
            if is_dir && level + 1 < depth {
                write_tree_below(out, &path, level + 1, depth)?;
            }
        }
        Ok(())
    }

    /// `put --inspect`: ask before trashing `f`, naming its size and, for
    /// a directory, its file count; true on y.
    fn inspect_ok(prog: &str, f: &Path) -> bool {
        let is_dir = std::fs::symlink_metadata(f).is_ok_and(|m| m.is_dir());
        let size = crate::util::format_bytes(tree_bytes(f));
        let (kind, what) = if is_dir {
            let n = files_below(f);
            let s = if n == 1 { "" } else { "s" };
            ("directory", format!("{size}, {n} file{s}"))
        } else {
            ("file", size)
        };
        let shown = crate::util::term_path(f);
        crate::answer::ask(&format!("{prog}: remove {kind} '{shown}' ({what})? "))
    }

    /// Files below `dir` (not directories), without following links.
    fn files_below(dir: &Path) -> u64 {
        let mut n = 0u64;
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => todo.push(e.path()),
                    Ok(_) => n += 1,
                    Err(_) => {}
                }
            }
        }
        n
    }

    fn item_size(it: &TrashItem) -> u64 {
        recycled_size(Path::new(&it.id))
    }

    pub fn put_run(prog: &str, args: &[String], prune: bool) -> i32 {
        // A second early, so the record covers every item this run moves.
        let started = crate::util::now_epoch() - 1;
        let mut force = false;
        let mut verbose = false;
        let mut files: Vec<PathBuf> = Vec::new();
        let mut plain = false;
        let mut json = false;
        let mut pinned = false;
        let mut no_more_opts = false;
        let mut in_use: Option<String> = None;
        let mut dry_run = false;
        let mut inspect = false;
        let mut allow_permanent = false;
        let mut from_list: crate::path_list::FilesFrom = Default::default();
        let usage = |msg: &str| -> i32 {
            eprintln!("{prog}: {msg}");
            eprintln!("Try '{prog} --help' for more information.");
            2
        };
        let mut i = 0usize;
        while i < args.len() {
            if !no_more_opts {
                match from_list.take_flag(args, &mut i) {
                    Ok(true) => {
                        i += 1;
                        continue;
                    }
                    Ok(false) => {}
                    Err(msg) => return usage(msg),
                }
            }
            let arg = args[i].as_str();
            if no_more_opts || arg == "-" || !arg.starts_with('-') {
                files.push(crate::util::arg_path(arg));
                i += 1;
                continue;
            }
            match arg {
                "--" => no_more_opts = true,
                // A later -f turns --inspect off, as on FreeDesktop.
                "-f" | "--force" => {
                    force = true;
                    inspect = false;
                }
                "--inspect" => {
                    force = false;
                    inspect = true;
                }
                "-v" | "--verbose" => verbose = true,
                "--plain" => plain = true,
                "--json" => json = true,
                "--dry-run" => dry_run = true,
                "--allow-permanent" => allow_permanent = true,
                // The Recycle Bin is per drive. The flag is the Unix
                // opt-in for a copy across devices; here it changes nothing.
                "--allow-cross-device" => {}
                // FreeDesktop options: the Recycle Bin has one place per
                // drive, so there is nothing to pin or narrow down.
                "--home-only" => {}
                a if a.starts_with("--trash-dir=") => pinned = true,
                a if a.starts_with("--in-use=") => {
                    let v = &a["--in-use=".len()..];
                    if !matches!(v, "warn" | "refuse" | "ignore") {
                        eprintln!("{prog}: invalid argument '{v}' for '--in-use' (want warn, refuse or ignore)");
                        return 2;
                    }
                    in_use = Some(v.to_string());
                }
                "-h" | "--help" => {
                    print!(
                        "\
Usage: {prog} [OPTION]... [FILE]...
Move FILE(s) to the Windows Recycle Bin (system trash; not FreeDesktop).

  -f, --force    ignore nonexistent files
  -v, --verbose  print each path and the Recycle Bin it went to
      --inspect  ask before each item, showing its size and, for a
                   directory, how many files it holds
      --dry-run  run every check (missing files, holders) and print
                   'would trash PATH' for each item that would move,
                   moving nothing
      --plain    accepted for CLI parity (no TUI put browser on Windows)
      --json     print a JSON summary on stdout ({{trashed, failed}});
                   replaces -v output
      --in-use=WHEN  when another process has a file open (as the
                   Restart Manager reports it): warn (the default),
                   refuse, or ignore; refuse also refuses an item the
                   Restart Manager could not check in full, unless -f
                   is given
      --allow-permanent  let Windows delete for good an item its Recycle
                   Bin cannot take (no bin on the drive, the bin turned
                   off, or the item over the bin's cap); without it such
                   an item is refused and left in place
      --allow-cross-device  accepted for script parity; the Recycle Bin
                   is per drive and already keeps a cross-drive delete
      --trash-dir=PATH, --home-only
                 accepted for script parity; items always go to the
                   Recycle Bin of their drive
      --files-from=FILE  also trash the paths in FILE, one per line
                   (- reads stdin). Blank lines are skipped and a
                   trailing CR is ignored. Paths on the command line
                   go first. --inspect and --files-from=- both read
                   stdin
      --files0-from=FILE  NUL-separated paths, as find -print0 writes
                   them; the same as --files-from with -0
  -0, --zero       separate --files-from paths with NUL, as find
                   -print0 writes them. -0 clusters with other short
                   options. An error on its own
      --help     display this help and exit
      --version  output version information and exit
"
                    );
                    return 0;
                }
                "--version" => {
                    println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                a if a.starts_with('-') && a.len() > 1 => {
                    // Accept common rm flags as no-ops / best-effort for multi-call.
                    // `0` is -0, including inside -rf0, -0f and -f0.
                    if a.chars().all(|c| "rRfidv0".contains(c) || c == '-') {
                        if a.contains('f') {
                            force = true;
                            inspect = false;
                        }
                        if a.contains('v') {
                            verbose = true;
                        }
                        if a.contains('0') {
                            from_list.set_nul();
                        }
                        i += 1;
                        continue;
                    }
                    eprintln!("{prog}: unrecognized option '{a}'");
                    return 2;
                }
                a => files.push(crate::util::arg_path(a)),
            }
            i += 1;
        }
        if let Some(msg) = from_list.refuse_stdin_prompt(inspect) {
            return usage(msg);
        }
        match from_list.load() {
            Ok(extra) => files.extend(extra),
            Err(crate::path_list::FilesFromError::Usage(msg)) => return usage(msg),
            Err(e) => {
                eprintln!("{prog}: {}", e.message());
                return 1;
            }
        }
        let _ = plain;
        if pinned {
            eprintln!("{prog}: --trash-dir has no effect on Windows; using the Recycle Bin");
        }
        if files.is_empty() {
            if force {
                if json {
                    println!("{}", util::put_summary_json(&[], 0));
                }
                return 0;
            }
            eprintln!("{prog}: missing operand");
            eprintln!("Try '{prog} --help' for more information.");
            return 2;
        }
        // RTRASH_ALLOW_ROOTS: every operand in scope, or nothing moves.
        if let Some(code) = crate::allow_roots::refuse_outside(prog, &files) {
            return code;
        }
        let in_use = in_use.unwrap_or_else(|| in_use_default(prog));
        let snap =
            (in_use != "ignore").then(|| crate::holders::Snapshot::scan_under(&files, false));
        let mut status = 0;
        let mut failed = 0usize;
        let mut moved: Vec<PathBuf> = Vec::new();
        let mut found: Vec<(PathBuf, String, PathBuf)> = Vec::new();
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut restore_notes: Vec<(PathBuf, crate::du_git::RiskyGit)> = Vec::new();
        for f in &files {
            match crate::util::look(f) {
                crate::util::Look::There(_) => {}
                // -f ignores a missing file only, as rm does.
                crate::util::Look::Gone if force => continue,
                crate::util::Look::Gone => {
                    eprintln!(
                        "{prog}: cannot remove '{}': No such file or directory",
                        crate::util::err_path(&f)
                    );
                    status = status.max(1);
                    failed += 1;
                    continue;
                }
                crate::util::Look::Unreachable(e) => {
                    eprintln!("{prog}: cannot remove '{}': {e}", crate::util::err_path(&f));
                    status = status.max(1);
                    failed += 1;
                    continue;
                }
            }
            // Parent only: the final component is the operand, symlink included.
            // The handoff uses this path, not `f`, so a symlinked parent that
            // is retargeted cannot make the shell move a different item.
            let abs = super::operand_path(f);
            let seen = super::file_identity(&abs);
            if let Some(snap) = &snap {
                let probe = snap.probe(&abs);
                let holds = probe.holds;
                if !holds.is_empty() {
                    let who = crate::holders::describe(&holds);
                    if in_use == "refuse" {
                        eprintln!(
                            "{prog}: cannot trash '{}': in use by {who}",
                            crate::util::err_path(&f)
                        );
                        eprintln!("{prog}: use --in-use=warn to trash it anyway");
                        status = status.max(1);
                        failed += 1;
                        continue;
                    }
                    eprintln!(
                        "{prog}: warning: '{}' is in use by {who}",
                        crate::util::err_path(&f)
                    );
                } else if in_use == "refuse" {
                    if let Some(gap) = snap.gap_of(usize::from(probe.unchecked)) {
                        if !force {
                            eprintln!(
                                "{prog}: cannot trash '{}': it may be in use; {gap}",
                                crate::util::err_path(&f)
                            );
                            eprintln!("{prog}: use -f or --in-use=warn to trash it anyway");
                            status = status.max(1);
                            failed += 1;
                            continue;
                        }
                        eprintln!(
                            "{prog}: warning: '{}' may be in use; {gap}",
                            crate::util::err_path(&f)
                        );
                    }
                }
            }
            if inspect && !inspect_ok(prog, &abs) {
                continue;
            }
            if dry_run {
                // The question trash_delete asks before it moves: the shell
                // deletes for good, without a word, what the bin cannot take.
                let nuke = bin_cannot_take(&abs);
                if let (Some(why), false) = (&nuke, allow_permanent) {
                    eprintln!(
                        "{prog}: cannot trash '{}': {why}, so Windows would delete it for good",
                        crate::util::err_path(&f)
                    );
                    eprintln!("{prog}: use --allow-permanent to delete it for good");
                    status = status.max(1);
                    failed += 1;
                    continue;
                }
                let verb = if nuke.is_some() {
                    "would delete for good"
                } else {
                    "would trash"
                };
                crate::util::HumanOutput::new(json, !json || verbose)
                    .line(&format!("{verb} '{}'", abs.display()));
                continue;
            }
            let root = test_bin_root().or_else(|| bin_root_of(&abs));
            let bin = verbose.then(|| root.clone()).flatten();
            // After the prompt and the dry run, and again on the payload
            // once the move has succeeded.
            super::retarget_seam();
            let probed = repo_at(&abs);
            let was_dir = std::fs::symlink_metadata(&abs)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
            if super::identity_changed(seen, &abs) {
                eprintln!(
                    "{prog}: cannot trash '{}': it changed after it was checked",
                    crate::util::err_path(&abs)
                );
                status = status.max(1);
                failed += 1;
                continue;
            }
            // What the bin held for this path before the move, so the item
            // it made is told from an older one with the same deletion time.
            let before: PayloadFiles = super::list_items()
                .unwrap_or_default()
                .iter()
                .filter(|it| super::same_git_risk_path(&original_of(it), &abs))
                .map(|it| (it.id.clone(), crate::util::fingerprint(Path::new(&it.id))))
                .collect();
            match crate::allow_roots::trash_delete_as(&abs, allow_permanent) {
                // Gone for good: no bin to name, nothing to undo.
                Ok(false) => {
                    eprintln!(
                        "{prog}: warning: deleted '{}' for good",
                        crate::util::err_path(&f)
                    );
                }
                Err(e) if crate::allow_roots::would_delete_for_good(&e) => {
                    eprintln!("{prog}: cannot trash '{}': {e}", crate::util::err_path(&f));
                    eprintln!("{prog}: use --allow-permanent to delete it for good");
                    status = status.max(1);
                    failed += 1;
                }
                Ok(true) => {
                    crate::util::HumanOutput::new(json, verbose)
                        .line(&removed_line(&f.display().to_string(), bin.as_deref()));
                    // The same path the shell was given, which is what the
                    // bin records and what the warning names.
                    let kept = abs.clone();
                    let located = super::list_items().ok().and_then(|items| {
                        let items: Vec<TrashItem> = items
                            .into_iter()
                            .filter(|it| super::same_git_risk_path(&original_of(it), &kept))
                            .filter(|it| {
                                before.get(&it.id).is_none_or(|was| {
                                    *was != crate::util::fingerprint(Path::new(&it.id))
                                })
                            })
                            .collect();
                        let index = super::moved_item_index(
                            &items,
                            seen,
                            started,
                            |_| true,
                            |it| super::file_identity(Path::new(&it.id)),
                            |it| it.time_deleted,
                        );
                        index.and_then(|index| items.into_iter().nth(index))
                    });
                    found.push(trashed_as(&kept, located.as_ref()));
                    let after = located
                        .as_ref()
                        .and_then(|it| crate::du_git::risky_tree(Path::new(&it.id)));
                    let work = if was_dir && located.is_none() {
                        crate::du_git::union_work(probed, Some(crate::du_git::RiskyGit::unknown()))
                    } else {
                        crate::du_git::union_work(probed, after)
                    };
                    if let Some(work) = work {
                        restore_notes.push((kept.clone(), work));
                    }
                    if let Some(r) = root {
                        if !roots.contains(&r) {
                            roots.push(r);
                        }
                    }
                    moved.push(kept);
                }
                Err(e) => {
                    eprintln!(
                        "{prog}: cannot trash '{}': {}",
                        crate::util::err_path(&f),
                        err_msg(e)
                    );
                    status = status.max(1);
                    failed += 1;
                }
            }
        }
        if json {
            let items: Vec<(&Path, &str, &Path)> = found
                .iter()
                .map(|(o, n, d)| (o.as_path(), n.as_str(), d.as_path()))
                .collect();
            println!("{}", util::put_summary_json(&items, failed));
        }
        if !moved.is_empty() {
            // The restore hint is true only after last-put.txt is written.
            // `rtrash undo` does not restore the Recycle Bin.
            let recorded = match write_last_put(started, &moved) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!(
                        "{prog}: warning: the last-put record could not be written ({e}); \
                         restore the items from the Recycle Bin. \
                         `rtrash restore --batch=last` cannot see them yet",
                    );
                    false
                }
            };
            if !json {
                for (path, work) in &restore_notes {
                    eprintln!("{}", super::risky_put_line(prog, path, *work, recorded));
                }
            }
            if prune {
                prune_after_put(prog, &moved, json);
            }
        }
        // The Recycle Bin keeps items on their own volume, so a full volume
        // stays full. `--json` leaves this out, as FreeDesktop leaves out
        // its low-space and big-trash warnings.
        if !json {
            for r in &roots {
                let Ok(space) = crate::space::query(r) else {
                    continue;
                };
                let lows = space.lows(crate::space::WARN_FREE_PERCENT);
                if lows.is_empty() {
                    continue;
                }
                let what = format!("the Recycle Bin of {}", crate::util::err_path(r));
                let mut owned = bin_git_risks_for_root(r);
                super::merge_git_risks(
                    &mut owned,
                    restore_notes
                        .iter()
                        .filter(|(path, _)| same_volume(path, r))
                        .cloned(),
                );
                let risky: Vec<(&Path, crate::du_git::RiskyGit)> = owned
                    .iter()
                    .map(|(path, work)| (path.as_path(), *work))
                    .collect();
                if let Some(w) = crate::space::low_warning_for(&what, r, &risky) {
                    eprintln!("{prog}: warning: {w}");
                }
            }
        }
        status
    }

    /// True when `a` and `b` are on the same Windows volume.
    fn same_volume(a: &Path, b: &Path) -> bool {
        super::volume_key(a) != 0 && super::volume_key(a) == super::volume_key(b)
    }

    /// Risky git work at `abs`, when `abs` is a directory. The caller prints
    /// the undo line only after the move into the bin has succeeded.
    fn repo_at(abs: &Path) -> Option<crate::du_git::RiskyGit> {
        if !std::fs::symlink_metadata(abs).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        crate::du_git::risky_tree(abs)
    }

    /// Why a payload would not move: the processes that hold it open, named
    /// as put names them, when the error is a sharing or lock violation
    /// and the Restart Manager finds them; else the error itself.
    fn held_reason(payload: &Path, e: &io::Error) -> String {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        if matches!(e.raw_os_error(), Some(32 | 33)) {
            let snap = crate::holders::Snapshot::scan_under(&[payload.to_path_buf()], false);
            let holds = snap.under(payload);
            if !holds.is_empty() {
                return format!("in use by {}", crate::holders::describe(&holds));
            }
        }
        err_msg(e)
    }

    /// Test seam, in debug builds only: `RTRASH_TEST_BIN_ROOT=DIR` names
    /// DIR as the volume root of every put, so a test can pair it with
    /// `RTRASH_TEST_FS` and fake a short volume.
    fn test_bin_root() -> Option<PathBuf> {
        if !cfg!(debug_assertions) {
            return None;
        }
        std::env::var_os("RTRASH_TEST_BIN_ROOT").map(PathBuf::from)
    }

    /// `RTRASH_IN_USE`, else `policy.in_use`, else warn.
    fn in_use_default(prog: &str) -> String {
        let ok = |v: &str| matches!(v, "warn" | "refuse" | "ignore");
        if let Ok(v) = std::env::var("RTRASH_IN_USE") {
            if ok(&v) {
                return v;
            }
            eprintln!(
                "{prog}: warning: ignoring RTRASH_IN_USE='{v}' (want warn, refuse or ignore)"
            );
        }
        match crate::config::get().str("policy", "in_use") {
            Some(v) if ok(v) => v.to_string(),
            _ => "warn".to_string(),
        }
    }

    /// A moved path with its name and folder in the Recycle Bin, from the
    /// item the move made. The shell API does not return them from the move
    /// itself; empty strings when the item was not found.
    fn trashed_as(orig: &Path, item: Option<&TrashItem>) -> (PathBuf, String, PathBuf) {
        let (name, dir) = match item {
            Some(it) => {
                let id = PathBuf::from(&it.id);
                let name = id
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| it.name.to_string_lossy().into_owned());
                (name, id.parent().map(Path::to_path_buf).unwrap_or_default())
            }
            None => (String::new(), PathBuf::new()),
        };
        (orig.to_path_buf(), name, dir)
    }
    /// What Windows `list --sort` orders by, as on FreeDesktop.
    #[derive(Clone, Copy)]
    enum ListSort {
        Oldest,
        Newest,
        Size,
        Name,
        Path,
    }

    /// The current directory as given and as resolved, for --cwd-only.
    /// Empty when the directory cannot be read.
    fn cwd_forms() -> Vec<PathBuf> {
        match std::env::current_dir() {
            Ok(here) => dir_forms(&here),
            Err(_) => Vec::new(),
        }
    }

    /// A directory as given and as resolved, for --cwd-only and
    /// --directory: a volume mounted on a folder may resolve to its GUID
    /// path, which no original path starts with. A directory that is gone
    /// keeps only its absolute form.
    fn dir_forms(dir: &Path) -> Vec<PathBuf> {
        let abs = crate::util::absolute_keep_tail(dir);
        let mut dirs = vec![crate::util::plain_path(&abs)];
        if let Ok(c) = std::fs::canonicalize(dir) {
            dirs.push(crate::util::plain_path(&c));
        }
        dirs
    }

    /// The forms a PATH operand may take in a `$I` record: as given, and
    /// with its parent resolved. A short (8.3) name such as `RUNNER~1` in
    /// %TEMP% names the same folder as the long name the shell records,
    /// and the item itself is gone from there, so only the parent resolves.
    /// The last component is not resolved, so a junction or symlink there
    /// is not followed.
    fn path_forms(abs: &Path) -> Vec<PathBuf> {
        let parent = abs.parent().and_then(|p| std::fs::canonicalize(p).ok());
        super::forms_keeping_last(abs, parent.as_deref())
    }

    /// The canonical key of `path` when that path is a junction or symlink
    /// to a volume root, which a prefix would otherwise hide behind the
    /// link's own name.
    fn volume_root_key(path: &Path, mounts: &[(String, String)]) -> Option<String> {
        let canon = std::fs::canonicalize(path).ok()?;
        super::canonical_volume_key(&canon, mounts)
    }

    /// The value of --directory=DIR: absolute from here, or an error.
    fn directory_arg(v: &str) -> Result<PathBuf, String> {
        if v.is_empty() {
            return Err("--directory needs a non-empty DIR".into());
        }
        let d = crate::util::arg_path(v);
        Ok(crate::util::plain_path(&crate::util::absolute_keep_tail(
            &d,
        )))
    }

    pub fn list_run(prog: &str, args: &[String]) -> i32 {
        let mut matcher: Option<crate::budget::PathMatch> = None;
        let mut cwd_only = false;
        let mut directory: Option<PathBuf> = None;
        let mut last: Option<usize> = None;
        let mut depth = 0usize;
        let cfg = crate::config::get();
        let defaults = crate::config::list_defaults(prog, cfg);
        let mut sort = match defaults.sort {
            crate::config::ListSort::Oldest => ListSort::Oldest,
            crate::config::ListSort::Newest => ListSort::Newest,
            crate::config::ListSort::Size => ListSort::Size,
            crate::config::ListSort::Name => ListSort::Name,
            crate::config::ListSort::Path => ListSort::Path,
        };
        let mut reverse = defaults.reverse;
        let mut bad: Option<String> = None;
        let mut with_size = defaults.with_size || matches!(sort, ListSort::Size);
        let mut show_trash = false;
        let mut format: Option<Vec<crate::listfmt::FmtPart>> = None;
        let filters = parse_with_filters(prog, args, |arg| match arg {
            "--cwd-only" => {
                cwd_only = true;
                None
            }
            "--size" => {
                with_size = true;
                None
            }
            "--show-trashpath" => {
                show_trash = true;
                None
            }
            "--reverse" => {
                reverse = true;
                None
            }
            a if a.starts_with("--sort=") => match &a["--sort=".len()..] {
                "date" | "time" | "oldest" => {
                    sort = ListSort::Oldest;
                    None
                }
                "newest" => {
                    sort = ListSort::Newest;
                    None
                }
                "size" => {
                    sort = ListSort::Size;
                    with_size = true;
                    None
                }
                "name" => {
                    sort = ListSort::Name;
                    None
                }
                "path" => {
                    sort = ListSort::Path;
                    None
                }
                v => {
                    bad = Some(format!(
                        "invalid --sort '{v}' (oldest, newest, size, name or path)"
                    ));
                    Some(2)
                }
            },
            a if a.starts_with("--directory=") => match directory_arg(&a["--directory=".len()..]) {
                Ok(d) => {
                    directory = Some(d);
                    None
                }
                Err(e) => {
                    bad = Some(e);
                    Some(2)
                }
            },
            a if a.starts_with("--depth=") => match a["--depth=".len()..].parse::<usize>() {
                Ok(n) => {
                    depth = n;
                    None
                }
                Err(_) => {
                    bad = Some(format!(
                        "--depth needs a count of levels, not '{}'",
                        &a["--depth=".len()..]
                    ));
                    Some(2)
                }
            },
            a if a.starts_with("--last=") => match a["--last=".len()..].parse::<usize>() {
                Ok(n) => {
                    last = Some(n);
                    None
                }
                Err(_) => {
                    bad = Some(format!(
                        "--last needs a count of rows, not '{}'",
                        &a["--last=".len()..]
                    ));
                    Some(2)
                }
            },
            a if a.starts_with("--format=") => {
                match crate::listfmt::parse_format(&a["--format=".len()..]) {
                    Ok(f) => {
                        format = Some(f);
                        None
                    }
                    Err(e) => {
                        bad = Some(e);
                        Some(2)
                    }
                }
            }
            a if crate::budget::PathMatch::parse(a).is_some() => {
                match crate::budget::PathMatch::parse(a) {
                    Some(Ok(_)) if matcher.is_some() => {
                        bad = Some("give only one of --glob, --regex and --name".into())
                    }
                    Some(Ok(m)) => matcher = Some(m),
                    Some(Err(e)) => bad = Some(e),
                    None => {}
                }
                if bad.is_some() {
                    Some(2)
                } else {
                    None
                }
            }
            "--help" => {
                print!(
                    "\
Usage: {prog} [OPTION]...
List items in the Windows Recycle Bin (system trash).

      --older-than=DAYS only items deleted more than DAYS days ago
      --newer-than=DAYS only items deleted within the last DAYS days
      --larger-than=SIZE  only items over SIZE (500M, 1.5G, 64k)
      --smaller-than=SIZE only items under SIZE
      --glob=PATTERN  only items whose original path (PATTERN with a
                   separator) or file name matches a shell glob
      --regex=RE  only items whose original path matches RE
      --name=NAME  only items whose file name is NAME
      --cwd-only only items that came from the current directory or below
      --directory=DIR  only items that came from DIR or below it (DIR
                   need not exist any more)
      --sort=KEY order by oldest (default), newest, size (largest first; implies
                   --size), name (file name) or path (original path)
      --reverse  reverse the order
      --depth=N  under each deleted folder, show what it holds, N levels
                   down, indented (not with --format)
      --last=N   only the last N rows (after --sort and --reverse), like
                   tail -n: the N most recently deleted by default
      --size     add each item's size in the Recycle Bin
      --show-trashpath  under each row, show the item's file in the
                   Recycle Bin ($R...; not with --format)
      --format=TEMPLATE  print each item through TEMPLATE: {{date}} {{epoch}}
                   {{path}} {{name}} {{trash}} {{size}} {{id}} (bytes for
                   {{size}}); {{batch}} and {{owner}} print nothing here;
                   \\t \\n \\0 escapes
      --help     display this help and exit
      --version  output version information and exit

Note: --home-only / --trash-dir are FreeDesktop options and are ignored
on Windows (there is no FreeDesktop layout here).
"
                );
                Some(0)
            }
            "--version" => {
                println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                Some(0)
            }
            "--home-only" => None,
            a if a.starts_with("--trash-dir=") => None,
            a => {
                eprintln!("{prog}: unrecognized option '{a}'");
                Some(2)
            }
        });
        if let Some(e) = &bad {
            eprintln!("{prog}: {e}");
            return 2;
        }
        let filters = match filters {
            Ok(f) => f,
            Err(code) => return code,
        };
        if cwd_only && directory.is_some() {
            eprintln!("{prog}: give --cwd-only or --directory, not both");
            return 2;
        }
        if depth > 0 && format.is_some() {
            eprintln!("{prog}: --depth works on plain rows, not --format");
            return 2;
        }
        if show_trash && format.is_some() {
            eprintln!("{prog}: --show-trashpath works on plain rows, not --format");
            return 2;
        }
        let cwd = match &directory {
            Some(d) => Some(dir_forms(d)),
            None => cwd_only.then(cwd_forms),
        };
        let listed = super::bin_dirs()
            .map(|dirs| super::list_items_in(&dirs))
            .ok_or_else(|| io::Error::other("cannot read the user's SID"));
        match listed {
            Ok((items, skipped)) => {
                let items: Vec<TrashItem> = items
                    .into_iter()
                    .filter(|it| {
                        let o = original_of(it);
                        matcher.as_ref().is_none_or(|m| {
                            let stable = Path::new(&it.id)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let date = platform::epoch_to_iso_utc(it.time_deleted);
                            m.keeps_record(
                                &o,
                                &stable,
                                &date,
                                bin_root_of(Path::new(&it.id)).unwrap_or_default().as_path(),
                            )
                        }) && cwd
                            .as_ref()
                            .is_none_or(|dirs| dirs.iter().any(|d| o.starts_with(d)))
                    })
                    .collect();
                let mut items = filters.apply(items, |it| it.time_deleted, item_size);
                items.sort_by_key(|i| i.time_deleted);
                // Other keys sort stably, so ties keep the date order.
                match sort {
                    ListSort::Oldest => {}
                    ListSort::Newest => items.reverse(),
                    ListSort::Size => items.sort_by_cached_key(|i| std::cmp::Reverse(item_size(i))),
                    ListSort::Name => items.sort_by_cached_key(|i| {
                        original_of(i).file_name().map(|n| n.to_os_string())
                    }),
                    ListSort::Path => items.sort_by_cached_key(original_of),
                }
                if reverse {
                    items.reverse();
                }
                // --last keeps the tail of the listing, as tail -n would.
                if let Some(n) = last {
                    let cut = items.len().saturating_sub(n);
                    items.drain(..cut);
                }
                use std::io::Write;
                let mut out = std::io::BufWriter::new(std::io::stdout().lock());
                for it in items {
                    let date = platform::epoch_to_iso_utc(it.time_deleted);
                    let original = original_of(&it);
                    let res = if let Some(parts) = &format {
                        let id = Path::new(&it.id);
                        // The shell's display name drops known extensions;
                        // the original path keeps the real file name.
                        let name = original
                            .file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_else(|| it.name.to_string_lossy());
                        let stable = id
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let item_id = crate::filters::item_id(
                            &stable,
                            &date,
                            &bin_root_of(Path::new(&it.id)).unwrap_or_default(),
                        );
                        let row = crate::listfmt::FmtRow {
                            date: &date,
                            epoch: it.time_deleted,
                            path: &original,
                            name: &name,
                            trash: id.parent().unwrap_or(id),
                            batch: "",
                            size: Some(item_size(&it)),
                            owner: Some(""),
                            id: &item_id,
                        };
                        out.write_all(&crate::listfmt::render_format(parts, &row))
                    } else if with_size {
                        writeln!(
                            out,
                            "{} {:>10} {}",
                            date.replacen('T', " ", 1),
                            crate::util::format_bytes(item_size(&it)),
                            crate::util::term_path(&original)
                        )
                    } else {
                        writeln!(
                            out,
                            "{}",
                            platform::format_deletion_list_line(Some(&date), &original)
                        )
                    };
                    let payload = Path::new(&it.id);
                    let res = res
                        .and_then(|()| crate::listfmt::trash_line(&mut out, payload, show_trash))
                        .and_then(|()| write_tree(&mut out, payload, depth));
                    if res.is_err() {
                        return 0;
                    }
                }
                let _ = out.flush();
                drop(out);
                if let Some(hint) = super::unlisted_hint(prog, skipped) {
                    eprintln!("{hint}");
                }
                0
            }
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                1
            }
        }
    }

    pub fn empty_run(prog: &str, args: &[String]) -> i32 {
        let mut dry_run = false;
        let mut verbose = false;
        let mut json = false;
        let mut until: Option<(String, crate::reap::Floor)> = None;
        let mut max_size: Option<u64> = None;
        let mut policy = crate::budget::Policy::Oldest;
        let mut every = false;
        let mut paths = Vec::new();
        let mut age = AgeFilter::default();
        let mut no_more_opts = false;
        let mut i = 0usize;
        while i < args.len() {
            if !no_more_opts {
                match age.take(args, &mut i) {
                    // As on Linux, `empty` takes no --newer-than.
                    Some(_) if age.newer_than.is_some() => {
                        eprintln!("{prog}: unrecognized option '--newer-than'");
                        return 2;
                    }
                    Some(Ok(())) => {
                        i += 1;
                        continue;
                    }
                    Some(Err(e)) => {
                        eprintln!("{prog}: {e}");
                        return 2;
                    }
                    None => {}
                }
            }
            let arg = &args[i];
            i += 1;
            if no_more_opts || !arg.starts_with('-') {
                if arg.is_empty() {
                    eprintln!("{prog}: '' is not a path");
                    return 2;
                }
                match crate::filters::parse_age_secs(arg) {
                    Ok(d) => age.older_than = Some(d),
                    Err(_) => paths.push(arg.to_string()),
                }
                continue;
            }
            match arg.as_str() {
                "-n" | "--dry-run" => dry_run = true,
                "-v" | "--verbose" => verbose = true,
                "-f" | "--force" | "--plain" | "--home-only" | "--refuse-in-use" => {}
                "--json" => json = true,
                "--all" => every = true,
                a if a.starts_with("--max-count=") => {
                    match crate::permanent_guard::max_count_arg(a) {
                        Some(Ok(n)) => crate::permanent_guard::set_max_count(n),
                        _ => {
                            eprintln!(
                                "{prog}: --max-count takes a whole number of items, not '{a}'"
                            );
                            return 2;
                        }
                    }
                }
                a if a.starts_with("--max-size=") => {
                    match crate::filters::parse_size(&a["--max-size=".len()..]) {
                        Some(n) => max_size = Some(n),
                        None => {
                            eprintln!("{prog}: invalid SIZE in '{a}'");
                            return 2;
                        }
                    }
                }
                a if a.starts_with("--prune=") => {
                    match crate::budget::Policy::parse(&a["--prune=".len()..]) {
                        Some(p) => policy = p,
                        None => {
                            eprintln!("{prog}: --prune takes oldest or largest");
                            return 2;
                        }
                    }
                }
                a if a.starts_with("--until-free=") => {
                    let v = &a["--until-free=".len()..];
                    match crate::reap::Floor::parse(v) {
                        Some(f) => until = Some((v.to_string(), f)),
                        None => {
                            eprintln!("{prog}: invalid SPEC in '{a}' (a percent such as 10%, a size such as 20G)");
                            return 2;
                        }
                    }
                }
                "--help" => {
                    print!(
                        "\
Usage: {prog} [OPTION]... [DAYS | PATH]...
Permanently empty the Windows Recycle Bin (system trash).
With DAYS, only items deleted more than DAYS days ago, as on Linux.
A PATH removes only the items whose original path is that path,
exactly. A relative PATH is resolved from the current directory, and
a trailing slash is ignored. When nothing matches, longer paths that
start the same way are named and left in place. When two items have the
same original path, empty refuses; use rm --id=NAME for one or
rm --all-matches for all. A number or a duration is an age, not a path.

  -n, --dry-run  list what would be removed
  -v, --verbose  print each removed original path
      --older-than=AGE  same as DAYS; AGE may also be a duration such as
                   2h, 30m or 1d12h
      --until-free=SPEC  on each drive under SPEC free (a percent such as
                   10% or a size such as 20G), remove the oldest items of
                   its Recycle Bin until it is back at SPEC; exits 1 when
                   one stays short
      --max-size=SIZE  remove items until the Recycle Bins together fit
                   in SIZE, such as 500M or 10G; with DAYS, the age cut
                   runs first
      --prune=oldest|largest  which items --max-size removes first
                   (default oldest)
      --max-count=N  refuse, deleting nothing, when more than N items
                   would go (also RTRASH_MAX_PERMANENT)
      --refuse-in-use  accepted; Windows removal is unchanged
      --all      let an empty with no DAYS, --max-size or --until-free
                   remove items other puts left; without it such an
                   empty asks on a terminal and refuses elsewhere unless
                   every item came from the latest put
      --json     print a JSON summary ({{dry_run, removed, bytes, days,
                   older_than_secs, max_size}}; with --until-free, the
                   per-drive summary)
      --help     display this help and exit
      --version  output version information and exit

FreeDesktop --trash-dir pins do not apply to the Recycle Bin.
"
                    );
                    return 0;
                }
                "--version" => {
                    println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                a if a.starts_with("--trash-dir=") => {}
                "--" => no_more_opts = true,
                a => {
                    eprintln!("{prog}: unrecognized option '{a}'");
                    return 2;
                }
            }
        }
        if !paths.is_empty() && (until.is_some() || max_size.is_some()) {
            eprintln!("{prog}: a PATH takes no --until-free or --max-size");
            return 2;
        }
        if let Some((spec, floor)) = until {
            if age.older_than.is_some() || max_size.is_some() {
                eprintln!("{prog}: --until-free takes no DAYS or --max-size");
                return 2;
            }
            let roots: Vec<PathBuf> = bin_items().into_iter().map(|(b, _)| b).collect();
            return crate::reap::free_until(prog, &roots, &spec, floor, dry_run, verbose, json);
        }
        let all = match super::list_items() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                return 1;
            }
        };
        let keep = match crate::keep::Keep::load() {
            Ok(keep) => keep,
            Err(e) => {
                eprintln!("{prog}: cannot read keep file: {e}; refusing permanent deletion");
                return 1;
            }
        };
        let census: Vec<PathBuf> = all.iter().map(original_of).collect();
        let all: Vec<TrashItem> = if paths.is_empty() {
            all.into_iter()
                .filter(|it| {
                    let original = original_of(it);
                    if keep.protects(&original) {
                        eprintln!(
                            "{prog}: kept '{}' (listed in the keep file)",
                            crate::util::err_path(&original)
                        );
                        false
                    } else {
                        true
                    }
                })
                .collect()
        } else {
            all
        };
        // An empty of everything may take what other sessions or agents
        // put; it goes ahead alone only for the latest put's items.
        let have: Vec<PathBuf> = all.iter().map(original_of).collect();
        let wants = crate::orig_path::expand(&paths);
        let all: Vec<TrashItem> = if paths.is_empty() {
            all
        } else {
            all.into_iter()
                .filter(|it| crate::orig_path::selects(&wants, &original_of(it)))
                .collect()
        };
        if age.older_than.is_none() && max_size.is_none() && paths.is_empty() && !every && !dry_run
        {
            let rows: Vec<(PathBuf, i64)> = all
                .iter()
                .map(|it| (original_of(it), it.time_deleted))
                .collect();
            let (since, last) = last_put_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|t| crate::budget::parse_last_put(&t))
                .unwrap_or((i64::MAX, Vec::new()));
            let mounts = super::volume_mounts();
            let rows: Vec<(PathBuf, i64)> = rows
                .into_iter()
                .map(|(p, t)| (key_of(&p, &mounts), t))
                .collect();
            let last: Vec<PathBuf> = last.iter().map(|p| key_of(p, &mounts)).collect();
            let foreign = crate::budget::not_from_last_put(&rows, &last, since);
            if !crate::budget::guard_ok(prog, rows.len(), foreign) {
                return 2;
            }
        }
        // DAYS alone, or nothing, takes by age (everything without DAYS);
        // a budget then takes the oldest or largest of the rest.
        let age_pass = age.older_than.is_some() || max_size.is_none();
        let (mut items, rest): (Vec<TrashItem>, Vec<TrashItem>) = all
            .into_iter()
            .partition(|it| age_pass && age.keeps(Some(it.time_deleted)));
        if !paths.is_empty() {
            let kept: Vec<PathBuf> = items.iter().map(original_of).collect();
            crate::orig_path::hint(
                prog,
                &paths,
                &have,
                &kept,
                crate::orig_path::window(age.older_than.is_some(), false),
            );
            if items.is_empty() {
                if json {
                    println!(
                        "{}",
                        empty_summary_json(dry_run, 0, 0, age.older_than, max_size)
                    );
                }
                return crate::rm_match::no_matches(prog);
            }
        }
        if let Some(max) = max_size {
            let sized: Vec<(i64, u64)> = rest
                .iter()
                .map(|it| (it.time_deleted, recycled_size(Path::new(&it.id))))
                .collect();
            let largest = policy == crate::budget::Policy::Largest;
            for i in pick_budget(&sized, max, largest) {
                items.push(rest[i].clone());
            }
        }
        if !paths.is_empty() {
            let groups: Vec<Vec<String>> = paths
                .iter()
                .map(|path| crate::orig_path::forms(path))
                .collect();
            let keyed: Vec<(String, PathBuf)> = items
                .iter()
                .map(|it| {
                    let original = original_of(it);
                    (crate::orig_path::norm(&original), original)
                })
                .collect();
            if crate::rm_match::refuse_ambiguous_keys(prog, &groups, &keyed, false) {
                return 2;
            }
            let exact = crate::filters::Patterns::new(paths.clone(), crate::filters::Match::Exact)
                .expect("exact paths are valid patterns");
            let selected: Vec<PathBuf> = items.iter().map(original_of).collect();
            if crate::filters::selection_covers_scope(&exact, &selected, &census) {
                return 2;
            }
            items.retain(|it| {
                let original = original_of(it);
                if keep.protects(&original) {
                    eprintln!(
                        "{prog}: kept '{}' (listed in the keep file)",
                        crate::util::err_path(&original)
                    );
                    false
                } else {
                    true
                }
            });
            if items.is_empty() {
                if json {
                    println!(
                        "{}",
                        empty_summary_json(dry_run, 0, 0, age.older_than, max_size)
                    );
                }
                return 0;
            }
        }
        // The guard may have asked: act only on items still as listed.
        let items = if dry_run {
            items
        } else {
            rechecked(prog, items).0
        };
        let n = items.len() as u64;
        let summary = |bytes_of: &[TrashItem]| {
            let bytes = bytes_of
                .iter()
                .map(|it| recycled_size(Path::new(&it.id)))
                .sum();
            println!(
                "{}",
                empty_summary_json(dry_run, n, bytes, age.older_than, max_size)
            );
        };
        if dry_run {
            for it in &items {
                crate::util::HumanOutput::new(json, !json || verbose)
                    .line(&format!("would remove {}", original_of(it).display()));
            }
            if json {
                summary(&items);
                return i32::from(items.is_empty());
            }
            println!("{} item(s)", items.len());
            if items.is_empty() {
                eprintln!("{prog}: nothing would be permanently removed");
                return 1;
            }
            return 0;
        }
        if let Some(code) = crate::permanent_guard::check_count(prog, items.len() as u64) {
            return code;
        }
        for it in &items {
            crate::util::HumanOutput::new(json, verbose)
                .line(&format!("removed {}", original_of(it).display()));
        }
        // Sizes come from the records, so read them before the purge.
        if json {
            summary(&items);
        }
        if let Err(e) = crate::permanent_guard::gate_many(items.len() as u64) {
            eprintln!("{prog}: {e}");
            return 1;
        }
        match os_limited::purge_all(items) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{prog}: cannot empty Recycle Bin: {}", err_msg(e));
                1
            }
        }
    }

    /// `%LOCALAPPDATA%\\rtrash\\last-put.txt`, the record the empty guard
    /// reads.
    fn last_put_path() -> Option<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")?;
        Some(PathBuf::from(base).join("rtrash").join("last-put.txt"))
    }

    /// The Recycle Bin items the latest put moved, by the last-put record.
    fn last_put_items(prog: &str, items: &[TrashItem]) -> Result<Vec<TrashItem>, i32> {
        let Some((since, last)) = last_put_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| crate::budget::parse_last_put(&t))
        else {
            eprintln!("{prog}: no put run recorded");
            return Err(1);
        };
        let rows: Vec<(PathBuf, i64)> = items
            .iter()
            .map(|it| (original_of(it), it.time_deleted))
            .collect();
        let mounts = super::volume_mounts();
        let rows: Vec<(PathBuf, i64)> = rows
            .into_iter()
            .map(|(p, t)| (key_of(&p, &mounts), t))
            .collect();
        let want: Vec<PathBuf> = last.iter().map(|p| key_of(p, &mounts)).collect();
        let keep = crate::budget::from_last_put(&rows, &want, since);
        let picked: Vec<TrashItem> = keep.into_iter().map(|i| items[i].clone()).collect();
        if picked.is_empty() {
            eprintln!("{prog}: nothing from the latest put is left in the Recycle Bin");
            for p in &last {
                eprintln!(
                    "{prog}:   the latest put moved '{}'",
                    crate::util::err_path(&p)
                );
            }
            explain_no_match(prog, items, since);
            return Err(1);
        }
        if picked.len() < want.len() {
            eprintln!(
                "{prog}: only {} of the {} items from the latest put are left in the Recycle Bin",
                picked.len(),
                want.len()
            );
        }
        Ok(picked)
    }

    /// `path_key` as a path, for matching.
    fn key_of(p: &Path, mounts: &[(String, String)]) -> PathBuf {
        PathBuf::from(super::path_key(&p.to_string_lossy(), mounts))
    }

    /// When nothing matched: what the Recycle Bin holds, as each `$I`
    /// record names it, so a path form that does not compare shows up.
    fn explain_no_match(prog: &str, items: &[TrashItem], since: i64) {
        let mounts = super::volume_mounts();
        eprintln!("{prog}: the Recycle Bin holds {} items", items.len());
        for it in items.iter().filter(|it| it.time_deleted >= since) {
            let o = original_of(it);
            eprintln!(
                "{prog}:   original '{}' (compared as '{}', payload '{}')",
                crate::util::err_path(&o),
                crate::util::err_path(&key_of(&o, &mounts)),
                crate::util::err_path(&it.id)
            );
        }
    }

    fn write_last_put(since: i64, moved: &[PathBuf]) -> std::io::Result<()> {
        let Some(p) = last_put_path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "LOCALAPPDATA is unset",
            ));
        };
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let text = crate::budget::last_put_text(since, moved);
        crate::file_replace::write_own(&p, text.as_bytes())
    }

    /// With a trash budget (`RTRASH_MAX_SIZE` or `policy.max_size`), trim
    /// the Recycle Bins together back under it, never touching the items
    /// this put moved (matched by original path); they still count.
    fn prune_after_put(prog: &str, moved: &[PathBuf], quiet: bool) {
        let Some((max, policy, source)) = crate::budget::budget(prog) else {
            return;
        };
        let Ok(all) = super::list_items() else {
            return;
        };
        let mounts = super::volume_mounts();
        let norm = |p: &Path| {
            let resolved =
                crate::allow_roots::resolve(p).unwrap_or_else(|| crate::util::plain_path(p));
            key_of(&resolved, &mounts)
        };
        let keep = match crate::keep::Keep::load() {
            Ok(keep) => keep,
            Err(e) => {
                eprintln!("{prog}: cannot read keep file: {e}; refusing Recycle Bin retention");
                return;
            }
        };
        let rows: Vec<(PathBuf, i64, u64)> = all
            .iter()
            .map(|it| {
                (
                    norm(&original_of(it)),
                    it.time_deleted,
                    recycled_size(Path::new(&it.id)),
                )
            })
            .collect();
        let mut protected: Vec<PathBuf> = moved.iter().map(|p| norm(p)).collect();
        protected.extend(
            all.iter()
                .map(original_of)
                .filter(|original| keep.protects(original))
                .map(|original| norm(&original)),
        );
        let picked = crate::budget::trim_after_put(&rows, &protected, max, policy);
        if picked.is_empty() {
            return;
        }
        let n = picked.len() as u64;
        let chosen: Vec<TrashItem> = picked.iter().map(|&i| all[i].clone()).collect();
        if let Err(e) = crate::permanent_guard::gate_many(n) {
            if !quiet {
                eprintln!("{prog}: {e}");
            }
            return;
        }
        match os_limited::purge_all(chosen) {
            Ok(()) if !quiet => eprintln!(
                "{prog}: removed {} from the Recycle Bins to keep them under {} ({source})",
                crate::util::plural(n, "item", "items"),
                crate::util::format_bytes(max)
            ),
            Ok(()) => {}
            Err(e) => eprintln!("{prog}: cannot trim the Recycle Bin: {}", err_msg(e)),
        }
    }

    /// Purge the oldest items in the Recycle Bin of `drive` until `need`
    /// (bytes, files) goes, and return (items, bytes, files) taken.
    pub fn purge_oldest_on(
        prog: &str,
        at: &Path,
        need: (u64, u64),
        dry_run: bool,
        human: crate::util::HumanOutput,
    ) -> (u64, u64, u64) {
        let mut items: Vec<TrashItem> = match super::list_items() {
            Ok(all) => {
                let ids: Vec<PathBuf> = all.iter().map(|it| PathBuf::from(&it.id)).collect();
                on_volume(&ids, volume_key, volume_key(at))
                    .into_iter()
                    .map(|i| all[i].clone())
                    .collect()
            }
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                return (0, 0, 0);
            }
        };
        let keep = match crate::keep::Keep::load() {
            Ok(keep) => keep,
            Err(e) => {
                eprintln!("{prog}: cannot read keep file: {e}; refusing Recycle Bin purge");
                return (0, 0, 0);
            }
        };
        items.retain(|it| {
            let original = original_of(it);
            if keep.protects(&original) {
                eprintln!(
                    "{prog}: kept '{}' (listed in the keep file)",
                    crate::util::err_path(&original)
                );
                false
            } else {
                true
            }
        });
        let sized: Vec<(i64, u64, u64)> = items
            .iter()
            .map(|it| {
                let p = Path::new(&it.id);
                (it.time_deleted, recycled_size(p), tree_files(p))
            })
            .collect();
        let picked = pick_oldest(&sized, need);
        let (bytes, files) = picked
            .iter()
            .fold((0u64, 0u64), |(b, f), &i| (b + sized[i].1, f + sized[i].2));
        let chosen: Vec<TrashItem> = picked.iter().map(|&i| items[i].clone()).collect();
        for it in &chosen {
            let original = original_of(it);
            if dry_run {
                human.line(&format!("would remove {}", original.display()));
            } else {
                human.line(&format!("removed {}", original.display()));
            }
        }
        let n = chosen.len() as u64;
        if !dry_run && n > 0 {
            if let Err(e) = crate::permanent_guard::gate_many(n) {
                eprintln!("{prog}: {e}");
                return (0, 0, 0);
            }
            if let Err(e) = os_limited::purge_all(chosen) {
                eprintln!("{prog}: cannot empty Recycle Bin: {}", err_msg(e));
                return (0, 0, 0);
            }
        }
        (n, bytes, files)
    }

    /// Every item, grouped by the Recycle Bin (`X:\\$Recycle.Bin`) of its
    /// drive, in drive order.
    pub fn bin_items() -> Vec<(PathBuf, Vec<BinStat>)> {
        let mut out: Vec<(PathBuf, Vec<BinStat>)> = Vec::new();
        for it in super::list_items().unwrap_or_default() {
            let p = Path::new(&it.id);
            let Some(drive) = bin_root_of(p) else {
                continue;
            };
            let bin = drive.join("$Recycle.Bin");
            let item = BinStat {
                name: it.name.to_string_lossy().into_owned(),
                original: original_of(&it),
                epoch: it.time_deleted,
                bytes: recycled_size(p),
                files: tree_files(p),
            };
            match out.iter_mut().find(|(b, _)| *b == bin) {
                Some((_, v)) => v.push(item),
                None => out.push((bin, vec![item])),
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn restore_run(prog: &str, args: &[String]) -> i32 {
        let joined = match crate::filters::join_spaced(args) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{prog}: {e}");
                return 2;
            }
        };
        let args = &joined[..];
        let mut conflict = Conflict::Refuse;
        let mut json = false;
        let mut plain = false;
        let mut newest_first: Option<bool> = None;
        let mut target: Option<PathBuf> = None;
        let mut last_run = false;
        let mut dry_run = false;
        let mut matcher: Option<crate::budget::PathMatch> = None;
        // `--match=KIND`: the PATH operand is a pattern of that kind.
        let mut kind: Option<crate::filters::Match> = None;
        let mut operand: Option<String> = None;
        let mut latest = false;
        let mut all = false;
        let mut to: Option<PathBuf> = None;
        let mut sort: Option<TableSort> = None;
        let mut cwd_only = false;
        let mut directory: Option<PathBuf> = None;
        // Run as trash-restore, scope to the current directory as trash-cli does.
        let trash_cli = prog == "trash-restore";
        let mut age = crate::filters::AgeFilter::default();
        let mut size = crate::filters::SizeFilter::default();
        for arg in args {
            match arg.as_str() {
                "-f" | "--force" => conflict = Conflict::Overwrite,
                a if a.starts_with("--older-than=") || a.starts_with("--newer-than=") => {
                    let (name, value) = a.split_once('=').unwrap_or((a, ""));
                    match crate::filters::parse_age_secs(value) {
                        Ok(d) if name == "--older-than" => age.older_than = Some(d),
                        Ok(d) => age.newer_than = Some(d),
                        Err(e) => {
                            eprintln!("{prog}: {e}");
                            return 2;
                        }
                    }
                }
                a if a.starts_with("--larger-than=") || a.starts_with("--smaller-than=") => {
                    let (name, value) = a.split_once('=').unwrap_or((a, ""));
                    let Some(n) = crate::filters::parse_size(value) else {
                        eprintln!("{prog}: invalid size '{value}' for {name}");
                        return 2;
                    };
                    if name == "--larger-than" {
                        size.larger_than = Some(n);
                    } else {
                        size.smaller_than = Some(n);
                    }
                }
                "--latest" => latest = true,
                "--all" => all = true,
                a if a.starts_with("--to=") => {
                    let d = &a["--to=".len()..];
                    if d.is_empty() {
                        eprintln!("{prog}: --to needs a non-empty DIR");
                        return 2;
                    }
                    let d = crate::util::arg_path(d);
                    // A relative --to counts from here, as the shell would.
                    to = Some(crate::util::plain_path(
                        &std::path::absolute(&d).unwrap_or(d),
                    ));
                }
                a if crate::budget::PathMatch::parse(a).is_some() => {
                    match crate::budget::PathMatch::parse(a) {
                        Some(Ok(_)) if matcher.is_some() => {
                            eprintln!("{prog}: give only one of --name, --glob and --regex");
                            return 2;
                        }
                        Some(Ok(m)) => matcher = Some(m),
                        Some(Err(e)) => {
                            eprintln!("{prog}: {e}");
                            return 2;
                        }
                        None => {}
                    }
                }
                "-n" | "--dry-run" => {
                    dry_run = true;
                    plain = true;
                }
                "--json" => {
                    json = true;
                    plain = true;
                }
                a if a.starts_with("--match=") || a.starts_with("-m=") => {
                    match crate::filters::match_arg(a) {
                        Some(Ok(k)) => kind = Some(k),
                        Some(Err(e)) => {
                            eprintln!("{prog}: {e}");
                            return 2;
                        }
                        None => {}
                    }
                }
                a if a.starts_with("--conflict=") => {
                    let v = &a["--conflict=".len()..];
                    match Conflict::parse(v) {
                        Some(c) => conflict = c,
                        None => {
                            eprintln!(
                                "{prog}: invalid --conflict '{v}' (refuse, overwrite, rename or skip)"
                            );
                            return 2;
                        }
                    }
                }
                "--batch=last" => last_run = true,
                a if a.starts_with("--batch=") => {
                    eprintln!(
                        "{prog}: the Recycle Bin keeps only the latest put run; use --batch=last"
                    );
                    return 2;
                }
                "--cwd-only" => {
                    cwd_only = true;
                    plain = true;
                }
                a if a.starts_with("--directory=") => {
                    match directory_arg(&a["--directory=".len()..]) {
                        Ok(d) => directory = Some(d),
                        Err(e) => {
                            eprintln!("{prog}: {e}");
                            return 2;
                        }
                    }
                    plain = true;
                }
                "--plain" | "--home-only" => plain = true,
                a if a.starts_with("--sort=") => match &a["--sort=".len()..] {
                    "date" | "oldest" => sort = Some(TableSort::Oldest),
                    "newest" => sort = Some(TableSort::Newest),
                    "size" => sort = Some(TableSort::Size),
                    "path" => sort = Some(TableSort::Path),
                    "none" => sort = Some(TableSort::None),
                    v => {
                        eprintln!(
                            "{prog}: invalid --sort '{v}' (newest, oldest, size, path or none; \
                             date is an alias of oldest)"
                        );
                        return 2;
                    }
                },
                "--newest-first" => newest_first = Some(true),
                "--oldest-first" => newest_first = Some(false),
                "--no-space-check" => crate::space::skip_check(true),
                "--help" => {
                    print!(
                        "\
Usage: {prog} [OPTION]... [PATH]
Restore an item from the Windows Recycle Bin to its original location.

With PATH, restore the item whose original path equals PATH.
--name, --glob and --regex match many items at once. When several items
match, --latest restores the most recently deleted one and --all restores
every one, both without asking.
Without PATH, print a numbered list and read an index from stdin.

  -f, --force   overwrite when the destination exists (best-effort)
      --conflict=POLICY  when the destination exists: refuse (default),
                overwrite, rename (restore next to it as NAME.1.EXT)
                or skip
      --name=NAME  match items whose file name is NAME
      --glob=PATTERN  match items whose original path (PATTERN with a
                separator) or file name matches a shell glob
      --regex=RE  match items whose original path matches RE
  -m, --match=KIND  read PATH as a pattern of KIND, as trashy's -m does:
                glob, regex, substring, exact (the whole original path) or
                id (the {{id}} from `list --format`, the trash name,
                deletion date and trash root)
      --to=DIR  restore into DIR, keeping each item's file name
      --older-than=AGE  only items deleted more than AGE ago; AGE is DAYS
                or a duration such as 2h, 30m or 1d12h
      --newer-than=AGE  only items deleted within the last AGE
      --larger-than=SIZE  only items over SIZE (500M, 1.5G, 64k)
      --smaller-than=SIZE  only items under SIZE
      --latest  of several matches, restore the most recently deleted
      --all     of several matches, restore every one
      --plain   numbered selection instead of the browser
  -n, --dry-run show where each chosen item would go and change nothing
      --json    print {{restored, failed, skipped}} as JSON on stdout;
                implies --plain, and the numbered list goes to stderr
      --cwd-only  without PATH or a match, only items deleted from the
                current directory or below (implies --plain)
      --directory=DIR  as --cwd-only, for items deleted from under DIR;
                DIR need not exist any more (implies --plain)
      --sort=ORDER  numbered list order: oldest (default; the newest
                row sits next to the prompt), newest, size (largest
                first), path (original path) or none (as read).
                trash-restore accepts date as an alias of oldest
      --newest-first  list the most recently deleted item first
                (browser default; numbered list index 0)
      --oldest-first  list the oldest deleted item first
                (numbered list default)
      --batch=last  restore every item the latest put moved, by the
                record put keeps in %LOCALAPPDATA%\\rtrash
      --no-space-check  restore onto another drive even when it would
                leave less than 5% (or RTRASH_MIN_FREE) free
      --help    display this help and exit
      --version output version information and exit
"
                    );
                    return 0;
                }
                "--version" => {
                    println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                a if a.starts_with("--trash-dir=") => {}
                a if a.starts_with('-') && a.len() > 1 => {
                    eprintln!("{prog}: unrecognized option '{a}'");
                    return 2;
                }
                a => {
                    if target.is_some() {
                        eprintln!("{prog}: only one PATH may be given");
                        return 2;
                    }
                    operand = Some(a.to_string());
                    target = Some(crate::util::arg_path(a));
                }
            }
        }
        if let Some(k) = kind {
            let Some(pat) = operand.as_deref() else {
                eprintln!("{prog}: --match needs a PATTERN");
                return 2;
            };
            if matcher.is_some() {
                eprintln!(
                    "{prog}: give --match with a PATTERN or a --name, --glob or --regex match"
                );
                return 2;
            }
            match crate::budget::PathMatch::of_kind(k, pat) {
                Ok(m) => matcher = Some(m),
                Err(e) => {
                    eprintln!("{prog}: {e}");
                    return 2;
                }
            }
            target = None;
        }
        if latest && all {
            eprintln!("{prog}: give --latest or --all, not both");
            return 2;
        }
        if let Err(e) = size.check() {
            eprintln!("{prog}: {e}");
            return 2;
        }
        if cwd_only && directory.is_some() {
            eprintln!("{prog}: give --cwd-only or --directory, not both");
            return 2;
        }
        if target.is_some() && matcher.is_some() {
            eprintln!("{prog}: give PATH or a --name, --glob or --regex match, not both");
            return 2;
        }
        if let Some(d) = &to {
            if !d.is_dir() {
                eprintln!(
                    "{prog}: --to: '{}' is not a directory",
                    crate::util::err_path(&d)
                );
                return 2;
            }
        }
        let mut opts = RestoreOpts {
            conflict,
            json,
            dry_run,
            to: to.clone(),
            seen: PayloadFiles::new(),
        };
        let mut items = match super::list_items() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                return 1;
            }
        };
        // --older-than and --newer-than, as list reads them.
        if age.is_set() {
            let now = crate::util::now_epoch();
            items.retain(|i| age.keeps_at(Some(i.time_deleted), now));
        }
        // --larger-than and --smaller-than; only the items left get sized.
        if size.is_set() {
            items.retain(|i| size.keeps(item_size(i)));
        }
        // The `$R` files as listed: restore moves only these.
        if !dry_run {
            opts.seen = payload_files(&items);
        }
        if last_run {
            if target.is_some() {
                eprintln!("{prog}: give PATH or --batch=last, not both");
                return 2;
            }
            return match last_put_items(prog, &items) {
                Ok(run) => restore_one(prog, run, &opts),
                Err(c) => c,
            };
        }
        let mut matches: Vec<TrashItem> = match &target {
            Some(t) => {
                let mounts = super::volume_mounts();
                let abs = crate::util::absolute_keep_tail(t);
                let abs = crate::util::plain_path(&abs);
                let want: Vec<PathBuf> = path_forms(&abs)
                    .iter()
                    .map(|p| key_of(p, &mounts))
                    .collect();
                // trash-restore takes PATH as a scope, as trash-cli does:
                // the item there and everything trashed from under it.
                let scope = if trash_cli {
                    dir_forms(&abs)
                } else {
                    Vec::new()
                };
                let matched: Vec<TrashItem> = items
                    .iter()
                    .filter(|i| {
                        let o = original_of(i);
                        want.contains(&key_of(&o, &mounts))
                            || scope.iter().any(|d| o.starts_with(d))
                    })
                    .cloned()
                    .collect();
                if matched.is_empty() {
                    eprintln!("{prog}: no trashed files match");
                    if json {
                        println!("{}", restore_json(&[], 0, 0, dry_run));
                    }
                    if std::env::var_os("RTRASH_DEBUG").is_some() {
                        for w in &want {
                            eprintln!("{prog}:   wanted '{}'", crate::util::err_path(&w));
                        }
                        explain_no_match(prog, &items, i64::MIN);
                    }
                    return 1;
                }
                matched
            }
            None => match &matcher {
                Some(m) => items
                    .into_iter()
                    .filter(|i| {
                        let stable = Path::new(&i.id)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let date = platform::epoch_to_iso_utc(i.time_deleted);
                        m.keeps_record(
                            &original_of(i),
                            &stable,
                            &date,
                            bin_root_of(Path::new(&i.id)).unwrap_or_default().as_path(),
                        )
                    })
                    .collect(),
                // Without PATH or a match, --cwd-only keeps the items that
                // came from here or below, as on FreeDesktop.
                // The directory as given and as resolved both count, since
                // a volume mounted on a folder may resolve to its GUID path.
                None if cwd_only || trash_cli || directory.is_some() => {
                    let dirs = match &directory {
                        Some(d) => dir_forms(d),
                        None => cwd_forms(),
                    };
                    if dirs.is_empty() {
                        eprintln!("{prog}: cannot read the current directory");
                        return 1;
                    }
                    items
                        .into_iter()
                        .filter(|i| {
                            let o = original_of(i);
                            dirs.iter().any(|d| o.starts_with(d))
                        })
                        .collect()
                }
                None => items,
            },
        };
        if matches.is_empty() && trash_cli && target.is_none() && matcher.is_none() {
            let cwd = std::env::current_dir().unwrap_or_default();
            println!(
                "No files trashed from current dir ('{}')",
                crate::util::term_path(&cwd)
            );
            return 1;
        }
        if matches.is_empty() {
            eprintln!("{prog}: no trashed files match");
            if json {
                println!("{}", restore_json(&[], 0, 0, dry_run));
            }
            return 1;
        }
        let as_read = (sort == Some(TableSort::None)).then(|| matches.clone());
        matches.sort_by_key(|it| it.time_deleted);
        if latest {
            let newest = matches.pop().into_iter().collect();
            return restore_one(prog, newest, &opts);
        }
        // trash-cli asks even when one item matches.
        if all || (matches.len() == 1 && !trash_cli) {
            return restore_one(prog, matches, &opts);
        }
        #[cfg(feature = "tui")]
        if !plain && to.is_none() && util::stdin_is_tty() {
            let newest = apply_tui_order(&mut matches, newest_first, sort);
            let items: Vec<BinItem> = matches.into_iter().map(BinItem::new).collect();
            let refs: Vec<&BinItem> = items.iter().collect();
            return crate::restore_tui::run(prog, refs, conflict == Conflict::Overwrite, newest);
        }
        match sort {
            Some(TableSort::Path) => matches.sort_by_key(original_of),
            // Largest first; matches are oldest first, so ties keep that.
            Some(TableSort::Size) => {
                matches.sort_by_cached_key(|i| std::cmp::Reverse(item_size(i)));
            }
            Some(TableSort::None) => matches = as_read.unwrap_or(matches),
            Some(TableSort::Oldest) => {}
            Some(TableSort::Newest) => matches.reverse(),
            None => {
                // Oldest first, so the newest row sits next to the index
                // prompt. The browser above keeps newest first. An explicit
                // --newest-first puts that row at index 0.
                let newest = newest_first.unwrap_or(false);
                if newest {
                    matches.reverse();
                }
            }
        }
        let _ = plain;
        // Numbered pick.
        for (i, it) in matches.iter().enumerate() {
            // trash-cli shows the deletion time in local time.
            let date = if trash_cli {
                platform::epoch_to_local(it.time_deleted)
            } else {
                platform::epoch_to_iso_utc(it.time_deleted)
            };
            // trash-cli prints `   0 2026-01-02 03:04:05 PATH`: a width-4
            // index and one space between the columns.
            let row = if trash_cli {
                format!(
                    "{i:4} {}",
                    platform::format_deletion_list_line(
                        Some(&date.replacen('T', " ", 1)),
                        &original_of(it)
                    )
                )
            } else {
                format!(
                    "  {i} {}",
                    platform::format_deletion_list_line(Some(&date), &original_of(it))
                )
            };
            // Keep stdout for the JSON summary.
            if json {
                eprintln!("{row}");
            } else {
                println!("{row}");
            }
        }
        let ask = if trash_cli {
            "What file to restore"
        } else {
            "What to restore"
        };
        // A piped answer gets no prompt, as on FreeDesktop.
        if util::stdin_is_tty() {
            eprint!("{ask} [0..{}]: ", matches.len() - 1);
        }
        let Ok(line) = crate::answer::read_reply() else {
            return 1;
        };
        if line.trim().is_empty() && trash_cli {
            println!("No files were restored");
            return 0;
        }
        if line.trim().is_empty() {
            eprintln!(
                "{prog}: {} matches; provide an index 0..{} on stdin",
                matches.len(),
                matches.len() - 1
            );
            return 1;
        }
        // A pick like `0-2,4`, as on FreeDesktop.
        let picked = match crate::util::parse_selection(&line, matches.len()) {
            Ok(idx) => idx.into_iter().map(|i| matches[i].clone()).collect(),
            Err(e) => {
                eprintln!("{prog}: invalid selection: {e}");
                return 1;
            }
        };
        restore_one(prog, picked, &opts)
    }

    /// A Recycle Bin item as the restore browser sees it.
    #[cfg(feature = "tui")]
    pub struct BinItem {
        item: TrashItem,
        original: PathBuf,
        date: String,
        payload: Option<crate::util::Fingerprint>,
    }

    #[cfg(feature = "tui")]
    impl BinItem {
        pub fn new(item: TrashItem) -> Self {
            let original = original_of(&item);
            let date = platform::epoch_to_iso_utc(item.time_deleted);
            let payload = crate::util::fingerprint(Path::new(&item.id));
            Self {
                item,
                original,
                date,
                payload,
            }
        }
    }

    #[cfg(feature = "tui")]
    impl crate::restore_tui::TuiItem for BinItem {
        fn original(&self) -> &Path {
            &self.original
        }
        fn date(&self) -> Option<&str> {
            Some(&self.date)
        }
        fn restore(&self, force: bool) -> Result<(PathBuf, Vec<String>), String> {
            let dest = &self.original;
            // Another item may have taken the payload's name since the scan.
            super::recheck_item(&self.item).map_err(|s| s.reason(&dest.to_string_lossy()))?;
            let payload = Path::new(&self.item.id);
            crate::util::replace_payload_seam(payload);
            if self.payload != crate::util::fingerprint(payload) {
                return Err(format!(
                    "'{}' changed in the Recycle Bin after it was read; left as it is",
                    dest.display()
                ));
            }
            if crate::util::is_there(dest) {
                if !force {
                    return Err(format!(
                        "refusing to overwrite '{}' (use -f)",
                        dest.display()
                    ));
                }
                restore_overwrite(&self.item, self.payload, dest)?;
                return Ok((dest.clone(), Vec::new()));
            }
            super::restore_payload(payload, dest)
                .map(|()| (dest.clone(), Vec::new()))
                .map_err(|e| format!("restore failed: {e}"))
        }
    }

    /// When a restore finds its destination taken, as on FreeDesktop.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Conflict {
        Refuse,
        Overwrite,
        Rename,
        Skip,
    }

    impl Conflict {
        fn parse(s: &str) -> Option<Self> {
            Some(match s {
                "refuse" => Conflict::Refuse,
                "overwrite" => Conflict::Overwrite,
                "rename" => Conflict::Rename,
                "skip" => Conflict::Skip,
                _ => return None,
            })
        }
    }

    /// `--sort`: the numbered list order, as trash-cli's trash-restore
    /// takes it.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TableSort {
        Oldest,
        Newest,
        Size,
        Path,
        None,
    }

    #[cfg(any(feature = "tui", test))]
    fn tui_newest_first(newest_first: Option<bool>, _sort: Option<TableSort>) -> bool {
        newest_first.unwrap_or(true)
    }

    #[cfg(any(feature = "tui", test))]
    fn apply_tui_order<T>(
        rows: &mut [T],
        newest_first: Option<bool>,
        sort: Option<TableSort>,
    ) -> bool {
        // The TUI order follows only --newest-first/--oldest-first.
        let newest = tui_newest_first(newest_first, sort);
        if newest {
            rows.reverse();
        }
        newest
    }

    struct RestoreOpts {
        conflict: Conflict,
        json: bool,
        dry_run: bool,
        /// `--to=DIR`, absolute: restore there, keeping each file name.
        to: Option<PathBuf>,
        /// The `$R` file of each listed item when it was listed.
        seen: PayloadFiles,
    }

    /// The first `STEM.N.EXT` (or `NAME.N`) next to `dest` that is free.
    fn free_name(dest: &Path) -> PathBuf {
        let parent = dest.parent().unwrap_or(Path::new(""));
        let stem = dest.file_stem().unwrap_or_default().to_string_lossy();
        let ext = dest.extension().map(|e| e.to_string_lossy());
        (1u64..)
            .map(|n| {
                let name = match &ext {
                    Some(x) => format!("{stem}.{n}.{x}"),
                    None => format!("{stem}.{n}"),
                };
                parent.join(name)
            })
            .find(|p| crate::util::is_gone(p))
            .unwrap_or_else(|| dest.to_path_buf())
    }

    fn hidden_restore_name(parent: &Path, name: &std::ffi::OsStr, role: &str) -> PathBuf {
        let pid = std::process::id();
        (0u32..)
            .map(|n| {
                let suffix = if n == 0 {
                    String::new()
                } else {
                    format!("-{n}")
                };
                parent.join(format!(
                    ".rtrash-{role}-{pid}{suffix}-{}",
                    name.to_string_lossy()
                ))
            })
            .find(|path| crate::util::is_gone(path))
            .unwrap_or_else(|| parent.join(format!(".rtrash-{role}-{pid}")))
    }

    fn put_staged_back(why: String, staged: &Path, payload: &Path) -> String {
        match super::move_payload(staged, payload) {
            Ok(()) => format!("{why}; the item stays in the Recycle Bin"),
            Err(e) => format!(
                "{why}; the item is now at '{}', since it could not go back to '{}': {e}",
                staged.display(),
                payload.display()
            ),
        }
    }

    /// Move the selected payload out of its public `$R` name before replacing
    /// an existing destination. The old destination is renamed aside until
    /// the staged payload is in place, so a failed swap can put both back.
    fn restore_overwrite(
        it: &TrashItem,
        expected: Option<crate::util::Fingerprint>,
        dest: &Path,
    ) -> Result<(), String> {
        crate::allow_roots::check(dest).map_err(|e| e.to_string())?;
        if let Err(e) = crate::permanent_guard::gate() {
            return Err(format!("cannot replace '{}': {e}", dest.display()));
        }
        let payload = Path::new(&it.id);
        let parent = dest
            .parent()
            .ok_or_else(|| format!("'{}' has no parent", dest.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create '{}': {e}", parent.display()))?;
        let payload_parent = payload
            .parent()
            .ok_or_else(|| format!("'{}' has no parent", payload.display()))?;
        let name = payload.file_name().unwrap_or_default();
        let bin_stage = hidden_restore_name(payload_parent, name, "bin-stage");

        crate::util::replace_payload_after_overwrite_seam(payload);
        std::fs::rename(payload, &bin_stage)
            .map_err(|e| format!("cannot stage '{}': {e}", payload.display()))?;
        if expected != crate::util::fingerprint(&bin_stage) {
            return Err(put_staged_back(
                format!(
                    "'{}' changed in the Recycle Bin before it could be staged",
                    payload.display()
                ),
                &bin_stage,
                payload,
            ));
        }
        if let Err(stale) = super::recheck_item_record(it) {
            return Err(put_staged_back(
                stale.reason(&original_of(it).to_string_lossy()),
                &bin_stage,
                payload,
            ));
        }

        let dest_stage = hidden_restore_name(parent, name, "restore-stage");
        if let Err(e) = super::move_payload(&bin_stage, &dest_stage) {
            return Err(put_staged_back(
                format!("cannot move the payload to '{}': {e}", dest_stage.display()),
                &bin_stage,
                payload,
            ));
        }
        let staged = crate::util::fingerprint(&dest_stage);
        if !matches!((expected, staged), (Some(a), Some(b)) if a.matches_move(b)) {
            return Err(put_staged_back(
                "the staged payload changed before the destination swap".to_string(),
                &dest_stage,
                payload,
            ));
        }

        let backup = hidden_restore_name(parent, dest.file_name().unwrap_or_default(), "backup");
        if let Err(e) = std::fs::rename(dest, &backup) {
            return Err(put_staged_back(
                format!("cannot stage existing '{}': {e}", dest.display()),
                &dest_stage,
                payload,
            ));
        }
        let block_swap = cfg!(debug_assertions)
            && std::env::var_os("RTRASH_TEST_BLOCK_RESTORE_SWAP").as_deref()
                == Some(dest.as_os_str());
        let swapped = if block_swap {
            Err(std::io::Error::other("injected destination swap failure"))
        } else {
            std::fs::rename(&dest_stage, dest)
        };
        if let Err(e) = swapped {
            let restore_dest = std::fs::rename(&backup, dest);
            let why = match restore_dest {
                Ok(()) => format!("cannot place restored file at '{}': {e}", dest.display()),
                Err(back) => format!(
                    "cannot place restored file at '{}': {e}; cannot put its old value back: \
                     {back}",
                    dest.display()
                ),
            };
            return Err(put_staged_back(why, &dest_stage, payload));
        }
        if let Err(e) = crate::win_recycle::remove_forcing(&backup) {
            let staged_again = std::fs::rename(dest, &dest_stage);
            let restored_dest = std::fs::rename(&backup, dest);
            let why = format!(
                "cannot remove staged old destination '{}': {e}",
                backup.display()
            );
            if staged_again.is_ok() && restored_dest.is_ok() {
                return Err(put_staged_back(why, &dest_stage, payload));
            }
            return Err(format!(
                "{why}; rollback failed (new destination: {staged_again:?}, old destination: \
                 {restored_dest:?})"
            ));
        }
        super::remove_index(payload).map_err(|e| {
            format!(
                "restored '{}' but cannot remove its record: {e}",
                dest.display()
            )
        })
    }

    /// `{restored, failed, skipped}` as the FreeDesktop restore prints it,
    /// with `"dry_run":true` first for a dry run.
    fn restore_json(
        done: &[(PathBuf, PathBuf)],
        failed: usize,
        skipped: usize,
        dry: bool,
    ) -> String {
        let rows: Vec<String> = done
            .iter()
            .map(|(orig, dest)| {
                format!(
                    "{{\"original\":\"{}\",\"restored_to\":\"{}\"}}",
                    util::json_escape(&orig.to_string_lossy()),
                    util::json_escape(&dest.to_string_lossy())
                )
            })
            .collect();
        let head = if dry { "\"dry_run\":true," } else { "" };
        format!(
            "{{{head}\"restored\":[{}],\"failed\":{failed},\"skipped\":{skipped}}}",
            rows.join(",")
        )
    }

    /// Restore `items` under `o`: each taken destination is refused,
    /// overwritten, renamed or skipped by itself, as on FreeDesktop. A dry
    /// run says what each would do and moves nothing.
    fn restore_one(prog: &str, items: Vec<TrashItem>, o: &RestoreOpts) -> i32 {
        // A line for the user: stderr when stdout carries the JSON.
        let say = |line: String| {
            if o.json {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
        };
        let mut plan: Vec<(&TrashItem, PathBuf, PathBuf)> = Vec::new();
        let (mut failed, mut skipped) = (0usize, 0usize);
        for it in &items {
            let orig = original_of(it);
            let base = match (&o.to, orig.file_name()) {
                (Some(dir), Some(name)) => dir.join(name),
                (Some(_), None) => {
                    eprintln!(
                        "{prog}: cannot restore '{}' by name: no file name",
                        crate::util::err_path(&orig)
                    );
                    failed += 1;
                    continue;
                }
                (None, _) => orig.clone(),
            };
            let taken = crate::util::is_there(&base);
            let dest = match (taken, o.conflict) {
                (true, Conflict::Skip) => {
                    if o.dry_run {
                        say(format!("would skip '{}': it exists", base.display()));
                    } else {
                        eprintln!(
                            "{prog}: skipping '{}': it exists",
                            crate::util::err_path(&base)
                        );
                    }
                    skipped += 1;
                    continue;
                }
                (true, Conflict::Refuse) => {
                    if o.dry_run {
                        say(format!("would fail: '{}' exists", base.display()));
                    } else {
                        eprintln!(
                            "{prog}: refusing to overwrite '{}' (use -f)",
                            crate::util::err_path(&base)
                        );
                    }
                    failed += 1;
                    continue;
                }
                (true, Conflict::Rename) => free_name(&base),
                _ => base,
            };
            if o.dry_run {
                if crate::util::is_gone(Path::new(&it.id)) {
                    say(format!(
                        "would fail: the payload of '{}' is gone",
                        orig.display()
                    ));
                    failed += 1;
                    continue;
                }
                if dest == orig {
                    say(format!("would restore '{}'", orig.display()));
                } else {
                    say(format!(
                        "would restore '{}' as '{}'",
                        orig.display(),
                        dest.display()
                    ));
                }
            }
            plan.push((it, orig, dest));
        }
        if o.dry_run {
            let done: Vec<(PathBuf, PathBuf)> = plan
                .into_iter()
                .map(|(_, orig, dest)| (orig, dest))
                .collect();
            if o.json {
                println!("{}", restore_json(&done, failed, skipped, true));
            }
            return i32::from(failed > 0);
        }
        // RTRASH_ALLOW_ROOTS: every destination in scope, or nothing moves.
        let dests: Vec<PathBuf> = plan.iter().map(|(_, _, dest)| dest.clone()).collect();
        if let Some(code) = crate::allow_roots::refuse_outside(prog, &dests) {
            return code;
        }
        let pairs: Vec<(PathBuf, PathBuf, u64)> = plan
            .iter()
            .map(|(it, _, dest)| (PathBuf::from(&it.id), dest.clone(), item_size(it)))
            .collect();
        for (dest, need) in super::cross_volume_needs(&pairs, super::bin_root_of) {
            if let Err(e) = crate::space::guard_bytes(need, &dest) {
                eprintln!("{prog}: cannot restore: {e}");
                if o.json {
                    println!("{}", restore_json(&[], failed + plan.len(), skipped, false));
                }
                return 1;
            }
        }
        let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (it, orig, dest) in plan {
            // Another item may have taken the payload's name since the scan.
            if let Err(s) = super::recheck_item(it) {
                eprintln!("{prog}: {}", s.reason(&crate::util::err_path(&orig)));
                failed += 1;
                continue;
            }
            // The record can stay as listed while another payload takes the
            // `$R` name; that one is not what was chosen.
            crate::util::replace_payload_seam(Path::new(&it.id));
            let now = crate::util::fingerprint(Path::new(&it.id));
            if o.seen.get(&it.id).is_some_and(|was| *was != now) {
                eprintln!(
                    "{prog}: '{}' changed in the Recycle Bin after it was read; left as it is",
                    crate::util::err_path(&orig)
                );
                failed += 1;
                continue;
            }
            if o.conflict == Conflict::Overwrite && crate::util::is_there(&dest) {
                let expected = o.seen.get(&it.id).copied().flatten();
                if let Err(e) = restore_overwrite(it, expected, &dest) {
                    eprintln!(
                        "{prog}: cannot restore '{}': {e}",
                        crate::util::err_path(&dest)
                    );
                    failed += 1;
                    continue;
                }
            } else if let Err(e) = super::restore_payload(Path::new(&it.id), &dest) {
                let why = held_reason(Path::new(&it.id), &e);
                eprintln!(
                    "{prog}: cannot restore '{}': {why}",
                    crate::util::err_path(&dest)
                );
                failed += 1;
            } else if crate::util::is_gone(&dest) {
                eprintln!(
                    "{prog}: restored '{}' but nothing is there now",
                    crate::util::err_path(&dest)
                );
                failed += 1;
            } else {
                done.push((orig, dest));
            }
        }
        if o.json {
            println!("{}", restore_json(&done, failed, skipped, false));
        }
        i32::from(failed > 0)
    }

    pub fn status_run(prog: &str, args: &[String]) -> i32 {
        let (mut check, mut fix, mut dry_run, mut json) = (false, false, false, false);
        let filters = parse_with_filters(prog, args, |arg| match arg {
            "--json" => {
                json = true;
                None
            }
            "--check" => {
                check = true;
                None
            }
            "--fix" => {
                fix = true;
                None
            }
            "-n" | "--dry-run" => {
                dry_run = true;
                None
            }
            "--help" => {
                print!(
                    "\
Usage: {prog} [OPTION]...
Summarize the Windows Recycle Bin: items, size, and the cap of each
drive and each volume mounted on a folder (MaxCapacity in the
registry), then the total and the free space on each (a warning under
10% free).

      --older-than=DAYS only count items deleted more than DAYS days ago
      --newer-than=DAYS only count items deleted within the last DAYS days
      --larger-than=SIZE  only count items over SIZE (500M, 1.5G, 64k)
      --smaller-than=SIZE only count items under SIZE
                     (a filter counts item by item, without the caps)
      --json     emit a JSON object (scripts): one root per volume, with
                     orphans and dangling null, cap_bytes and skips_bin
      --check    check each $I record instead: a record whose $R
                     payload is gone, one whose $R cannot be reached
                     (unreadable: ... (kept)), one that cannot be read
                     or looked up (unreadable: ... (kept)), one that is
                     too big or cannot be parsed, and a payload with
                     no record; exit 1 when it finds any
      --fix      with --check, remove a dangling record and a record
                     that was read and is too big or cannot be parsed.
                     An unreadable $I is reported and kept, including
                     one whose metadata cannot be read and one whose payload
                     cannot be reached. A payload a bad record named stays
  -n, --dry-run  with --fix, print what it would remove
      --help     display this help and exit
      --version  output version information and exit
"
                );
                Some(0)
            }
            "--version" => {
                println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                Some(0)
            }
            "--home-only" => None,
            a if a.starts_with("--trash-dir=") => None,
            a => {
                eprintln!("{prog}: unrecognized option '{a}'");
                Some(2)
            }
        });
        let filters = match filters {
            Ok(f) => f,
            Err(code) => return code,
        };
        if (fix || dry_run) && !check {
            eprintln!("{prog}: --fix and --dry-run need --check");
            return 2;
        }
        if check {
            if filters.is_set() || json {
                eprintln!("{prog}: --check takes only --fix and -n");
                return 2;
            }
            let Some(dirs) = super::bin_dirs() else {
                eprintln!("{prog}: cannot read the user's SID");
                return 1;
            };
            let (code, fixed) = super::check_bins(prog, &dirs, fix, dry_run);
            crate::trash_history::log_fixed(&fixed);
            return code;
        }
        if filters.is_set() {
            return filtered_status(prog, &filters, json);
        }
        // One line per volume with a bin or a cap, like the per-trash lines
        // of the FreeDesktop status, then the total. A volume mounted on a
        // folder keeps a Recycle Bin of its own, so it gets a line too.
        let (mut items, mut bytes) = (0u64, 0u64);
        let mut rows = Vec::new();
        for root in crate::trash_history::bin_roots() {
            let Some((n, b)) = query_bin(&root) else {
                continue;
            };
            let quota = bin_quota(&root);
            let note = cap_note(b, &quota);
            if n == 0 && note.is_empty() {
                continue;
            }
            if json {
                rows.push(super::BinStatusRow {
                    root: root.display().to_string(),
                    items: n,
                    bytes: b,
                    quota,
                    space: crate::space::query(&root).ok(),
                });
                continue;
            }
            items += n;
            bytes += b;
            let mut line = format!(
                "{}\t{}\t{}",
                root.display(),
                crate::util::plural(n, "item", "items"),
                crate::util::format_bytes(b)
            );
            if !note.is_empty() {
                line.push('\t');
                line.push_str(&note);
            }
            println!("{line}");
        }
        if json {
            print!("{}", super::bin_status_json(&rows));
            return 0;
        }
        println!(
            "Total: {} ({})",
            crate::util::plural(items, "item", "items"),
            crate::util::format_bytes(bytes)
        );
        print_free(&crate::trash_history::bin_roots());
        0
    }

    /// Git work still in the Recycle Bin. A bin that cannot be listed is
    /// unknown, so a low-space warning does not suggest removing it.
    fn scoped_bin_git_risks<I, F>(
        root: &Path,
        items: I,
        mut risky_tree: F,
    ) -> Vec<(PathBuf, crate::du_git::RiskyGit)>
    where
        I: IntoIterator<Item = (PathBuf, PathBuf)>,
        F: FnMut(&Path) -> Option<crate::du_git::RiskyGit>,
    {
        let mut out = Vec::new();
        let test_root = test_bin_root();
        for (id, original) in items {
            let Some(item_root) = test_root.clone().or_else(|| bin_root_of(&id)) else {
                continue;
            };
            if !same_volume(root, &item_root) {
                continue;
            }
            if let Some(work) = risky_tree(&id) {
                out.push((original, work));
            }
        }
        out
    }

    fn bin_git_risks_for_root(root: &Path) -> Vec<(PathBuf, crate::du_git::RiskyGit)> {
        let Ok(items) = super::list_items() else {
            return vec![(root.to_path_buf(), crate::du_git::RiskyGit::unknown())];
        };
        scoped_bin_git_risks(
            root,
            items.into_iter().map(|it| {
                let id = PathBuf::from(&it.id);
                let original = original_of(&it);
                (id, original)
            }),
            crate::du_git::risky_tree,
        )
    }

    #[cfg(test)]
    #[test]
    fn scoped_bin_git_risks_take_items_of_one_volume_only() {
        let items = vec![
            (
                PathBuf::from(r"C:\$Recycle.Bin\S-1-1-0\$RA.txt"),
                PathBuf::from(r"C:\on-c.txt"),
            ),
            (
                PathBuf::from(r"D:\$Recycle.Bin\S-1-1-0\$RB.txt"),
                PathBuf::from(r"D:\on-d.txt"),
            ),
        ];
        let got = scoped_bin_git_risks(Path::new(r"C:\"), items, |_| {
            Some(crate::du_git::RiskyGit {
                dirty: false,
                unpushed: true,
                unknown: false,
            })
        });
        assert_eq!(
            got,
            vec![(
                PathBuf::from(r"C:\on-c.txt"),
                crate::du_git::RiskyGit {
                    dirty: false,
                    unpushed: true,
                    unknown: false
                }
            )]
        );
    }

    /// A `Free on` line per drive, and a warning for a drive under
    /// [`crate::space::WARN_FREE_PERCENT`] free.
    fn print_free(drives: &[PathBuf]) {
        for root in drives {
            let Ok(s) = crate::space::query(root) else {
                continue;
            };
            println!(
                "Free on {}: {}",
                crate::util::term_path(&root),
                crate::space::free_line(&s)
            );
            let lows = s.lows(crate::space::WARN_FREE_PERCENT);
            if !lows.is_empty() {
                let owned = bin_git_risks_for_root(root);
                let pairs: Vec<(&Path, crate::du_git::RiskyGit)> =
                    owned.iter().map(|(p, w)| (p.as_path(), *w)).collect();
                eprintln!(
                    "{}",
                    crate::space::status_low_warning(&crate::util::err_path(root), &lows, &pairs)
                );
            }
        }
    }

    /// `status` with a filter: the shell's per-drive totals cannot be
    /// filtered, so count the passing items, by the volume of their bin.
    fn filtered_status(prog: &str, filters: &BinFilters, json: bool) -> i32 {
        let items = match super::list_items() {
            Ok(i) => filters.apply(i, |it| it.time_deleted, item_size),
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                return 1;
            }
        };
        // By volume, so items in the bin of a volume mounted on a folder
        // count under that folder, as trash-stats groups them.
        let mut by_drive: std::collections::BTreeMap<PathBuf, (u64, u64)> =
            std::collections::BTreeMap::new();
        for it in &items {
            let root = bin_root_of(Path::new(&it.id)).unwrap_or_default();
            let e = by_drive.entry(root).or_default();
            e.0 += 1;
            e.1 = e.1.saturating_add(item_size(it));
        }
        if json {
            let rows: Vec<super::BinStatusRow> = by_drive
                .iter()
                .map(|(root, &(items, bytes))| super::BinStatusRow {
                    root: root.display().to_string(),
                    items,
                    bytes,
                    quota: bin_quota(root),
                    space: crate::space::query(root).ok(),
                })
                .collect();
            print!("{}", super::bin_status_json(&rows));
            return 0;
        }
        let (mut items, mut bytes) = (0u64, 0u64);
        for (root, (n, b)) in &by_drive {
            items += n;
            bytes = bytes.saturating_add(*b);
            println!(
                "{}\t{}\t{}",
                crate::util::term_path(&root),
                crate::util::plural(*n, "item", "items"),
                crate::util::format_bytes(*b)
            );
        }
        println!(
            "Total: {} ({})",
            crate::util::plural(items, "item", "items"),
            crate::util::format_bytes(bytes)
        );
        print_free(&crate::trash_history::bin_roots());
        0
    }

    pub fn rm_run(prog: &str, args: &[String]) -> i32 {
        let mut dry_run = false;
        let mut force = false;
        let mut verbose = false;
        let mut kind = crate::filters::Match::Exact;
        let mut bad_match: Option<String> = None;
        let mut json = false;
        let mut patterns: Vec<String> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        let mut all_matches = false;
        let mut batch: Option<String> = None;
        let (rest, operands, short_err) = super::rm_option_args(args);
        bad_match = bad_match.or(short_err);
        let filters = parse_with_filters(prog, &rest, |arg| {
            match arg {
                "-n" | "--dry-run" => dry_run = true,
                "--glob" => kind = crate::filters::Match::Glob,
                "--prefix" => kind = crate::filters::Match::Prefix,
                "--substring" => kind = crate::filters::Match::Substring,
                "--regex" => kind = crate::filters::Match::Regex,
                "--all-matches" => all_matches = true,
                a if a.starts_with("--id=") => {
                    let id = &a["--id=".len()..];
                    if id.is_empty() {
                        eprintln!("{prog}: --id needs a Recycle Bin item name");
                        return Some(2);
                    }
                    ids.push(id.to_string());
                }
                a if a.starts_with("--match=") => match crate::filters::Match::parse(&a[8..]) {
                    Ok(k) => kind = k,
                    Err(e) => bad_match = Some(e),
                },
                "--json" => json = true,
                "-f" | "--force" => {
                    force = true;
                    crate::rm_ask::set(crate::rm_ask::Mode::Never);
                }
                "-y" | "--yes" => crate::rm_ask::set(crate::rm_ask::Mode::Never),
                "-i" | "--interactive" => crate::rm_ask::set(crate::rm_ask::Mode::Always),
                a if a.starts_with("--max-count=") => {
                    match crate::permanent_guard::max_count_arg(a) {
                        Some(Ok(n)) => crate::permanent_guard::set_max_count(n),
                        _ => {
                            eprintln!(
                                "{prog}: --max-count takes a whole number of items, not '{a}'"
                            );
                            return Some(2);
                        }
                    }
                }
                a if a.starts_with("--batch=") => batch = Some(a["--batch=".len()..].to_string()),
                "-v" | "--verbose" => verbose = true,
                "--home-only" | "--refuse-in-use" => {}
                "--help" => {
                    print!(
                        "\
Usage: {prog} [OPTION]... PATTERN...
Permanently delete Recycle Bin items whose original path is PATTERN.
A bare PATTERN is that path exactly, resolved from the current
directory, with a trailing slash ignored. It does not remove a longer
name or a file inside it. When nothing matches, those are named and
left in place.

      --glob    PATHs are shell-style globs
      --prefix  PATHs match themselves and paths below them
      --substring PATHs are text searched in the original path
      --regex   PATTERNs are regular expressions searched in the original
                   path (the same as --match=regex)
      --match=KIND  how to read PATTERNs (trashy's -m): exact (the
                   default), glob, regex, substring, prefix or id (the
                   {{id}} from `list --format`, the trash name, deletion
                   date and trash root)
      --id=NAME select one item by its Recycle Bin payload name
      --all-matches allow more than one item with the same original path
      --older-than=AGE  only match items deleted more than AGE ago: DAYS,
                   or a duration such as 2h, 30m or 1d12h
      --newer-than=AGE  only match items deleted within the last AGE
      --larger-than=SIZE  only match items over SIZE (500M, 1.5G, 64k)
      --smaller-than=SIZE only match items under SIZE
      --batch=last  only the items the latest put moved (Windows keeps
                   that one run); with no PATTERN, all of them
  -n, --dry-run  list matches only
  -i, --interactive  ask even when stdin is not a terminal (rm asks on
                   a terminal by default, naming the matches)
  -y, --yes      do not ask
  -f, --force    do not ask, and allow broad patterns that cover every name
                  below a matched directory or take every entry in a known
                  scope, including its last entry;
                  When the scope is unknown, regex and substring matching and
                  globs containing a path separator require --force; use an
                  exact path, --id, or a basename glob instead.
                  Also remove entries that still hold risky git work;
                  without it, those entries are refused
      --max-count=N  refuse, deleting nothing, when more than N items
                   would go (also RTRASH_MAX_PERMANENT)
      --refuse-in-use  accepted; Windows removal is unchanged
  -v, --verbose  print each path
      --json     print a JSON summary (and the matched originals)
      --help     display this help and exit
"
                    );
                    return Some(0);
                }
                "--version" => {
                    println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                    return Some(0);
                }
                a if a.starts_with("--trash-dir=") => {}
                "" => {
                    eprintln!("{prog}: '' is not a path");
                    return Some(2);
                }
                a if a.starts_with('-') => {
                    eprintln!("{prog}: unrecognized option '{a}'");
                    return Some(2);
                }
                a => patterns.push(a.to_string()),
            }
            None
        });
        let filters = match filters {
            Ok(f) => f,
            Err(code) => return code,
        };
        patterns.extend(operands);
        if let Some(b) = &batch {
            if b != "last" {
                eprintln!(
                    "{prog}: the Recycle Bin keeps only the latest put run; use --batch=last"
                );
                return 2;
            }
        }
        // The latest put is a scope of its own: with no PATTERN and no
        // --id, take all. An id is a selection, so the run is not then `*`.
        let scoped = crate::rm_match::batch_takes_the_whole_run(
            batch.is_some(),
            patterns.is_empty(),
            ids.is_empty(),
        );
        if let Some(e) = bad_match {
            eprintln!("{prog}: {e}");
            return 2;
        }
        if scoped {
            kind = crate::filters::Match::Glob;
            patterns.push("*".into());
        }
        if patterns.is_empty() && ids.is_empty() {
            eprintln!("{prog}: missing PATTERN");
            return 2;
        }
        let mut pats = match crate::filters::Patterns::new(patterns, kind) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{prog}: {e}");
                return 2;
            }
        };
        if kind == crate::filters::Match::Exact {
            pats.texts = crate::orig_path::expand(&pats.operands);
        }
        let glob_pats = crate::filters::Patterns {
            texts: pats
                .texts
                .iter()
                .map(|text| crate::util::nfc(text))
                .collect(),
            ..pats.clone()
        };
        if pats.is_mass() && !force && !scoped {
            if pats.unknown_scope_needs_force() {
                crate::rm_match::refuse_unknown_scope(prog);
                return 2;
            }
            eprintln!(
                "{prog}: refusing mass pattern {:?} without --force \
                 (covers every name below a matched directory or every entry in a known scope)",
                pats.texts
            );
            return 2;
        }
        let mounts = matches!(
            kind,
            crate::filters::Match::Exact | crate::filters::Match::Prefix
        )
        .then(super::volume_mounts)
        .unwrap_or_default();
        let mut exact_groups: Vec<Vec<String>> = Vec::new();
        let path_keys: Vec<String> = match kind {
            crate::filters::Match::Exact | crate::filters::Match::Prefix => {
                let mut keys = Vec::new();
                for p in &pats.texts {
                    if p.is_empty() {
                        continue;
                    }
                    let path = crate::util::arg_path(p);
                    let abs = crate::util::absolute_keep_tail(&path);
                    let abs = crate::util::plain_path(&abs);
                    // Prefix and exact both leave the last component as
                    // named. dir_forms would follow a final junction, so a
                    // prefix of `vendor` would take everything under the
                    // directory that junction names.
                    let mut forms = path_forms(&abs);
                    if let Some(resolved) = crate::allow_roots::resolve(&abs) {
                        forms.push(resolved);
                    }
                    let mut group = Vec::new();
                    for form in forms {
                        let k = super::path_key(&form.to_string_lossy(), &mounts);
                        if !group.contains(&k) {
                            group.push(k.clone());
                        }
                        if !keys.contains(&k) {
                            keys.push(k);
                        }
                    }
                    // A final junction whose target is a volume root is a
                    // mass prefix. --force is what allows that root as a key.
                    if kind == crate::filters::Match::Prefix {
                        if let Some(k) = volume_root_key(&abs, &mounts) {
                            if !force && !scoped {
                                eprintln!(
                                    "{prog}: refusing mass pattern {:?} without --force \
                                     (covers every name below a matched directory or every entry \
                                     in a known scope)",
                                    pats.texts
                                );
                                return 2;
                            }
                            if !keys.contains(&k) {
                                keys.push(k);
                            }
                        }
                    }
                    exact_groups.push(group);
                }
                keys
            }
            _ => Vec::new(),
        };
        // A key that is a drive root, a UNC share root or empty matches
        // every item there. The operand text was already checked; this
        // catches a form the path keys produced.
        if !force && !scoped && path_keys.iter().any(|k| super::mass_canonical_key(k)) {
            eprintln!(
                "{prog}: refusing mass pattern {:?} without --force \
                 (covers every name below a matched directory or every entry in a known scope)",
                pats.texts
            );
            return 2;
        }
        let items = match super::list_items() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("{prog}: cannot list Recycle Bin: {}", err_msg(e));
                return 1;
            }
        };
        let census: Vec<PathBuf> = items.iter().map(original_of).collect();
        let items = if batch.is_some() {
            match last_put_items(prog, &items) {
                Ok(p) => p,
                Err(c) => return c,
            }
        } else {
            items
        };
        let exact = pats.kind == crate::filters::Match::Exact;
        let have: Vec<PathBuf> = items.iter().map(original_of).collect();
        let matched: Vec<TrashItem> = items
            .into_iter()
            .filter(|it| {
                let orig = original_of(it);
                let id = Path::new(&it.id)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let pattern_hit = match kind {
                    crate::filters::Match::Exact | crate::filters::Match::Prefix => {
                        let key = super::path_key(&orig.to_string_lossy(), &mounts);
                        super::win_path_matches(kind, &key, &path_keys)
                    }
                    crate::filters::Match::Id => {
                        let full = orig.to_string_lossy().into_owned();
                        let base = orig
                            .file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let date = platform::epoch_to_iso_utc(it.time_deleted);
                        let root = bin_root_of(Path::new(&it.id)).unwrap_or_default();
                        pats.selects(&full, &base, &id, &date, &root)
                    }
                    crate::filters::Match::Glob => {
                        let full = crate::util::nfc(&orig.to_string_lossy());
                        let base = orig
                            .file_name()
                            .map(|f| crate::util::nfc(&f.to_string_lossy()))
                            .unwrap_or_default();
                        glob_pats.hit(&full, &base, &base)
                    }
                    _ => {
                        let full = orig.to_string_lossy().into_owned();
                        let base = orig
                            .file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        pats.hit(&full, &base, &base)
                    }
                };
                crate::rm_match::chosen(
                    pattern_hit,
                    crate::rm_match::id_hit(&ids, &id),
                    !ids.is_empty(),
                )
            })
            .collect();
        // Size last: only the matches need their `$I` read.
        let matched = filters.apply(matched, |it| it.time_deleted, item_size);
        if exact {
            let kept: Vec<PathBuf> = matched.iter().map(original_of).collect();
            let window = crate::orig_path::window(filters.age.is_set(), filters.size.is_set());
            crate::orig_path::hint(prog, &pats.operands, &have, &kept, window);
        }
        if exact
            && ids.is_empty()
            && crate::rm_match::refuse_ambiguous_keys(
                prog,
                &exact_groups,
                &matched
                    .iter()
                    .map(|it| {
                        let orig = original_of(it);
                        let key = super::path_key(&orig.to_string_lossy(), &mounts);
                        (key, orig)
                    })
                    .collect::<Vec<_>>(),
                all_matches,
            )
        {
            return 2;
        }
        if matched.is_empty() {
            return crate::rm_match::rm_no_matches(prog, json, dry_run);
        }
        if !force && !scoped {
            let originals: Vec<PathBuf> = matched.iter().map(original_of).collect();
            if crate::filters::selection_covers_scope(&pats, &originals, &census) {
                eprintln!(
                    "{prog}: refusing mass pattern {:?} without --force \
                     (covers every name below a matched directory or every entry in a known scope)",
                    pats.texts
                );
                return 2;
            }
        }
        let keep = match crate::keep::Keep::load() {
            Ok(keep) => keep,
            Err(e) => {
                eprintln!("{prog}: cannot read keep file: {e}; refusing permanent deletion");
                return 1;
            }
        };
        let matched: Vec<TrashItem> = matched
            .into_iter()
            .filter(|it| {
                let original = original_of(it);
                if keep.protects(&original) {
                    eprintln!(
                        "{prog}: kept '{}' (listed in the keep file)",
                        crate::util::err_path(&original)
                    );
                    false
                } else {
                    true
                }
            })
            .collect();
        if matched.is_empty() {
            if json {
                let sum = crate::filters::RmSummary {
                    dry_run,
                    removed: 0,
                    bytes: 0,
                };
                print!("{}", sum.json(&[]));
            }
            return 0;
        }
        if !dry_run {
            // RTRASH_ALLOW_ROOTS: rm deletes only items trashed from there.
            let origins: Vec<PathBuf> = matched.iter().map(original_of).collect();
            if let Some(code) = crate::allow_roots::refuse_outside(prog, &origins) {
                return code;
            }
            if let Some(code) = crate::permanent_guard::check_count(prog, matched.len() as u64) {
                return code;
            }
        }
        // The `$R` files the match saw, taken before the question: a swap
        // during the prompt or the git scan must not pass for the item that
        // was listed.
        let seen = payload_files(&matched);
        // On a terminal, or with -i, rm names the matches and asks once.
        if crate::rm_ask::would_ask(dry_run, json) {
            let named: Vec<(String, u64)> = matched
                .iter()
                .map(|it| (crate::util::term_path(&original_of(it)), item_size(it)))
                .collect();
            if !crate::rm_ask::confirm(prog, &named) {
                return 0;
            }
        }
        // After the question: act only on items still as listed.
        let (matched, changed) = if dry_run {
            (matched, 0)
        } else {
            let (matched, changed) = rechecked(prog, matched);
            let (matched, swapped) = payload_unchanged(prog, matched, &seen);
            (matched, changed.saturating_add(swapped))
        };
        let mut refused = 0u32;
        let matched = if force {
            matched
        } else {
            let mut kept = Vec::new();
            for it in matched {
                let payload = Path::new(&it.id);
                if crate::util::is_gone(payload) {
                    if dry_run {
                        kept.push(it);
                    }
                    continue;
                }
                if let Some(work) = crate::du_git::risky_tree(payload) {
                    eprintln!(
                        "{prog}: refusing to remove '{}': it holds {} git work; \
                         restore it, or pass -f to remove it anyway",
                        crate::util::err_path(&original_of(&it)),
                        work.label()
                    );
                    refused += 1;
                } else {
                    kept.push(it);
                }
            }
            kept
        };
        let (matched, final_changed) = if dry_run {
            (matched, 0)
        } else {
            for it in &matched {
                crate::util::replace_payload_seam(Path::new(&it.id));
            }
            rm_recheck_seam(&matched);
            let (matched, changed) = rechecked(prog, matched);
            let (matched, swapped) = payload_unchanged(prog, matched, &seen);
            (matched, changed.saturating_add(swapped))
        };
        let changed = changed.saturating_add(final_changed);
        // Taken before the purge: the `$R` payloads are gone after it.
        let summary = json.then(|| {
            let names: Vec<String> = matched
                .iter()
                .map(|it| original_of(it).to_string_lossy().into_owned())
                .collect();
            let sum = crate::filters::RmSummary {
                dry_run,
                removed: matched.len() as u64,
                bytes: matched.iter().map(item_size).sum(),
            };
            (sum, names)
        });
        for it in &matched {
            crate::util::HumanOutput::new(json, verbose || (!json && dry_run))
                .line(&original_of(it).display().to_string());
        }
        let code = if dry_run {
            if !json {
                let bytes: u64 = matched.iter().map(item_size).sum();
                eprintln!(
                    "Would permanently remove {} ({})",
                    crate::util::plural(matched.len() as u64, "item", "items"),
                    crate::util::format_bytes(bytes)
                );
            }
            i32::from(refused > 0)
        } else if let Err(e) = crate::permanent_guard::gate_many(matched.len() as u64) {
            eprintln!("{prog}: {e}");
            1
        } else {
            match os_limited::purge_all(matched) {
                Ok(()) => {
                    if refused > 0 {
                        1
                    } else {
                        i32::from(changed > 0)
                    }
                }
                Err(e) => {
                    eprintln!("{prog}: purge failed: {}", err_msg(e));
                    1
                }
            }
        };
        if let Some((sum, names)) = summary {
            print!("{}", sum.json(&names));
        }
        code
    }

    pub fn setup_run(prog: &str, args: &[String]) -> i32 {
        let mut profile: Option<Option<String>> = None;
        let mut dry_run = false;
        for arg in args {
            match arg.as_str() {
                "--help" => {
                    print!(
                        "\
Usage: {prog} [OPTION]...
Windows note: multi-call symlinks and man/completions install are Unix-oriented.
On Windows, invoke `rtrash put|list|restore|empty|rm|status` directly.

      --powershell-profile[=PATH]  add a line that loads the PowerShell
                   completer to PATH (default: the profile pwsh, else
                   Windows PowerShell, reports); nothing else is written
  -n, --dry-run    say what --powershell-profile would do
      --help       display this help and exit
"
                    );
                    return 0;
                }
                "-n" | "--dry-run" => dry_run = true,
                "--powershell-profile" => profile = Some(None),
                a if a.starts_with("--powershell-profile=") => {
                    profile = Some(Some(a["--powershell-profile=".len()..].to_string()));
                }
                "--version" => {
                    println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                _ => {}
            }
        }
        if let Some(path) = profile {
            return crate::shell_assets::setup_powershell_profile(path.as_deref(), dry_run);
        }
        eprintln!(
            "{prog}: setup multi-call install is Unix-oriented; on Windows use subcommands directly"
        );
        eprintln!("{prog}: for PowerShell completions, run `rtrash setup --powershell-profile`");
        eprintln!("{prog}: trash backend: {}", platform::trash_backend_label());
        0
    }

    #[cfg(all(test, windows))]
    #[test]
    fn apply_tui_order_ignores_sort_and_follows_the_direction_flag() {
        let mut ids = [1, 2, 3];
        let newest = apply_tui_order(&mut ids, None, Some(TableSort::Oldest));
        assert_eq!(ids, [3, 2, 1], "TUI rows should default to newest-first");
        assert!(newest, "newest-first label/cursor flag should be true");

        let mut ids = [1, 2, 3];
        let newest = apply_tui_order(&mut ids, None, Some(TableSort::Newest));
        assert_eq!(
            ids,
            [3, 2, 1],
            "TUI rows should ignore --sort and stay newest-first by default"
        );
        assert!(newest, "sort alone should not flip the label/cursor flag");

        let mut ids = [1, 2, 3];
        let newest = apply_tui_order(&mut ids, Some(false), Some(TableSort::Newest));
        assert_eq!(ids, [1, 2, 3], "--oldest-first should keep oldest first");
        assert!(!newest, "--oldest-first should flip the label/cursor flag");
    }
}

/// The `{GUID}` part of a volume name such as `\\?\Volume{GUID}\`, the
/// name the Recycle Bin settings in the registry are filed under.
pub fn volume_guid(name: &str) -> Option<&str> {
    let start = name.find('{')?;
    let end = start + name[start..].find('}')?;
    Some(&name[start..=end])
}

/// How full the Recycle Bin is against its cap: `cap 4.0 GiB, 30% used`,
/// or a note that files skip the bin. Empty when there is nothing to say.
pub fn cap_note(bytes: u64, quota: &BinQuota) -> String {
    if quota.nuke_on_delete {
        return "deletes skip the Recycle Bin on this drive".into();
    }
    match quota.max_bytes {
        Some(0) => "cap 0 bytes: deletes skip the Recycle Bin".into(),
        Some(cap) => format!(
            "cap {}, {}% used",
            crate::util::format_bytes(cap),
            (u128::from(bytes) * 100 / u128::from(cap)).min(999)
        ),
        None => String::new(),
    }
}

/// One Recycle Bin volume for `status --json`.
pub struct BinStatusRow {
    /// The volume root, such as `C:\`, or the folder it is mounted on.
    pub root: String,
    pub items: u64,
    pub bytes: u64,
    pub quota: BinQuota,
    /// The volume's free space; None leaves the `fs_*` fields out.
    pub space: Option<crate::space::Space>,
}

/// One volume as a `status --json` root. The shell's counts give no
/// orphans and no dangling records, so both are null. The extras are
/// `cap_bytes`, the `MaxCapacity` cap in bytes (null when unset, as
/// Windows then applies its own default share), and `skips_bin`, true
/// when deletes on the volume skip the bin (`NukeOnDelete`).
pub fn bin_status_root(row: &BinStatusRow) -> crate::status_json::Root<'_> {
    crate::status_json::Root {
        path: &row.root,
        items: row.items,
        bytes: row.bytes,
        orphans: None,
        dangling: None,
        space: row.space,
        extra: format!(
            ",\"cap_bytes\":{},\"skips_bin\":{}",
            crate::status_json::count(row.quota.max_bytes),
            row.quota.nuke_on_delete
        ),
    }
}

/// `status --json` for Recycle Bin volumes, in the order given, with
/// their totals.
pub fn bin_status_json(rows: &[BinStatusRow]) -> String {
    let roots: Vec<crate::status_json::Root> = rows.iter().map(bin_status_root).collect();
    let items = rows.iter().map(|r| r.items).fold(0u64, u64::saturating_add);
    let bytes = rows.iter().map(|r| r.bytes).fold(0u64, u64::saturating_add);
    crate::status_json::document(&roots, items, bytes)
}

/// The most one item the Recycle Bin of a volume takes: `MaxCapacity`
/// when it is set, else 5% of the volume's `total` bytes, the least that
/// Windows gives a bin by default (true in the second field: no cap is
/// set). None when neither is known.
pub fn bin_cap(quota: &BinQuota, total: Option<u64>) -> Option<(u64, bool)> {
    match quota.max_bytes {
        Some(cap) => Some((cap, false)),
        None => total.map(|t| (t / 20, true)),
    }
}

/// Why the Recycle Bin of a drive cannot take an item of `size` bytes,
/// so that the shell would delete it for good without asking: the drive
/// has no bin (`has_bin` false), the bin is off, or the item is over the
/// bin's `cap` (from [`bin_cap`]). None when the bin takes it.
pub fn bin_refusal(
    has_bin: bool,
    quota: &BinQuota,
    cap: Option<(u64, bool)>,
    size: u64,
) -> Option<String> {
    if !has_bin {
        return Some("its drive has no Recycle Bin (a network, removable or optical drive)".into());
    }
    if quota.nuke_on_delete {
        return Some("the Recycle Bin is turned off on its drive".into());
    }
    match cap {
        Some((0, _)) => {
            Some("the Recycle Bin of its drive takes nothing (a cap of 0 bytes)".into())
        }
        Some((cap, default)) if size > cap => Some(format!(
            "it is over the {} the Recycle Bin of its drive takes{}",
            crate::util::format_bytes(cap),
            if default {
                " (5% of the drive, the least Windows sets when no cap is set)"
            } else {
                ""
            }
        )),
        _ => None,
    }
}

/// [`bin_refusal`] for the item at `abs`, from its drive's type, its bin
/// settings and its size; the walk for the size stops past the cap. In
/// a test run under [`test_bin_dir`] the real drive is not asked: only
/// the cap of the debug-only `RTRASH_TEST_BIN_CAP=BYTES` applies.
#[cfg(windows)]
pub fn bin_cannot_take(abs: &Path) -> Option<String> {
    if test_bin_dir().is_some() {
        let cap = test_bin_cap()?;
        return bin_refusal(
            true,
            &BinQuota::default(),
            Some((cap, false)),
            tree_bytes_upto(abs, cap),
        );
    }
    let root = bin_root_of(abs)?;
    if !drive_has_bin(&root) {
        return bin_refusal(false, &BinQuota::default(), None, 0);
    }
    let quota = bin_quota(&root);
    if quota.nuke_on_delete {
        return bin_refusal(true, &quota, None, 0);
    }
    let cap = bin_cap(&quota, crate::space::query(&root).ok().map(|s| s.total));
    let size = cap.map_or(0, |(c, _)| tree_bytes_upto(abs, c));
    bin_refusal(true, &quota, cap, size)
}

/// Test seam, in debug builds only: `RTRASH_TEST_BIN_CAP=BYTES` is the
/// Recycle Bin cap a put checks against under [`test_bin_dir`].
#[cfg(windows)]
fn test_bin_cap() -> Option<u64> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("RTRASH_TEST_BIN_CAP").ok()?.parse().ok()
}

/// Whether the drive whose root is `root` can have a Recycle Bin. Network,
/// removable, optical and RAM drives have none: the shell deletes from
/// them for good. A type Windows cannot tell counts as having one.
#[cfg(windows)]
fn drive_has_bin(root: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;
    let mut w = crate::util::win_path(root);
    // GetDriveTypeW wants the root with its trailing backslash.
    if w.len() >= 2 && w[w.len() - 2] != u16::from(b'\\') {
        w.insert(w.len() - 1, u16::from(b'\\'));
    }
    // SAFETY: `w` is NUL-terminated.
    let t = unsafe { GetDriveTypeW(w.as_ptr()) };
    !matches!(
        t,
        DRIVE_REMOVABLE | DRIVE_REMOTE | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

/// The Recycle Bin settings of one volume. A missing `MaxCapacity` means
/// Windows applies its own default share of the volume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BinQuota {
    /// `MaxCapacity` (stored in megabytes) in bytes, when set.
    pub max_bytes: Option<u64>,
    /// `NukeOnDelete`: deleted files skip the bin.
    pub nuke_on_delete: bool,
}

/// The Recycle Bin settings of the volume whose root is `root`, from
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{GUID}`.
#[cfg(windows)]
pub fn bin_quota(root: &Path) -> BinQuota {
    let Some(guid) = volume_guid_of(root) else {
        return BinQuota::default();
    };
    let key =
        format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
    BinQuota {
        max_bytes: reg_dword(&key, "MaxCapacity").map(|mb| u64::from(mb) * 1024 * 1024),
        nuke_on_delete: reg_dword(&key, "NukeOnDelete").is_some_and(|v| v != 0),
    }
}

#[cfg(windows)]
fn reg_dword(key: &str, name: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let (k, n) = (
        crate::util::win_text(key.as_ref()),
        crate::util::win_text(name.as_ref()),
    );
    let mut data: u32 = 0;
    let mut size: u32 = 4;
    // SAFETY: both names are NUL-terminated and `data` is the 4 bytes `size` names.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            n.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    (rc == 0).then_some(data)
}

#[cfg(windows)]
fn volume_guid_of(root: &Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    let mut r = root.as_os_str().to_os_string();
    if !r.to_string_lossy().ends_with('\\') {
        r.push("\\");
    }
    let w = crate::util::win_path(Path::new(&r));
    let mut buf = [0u16; 64];
    // SAFETY: `w` is NUL-terminated and `buf` holds the 50 characters a
    // volume name needs.
    let ok = unsafe { GetVolumeNameForVolumeMountPointW(w.as_ptr(), buf.as_mut_ptr(), 64) };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]);
    volume_guid(&name).map(str::to_string)
}

/// Roots of the fixed and removable drives, such as `C:\`, where a
/// Recycle Bin can live.
#[cfg(windows)]
pub fn bin_drives() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", char::from(b'A' + i))))
        .filter(|root| {
            let w = crate::util::win_path(root);
            // SAFETY: `w` is NUL-terminated.
            let t = unsafe { GetDriveTypeW(w.as_ptr()) };
            t == DRIVE_FIXED || t == DRIVE_REMOVABLE
        })
        .collect()
}

/// Items and bytes in the Recycle Bin of the drive whose root is `root`
/// (for example `C:\\`).
#[cfg(windows)]
pub fn query_bin(root: &Path) -> Option<(u64, u64)> {
    use windows_sys::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};
    let w = crate::util::win_path(root);
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };
    // SAFETY: `w` is NUL-terminated and `info` carries its own size.
    let hr = unsafe { SHQueryRecycleBinW(w.as_ptr(), &mut info) };
    (hr >= 0).then(|| (info.i64NumItems.max(0) as u64, info.i64Size.max(0) as u64))
}

#[cfg(windows)]
pub fn put_run(prog: &str, args: &[String], prune: bool) -> i32 {
    os::put_run(prog, args, prune)
}
#[cfg(windows)]
pub fn list_run(prog: &str, args: &[String]) -> i32 {
    os::list_run(prog, args)
}
#[cfg(windows)]
pub fn empty_run(prog: &str, args: &[String]) -> i32 {
    os::empty_run(prog, args)
}
#[cfg(windows)]
pub fn restore_run(prog: &str, args: &[String]) -> i32 {
    os::restore_run(prog, args)
}
#[cfg(windows)]
pub fn status_run(prog: &str, args: &[String]) -> i32 {
    os::status_run(prog, args)
}
#[cfg(windows)]
pub fn rm_run(prog: &str, args: &[String]) -> i32 {
    os::rm_run(prog, args)
}
#[cfg(windows)]
pub fn setup_run(prog: &str, args: &[String]) -> i32 {
    os::setup_run(prog, args)
}
#[cfg(windows)]
pub fn bin_items() -> Vec<(PathBuf, Vec<BinStat>)> {
    os::bin_items()
}
#[cfg(windows)]
pub fn purge_oldest_on(
    prog: &str,
    at: &Path,
    need: (u64, u64),
    dry_run: bool,
    human: crate::util::HumanOutput,
) -> (u64, u64, u64) {
    os::purge_oldest_on(prog, at, need, dry_run, human)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn rm_options_stop_at_a_double_dash() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (rest, ops, err) = rm_option_args(&v(&["-m", "glob", "-m=id", "-f", "--", "-m", "x"]));
        assert_eq!(rest, v(&["--match=glob", "--match=id", "-f"]));
        assert_eq!(ops, v(&["-m", "x"]));
        assert!(err.is_none());
        let (rest, ops, err) = rm_option_args(&v(&["a", "-m"]));
        assert_eq!(rest, v(&["a"]));
        assert!(ops.is_empty());
        assert_eq!(err.as_deref(), Some("-m requires a match kind"));
        let (rest, ops, _) = rm_option_args(&v(&["--", "--match", "kind"]));
        assert!(rest.is_empty());
        assert_eq!(ops, v(&["--match", "kind"]));
    }

    #[test]
    fn identity_changes_when_another_file_is_checked() {
        let dir = std::env::temp_dir().join(format!("rtrash-ident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let ia = file_identity(&a).unwrap();
        let ib = file_identity(&b).unwrap();
        assert_ne!(ia, ib);
        assert!(!identity_changed(Some(ia), &a));
        assert!(identity_changed(Some(ia), &b));
        assert!(identity_changed(None, &a));
        let gone = dir.join("gone");
        assert!(file_identity(&gone).is_none());
        assert!(identity_changed(None, &gone));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path whose identity was never read cannot be checked, so a path that
    /// still cannot be read is a change, not a match.
    #[test]
    fn a_path_that_cannot_be_read_before_or_after_is_changed() {
        let dir = std::env::temp_dir().join(format!("rtrash-ident-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let missing = dir.join("missing");
        assert_eq!(file_identity(&missing), None);
        assert!(identity_changed(None, &missing));
        let there = dir.join("there");
        std::fs::write(&there, b"x").unwrap();
        assert!(identity_changed(None, &there));
        let seen = file_identity(&there);
        std::fs::remove_file(&there).unwrap();
        assert!(identity_changed(seen, &there));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link is its own file: it does not take the identity of the folder it
    /// names. On Windows a junction is the case that needs no privilege.
    #[test]
    fn a_link_has_an_identity_of_its_own() {
        let dir = std::env::temp_dir().join(format!("rtrash-ident-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        let link = dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("target"), &link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(dir.join("target"))
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
        let target = file_identity(&dir.join("target")).unwrap();
        let of_link = file_identity(&link).unwrap();
        assert_ne!(of_link, target);
        assert!(identity_changed(Some(target), &link));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_risky_put_line_names_the_work_with_or_without_the_record() {
        let work = crate::du_git::RiskyGit::unknown();
        let on = risky_put_line("rtrash", Path::new("repo"), work, true);
        assert!(
            on.contains("contains a git repository with") && on.contains("restore --batch=last"),
            "{on}"
        );
        let off = risky_put_line("rtrash", Path::new("repo"), work, false);
        assert!(
            off.contains("contains a git repository with")
                && off.contains("'repo'")
                && off.contains("Recycle Bin")
                && !off.contains("restore --batch=last"),
            "{off}"
        );
    }

    #[test]
    fn moved_item_falls_back_after_an_identity_miss() {
        struct Item {
            original: &'static str,
            deleted: i64,
        }
        let items = [
            Item {
                original: r"C:\work\same",
                deleted: 99,
            },
            Item {
                original: r"C:\work\same",
                deleted: 100,
            },
            Item {
                original: r"C:\work\same",
                deleted: 101,
            },
            Item {
                original: r"C:\work\other",
                deleted: 102,
            },
        ];
        let found = moved_item_index(
            &items,
            Some((7, 11)),
            100,
            |item| same_git_risk_path(Path::new(item.original), Path::new(r"C:\work\same")),
            |_| None,
            |item| item.deleted,
        );
        assert_eq!(found, Some(2));
    }

    #[test]
    fn moved_item_identity_uses_the_newest_match_after_start() {
        struct Item {
            original: &'static str,
            deleted: i64,
            identity: Option<(u64, u64)>,
        }
        let items = [
            Item {
                original: r"C:\work\same",
                deleted: 99,
                identity: Some((7, 11)),
            },
            Item {
                original: r"C:\work\same",
                deleted: 100,
                identity: Some((7, 11)),
            },
            Item {
                original: r"C:\work\same",
                deleted: 101,
                identity: Some((7, 11)),
            },
        ];
        let found = moved_item_index(
            &items,
            Some((7, 11)),
            100,
            |item| same_git_risk_path(Path::new(item.original), Path::new(r"C:\work\same")),
            |item| item.identity,
            |item| item.deleted,
        );
        assert_eq!(found, Some(2));
    }

    #[test]
    fn moved_item_zero_file_index_identity_is_treated_as_unknown() {
        struct Item {
            original: &'static str,
            deleted: i64,
            identity: Option<(u64, u64)>,
        }
        let items = [
            Item {
                original: r"C:\work\same",
                deleted: 100,
                identity: Some((7, 0)),
            },
            Item {
                original: r"C:\work\same",
                deleted: 101,
                identity: Some((7, 22)),
            },
        ];
        let found = moved_item_index(
            &items,
            Some((7, 0)),
            100,
            |item| same_git_risk_path(Path::new(item.original), Path::new(r"C:\work\same")),
            |item| item.identity,
            |item| item.deleted,
        );
        assert_eq!(found, Some(1));
    }

    /// The final component stays the operand. Canonicalizing the whole path
    /// would follow a symlink and report the repository it points at.
    #[cfg(unix)]
    #[test]
    fn a_symlink_operand_is_not_the_repository_it_points_at() {
        let top = std::env::temp_dir().join(format!("rtrash-operand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let repo = top.join("real").join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let links = top.join("links");
        std::fs::create_dir_all(&links).unwrap();
        let link = links.join("shortcut");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let op = operand_path(&link);
        let canon = crate::util::plain_path(&std::fs::canonicalize(&link).unwrap());
        assert_eq!(op.file_name(), Some(std::ffi::OsStr::new("shortcut")));
        assert_ne!(op, canon);
        assert!(std::fs::symlink_metadata(&op)
            .unwrap()
            .file_type()
            .is_symlink());
        let flagged = |p: &Path| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
                && crate::du_git::risky_repo_state(p).is_some()
        };
        assert!(!flagged(&op), "the symlink is not the repository");
        assert!(flagged(&canon), "the target directory is the repository");
        let via = top.join("via");
        std::os::unix::fs::symlink(top.join("real"), &via).unwrap();
        let through = operand_path(&via.join("repo"));
        assert_eq!(through.file_name(), Some(std::ffi::OsStr::new("repo")));
        assert!(
            flagged(&through),
            "a symlinked parent still names the repository"
        );
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn removed_line_names_the_bin_of_the_volume() {
        assert_eq!(
            removed_line(r"C:\mnt\data\a.txt", Some(Path::new(r"C:\mnt\data\"))),
            r"removed 'C:\mnt\data\a.txt' (Recycle Bin of C:\mnt\data\)"
        );
        assert_eq!(removed_line("a.txt", None), "removed 'a.txt'");
    }

    #[test]
    fn merge_git_risks_unions_same_path_instead_of_duplicating() {
        let dirty = crate::du_git::RiskyGit {
            dirty: true,
            unpushed: false,
            unknown: false,
        };
        let unpushed = crate::du_git::RiskyGit {
            dirty: false,
            unpushed: true,
            unknown: false,
        };
        let mut owned = vec![(PathBuf::from(r"C:\W\repo"), dirty)];
        merge_git_risks(
            &mut owned,
            vec![
                (PathBuf::from(r"\\?\c:\w\REPO"), unpushed),
                (PathBuf::from(r"C:\w\other"), dirty),
            ],
        );
        assert_eq!(owned.len(), 2);
        assert_eq!(
            owned[0],
            (
                PathBuf::from(r"C:\W\repo"),
                crate::du_git::RiskyGit {
                    dirty: true,
                    unpushed: true,
                    unknown: false,
                }
            )
        );
        assert_eq!(owned[1], (PathBuf::from(r"C:\w\other"), dirty));
        let pairs: Vec<(&Path, crate::du_git::RiskyGit)> = owned
            .iter()
            .map(|(path, work)| (path.as_path(), *work))
            .collect();
        let hint = crate::space::warning_hint(&pairs);
        assert!(hint.contains("uncommitted work is committed"), "{hint}");
        assert!(hint.contains("commits are pushed"), "{hint}");
    }

    #[test]
    fn same_git_risk_path_ignores_case_slashes_and_verbatim_prefix() {
        assert!(same_git_risk_path(
            Path::new(r"C:\Temp\PlainDir"),
            Path::new(r"C:\Temp\plaindir"),
        ));
        assert!(same_git_risk_path(
            Path::new(r"\\?\C:\Temp\PlainDir"),
            Path::new("c:/temp/plaindir/"),
        ));
        assert!(!same_git_risk_path(
            Path::new(r"C:\Temp\PlainDir"),
            Path::new(r"C:\Temp\OtherDir"),
        ));
    }

    #[test]
    fn drive_key_tells_drives_and_shares_apart() {
        let c = drive_key(Path::new(r"C:\Users\me\tmp"));
        assert_eq!(c, u64::from(b'C'));
        assert_eq!(drive_key(Path::new(r"c:/other")), c);
        assert_eq!(drive_key(Path::new(r"\\?\C:\x")), c);
        assert_ne!(drive_key(Path::new(r"D:\x")), c);
        let share = drive_key(Path::new(r"\\srv\Share\a"));
        assert_eq!(share, drive_key(Path::new(r"\\SRV\share\b\c")));
        assert_eq!(share, drive_key(Path::new(r"\\?\UNC\srv\share\d")));
        assert_ne!(share, drive_key(Path::new(r"\\srv\other")));
        assert_ne!(share, c);
        let v = serial_key(u32::from(b'C'));
        assert!(v != c && v != share && v & 1 << 63 == 0, "{v:x}");
        assert_ne!(serial_key(1), serial_key(2));
    }

    #[cfg(windows)]
    #[test]
    fn volume_key_reads_the_serial_of_the_temp_volume() {
        let t = std::env::temp_dir();
        let k = volume_key(&t);
        assert_ne!(k & 1 << 62, 0, "no serial for {}: {k:x}", t.display());
        assert_eq!(volume_key(&t.join("rtrash-no-such-dir")), k);
    }

    #[test]
    fn on_volume_takes_the_items_of_a_mounted_volume_apart_from_its_drive() {
        let ids: Vec<PathBuf> = [
            r"C:\$Recycle.Bin\S-1\$R1.txt",
            r"C:\mnt\data\$Recycle.Bin\S-1\$R2.txt",
            r"D:\$Recycle.Bin\S-1\$R3.txt",
            r"C:\mnt\data\$Recycle.Bin\S-1\$R4.txt",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        // The mounted folder is a volume of its own, as GetVolumePathNameW
        // and its serial would tell.
        let key = |p: &Path| {
            if p.to_string_lossy().starts_with(r"C:\mnt\data\") {
                serial_key(7)
            } else {
                drive_key(p)
            }
        };
        assert_eq!(on_volume(&ids, key, serial_key(7)), vec![1, 3]);
        assert_eq!(on_volume(&ids, key, drive_key(Path::new(r"C:\"))), vec![0]);
        assert_eq!(on_volume(&ids, key, 0), Vec::<usize>::new());
    }

    #[test]
    fn history_files_are_named_by_drive_letter_or_volume_serial() {
        assert!(!mounted_folder(r"C:\"));
        assert!(!mounted_folder("d:"));
        assert!(mounted_folder(r"C:\rtrash-mnt\"));
        assert_eq!(history_name(r"c:\", 0), "C.txt");
        assert_eq!(
            history_name(r"C:\rtrash-mnt\", serial_key(0x1234_abcd)),
            "vol-1234abcd.txt"
        );
    }

    #[test]
    fn empty_summary_json_matches_the_unix_fields() {
        assert_eq!(
            empty_summary_json(true, 2, 10, Some(2 * 86_400), None),
            r#"{"dry_run":true,"removed":2,"bytes":10,"days":2,"older_than_secs":172800,"max_size":null}"#
        );
        assert_eq!(
            empty_summary_json(false, 0, 0, Some(43_200), Some(5)),
            r#"{"dry_run":false,"removed":0,"bytes":0,"days":0.5,"older_than_secs":43200,"max_size":5}"#
        );
    }

    #[test]
    fn pick_oldest_takes_items_by_age_until_enough_goes() {
        let items = [(30, 5, 1), (10, 4, 1), (20, 100, 9), (40, 1, 1)];
        assert_eq!(pick_oldest(&items, (0, 0)), Vec::<usize>::new());
        assert_eq!(pick_oldest(&items, (4, 0)), vec![1]);
        assert_eq!(pick_oldest(&items, (5, 0)), vec![1, 2]);
        assert_eq!(pick_oldest(&items, (0, 11)), vec![1, 2, 0]);
        assert_eq!(pick_oldest(&items, (u64::MAX, 0)), vec![1, 2, 0, 3]);
    }

    #[test]
    fn recycle_i_v2_roundtrip() {
        let ft = FILETIME_UNIX_EPOCH + 86_400 * HUNDRED_NS_PER_SEC; // 1970-01-02
        let buf = encode_recycle_i_v2(Path::new(r"C:\Users\me\doc.txt"), 42, ft);
        let meta = parse_recycle_i(&buf).expect("parse");
        assert_eq!(meta.version, 2);
        assert_eq!(meta.size, 42);
        assert_eq!(meta.delete_filetime, ft);
        assert_eq!(meta.original, PathBuf::from(r"C:\Users\me\doc.txt"));
        assert_eq!(filetime_to_unix_epoch(ft), 86_400);
    }

    #[test]
    fn records_drop_verbatim_and_keep_long_paths() {
        let read = |orig: &str| {
            let buf = encode_recycle_i_v2(Path::new(orig), 1, FILETIME_UNIX_EPOCH);
            parse_recycle_i(&buf).expect("parse").original
        };
        assert_eq!(read(r"\\?\C:\a\b.txt"), PathBuf::from(r"C:\a\b.txt"));
        assert_eq!(
            read(r"\\?\UNC\srv\share\c"),
            PathBuf::from(r"\\srv\share\c")
        );
        assert_eq!(read(r"\\srv\share\d"), PathBuf::from(r"\\srv\share\d"));
        // A volume GUID path has no plain form.
        let guid = r"\\?\Volume{0b1c}\e";
        assert_eq!(read(guid), PathBuf::from(guid));
        // Version 2 counts its units, so a path past MAX_PATH reads whole.
        let d = "d".repeat(60);
        let long = format!(r"C:\{d}\{d}\{d}\{d}\{d}\f.txt");
        assert!(long.len() > 300);
        assert_eq!(read(&long), PathBuf::from(&long));
    }

    /// Hand-built records in the on-disk layout, not via the encoder, so
    /// a shared mistake in both cannot hide.
    #[test]
    fn recycle_i_parses_real_v1_and_v2_layouts() {
        let path = r"C:\Users\runneradmin\AppData\Local\Temp\rtrash-purge-6716-1.txt";
        let utf16: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let head = |v: u64| -> Vec<u8> {
            [v.to_le_bytes(), 7u64.to_le_bytes(), 9u64.to_le_bytes()].concat()
        };
        // v2: count of UTF-16 units with the NUL, then the path and NUL.
        let mut v2 = head(2);
        v2.extend_from_slice(&(path.encode_utf16().count() as u32 + 1).to_le_bytes());
        v2.extend_from_slice(&utf16);
        v2.extend_from_slice(&[0, 0]);
        let m = parse_recycle_i(&v2).expect("v2");
        assert_eq!((m.version, m.size, m.delete_filetime), (2, 7, 9));
        assert_eq!(m.original, PathBuf::from(path), "{:?}", m.original);
        // v1: the path in a 520-byte buffer padded with NULs and junk.
        let mut v1 = head(1);
        let mut buf = utf16.clone();
        buf.extend_from_slice(&[0, 0, b'x', 0, b'\r', 0]);
        buf.resize(520, 0);
        v1.extend_from_slice(&buf);
        let m = parse_recycle_i(&v1).expect("v1");
        assert_eq!(m.original, PathBuf::from(path), "{:?}", m.original);
        // A relative path or a control character is not a path to trust.
        let mut bad = head(2);
        let rel: Vec<u8> = "Temp\r\rx"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        bad.extend_from_slice(&5u32.to_le_bytes());
        bad.extend_from_slice(&rel);
        assert!(parse_recycle_i(&bad).is_none());
        let mut ctl = head(2);
        let s: Vec<u8> = "C:\\a\rb"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        ctl.extend_from_slice(&6u32.to_le_bytes());
        ctl.extend_from_slice(&s);
        assert!(parse_recycle_i(&ctl).is_none());
    }

    #[test]
    fn volume_guid_and_cap_note() {
        let name = r"\\?\Volume{0a1b2c3d-0000-0000-0000-100000000000}\";
        assert_eq!(
            volume_guid(name),
            Some("{0a1b2c3d-0000-0000-0000-100000000000}")
        );
        assert_eq!(volume_guid("C:\\"), None);
        let gib = 1u64 << 30;
        let q = BinQuota {
            max_bytes: Some(4 * gib),
            nuke_on_delete: false,
        };
        let want = format!("cap {}, 25% used", crate::util::format_bytes(4 * gib));
        assert_eq!(cap_note(gib, &q), want);
        assert_eq!(cap_note(gib, &BinQuota::default()), "");
        let nuke = BinQuota {
            max_bytes: Some(gib),
            nuke_on_delete: true,
        };
        assert!(cap_note(0, &nuke).contains("skip"));
        let zero = BinQuota {
            max_bytes: Some(0),
            nuke_on_delete: false,
        };
        assert!(cap_note(5, &zero).contains("skip"));
    }

    /// What a put refuses before the shell would delete it for good: no
    /// bin on the drive, the bin off, a cap of 0, or an item over the cap,
    /// set or taken as 5% of the drive.
    #[test]
    fn bin_refusal_names_each_case_where_the_shell_deletes_for_good() {
        let mib = 1u64 << 20;
        let set = BinQuota {
            max_bytes: Some(mib),
            nuke_on_delete: false,
        };
        assert_eq!(bin_cap(&set, Some(1000 * mib)), Some((mib, false)));
        assert_eq!(
            bin_cap(&BinQuota::default(), Some(100 * mib)),
            Some((5 * mib, true))
        );
        assert_eq!(bin_cap(&BinQuota::default(), None), None);
        let refusal = |has_bin, quota: &BinQuota, size| {
            bin_refusal(has_bin, quota, bin_cap(quota, Some(100 * mib)), size)
        };
        assert!(refusal(false, &set, 1).unwrap().contains("no Recycle Bin"));
        let off = BinQuota {
            max_bytes: None,
            nuke_on_delete: true,
        };
        assert!(refusal(true, &off, 1).unwrap().contains("turned off"));
        let zero = BinQuota {
            max_bytes: Some(0),
            nuke_on_delete: false,
        };
        assert!(refusal(true, &zero, 0).unwrap().contains("0 bytes"));
        assert_eq!(refusal(true, &set, mib), None);
        let over = refusal(true, &set, mib + 1).unwrap();
        assert!(over.starts_with("it is over the "), "{over}");
        assert!(!over.contains("5%"), "{over}");
        assert_eq!(refusal(true, &BinQuota::default(), 5 * mib), None);
        let default = refusal(true, &BinQuota::default(), 5 * mib + 1).unwrap();
        assert!(default.contains("5% of the drive"), "{default}");
    }

    /// The size walk for the cap check stops once the total is over the
    /// limit, and counts the whole tree when the limit is not reached.
    #[test]
    fn tree_bytes_upto_stops_past_the_limit() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-upto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        for (name, n) in [("one", 100usize), ("a/two", 200), ("a/b/three", 300)] {
            std::fs::write(top.join(name), vec![1u8; n]).unwrap();
        }
        assert_eq!(tree_bytes_upto(&top, u64::MAX), 600);
        assert_eq!(tree_bytes(&top), 600);
        assert!(tree_bytes_upto(&top, 150) > 150);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn bin_status_json_has_the_status_schema_with_nulls_and_cap_fields() {
        let rows = [
            BinStatusRow {
                root: "C:\\".into(),
                items: 3,
                bytes: 300,
                quota: BinQuota {
                    max_bytes: Some(4096),
                    nuke_on_delete: false,
                },
                space: Some(crate::space::Space {
                    total: 1000,
                    avail: 50,
                    inodes: None,
                    inodes_avail: None,
                }),
            },
            BinStatusRow {
                root: "D:\\mnt".into(),
                items: u64::MAX,
                bytes: 7,
                quota: BinQuota {
                    max_bytes: None,
                    nuke_on_delete: true,
                },
                space: None,
            },
        ];
        let doc = bin_status_json(&rows);
        let lines: Vec<&str> = doc.lines().collect();
        assert_eq!(
            lines[2],
            "    {\"path\":\"C:\\\\\",\"items\":3,\"bytes\":300,\"orphans\":null,\"dangling\":null,\
             \"fs_bytes\":1000,\"fs_free_bytes\":50,\"fs_inodes\":null,\"fs_free_inodes\":null,\
             \"fs_low\":true,\"cap_bytes\":4096,\"skips_bin\":false},"
        );
        assert_eq!(
            lines[3],
            "    {\"path\":\"D:\\\\mnt\",\"items\":18446744073709551615,\"bytes\":7,\
             \"orphans\":null,\"dangling\":null,\"cap_bytes\":null,\"skips_bin\":true}"
        );
        // Totals saturate rather than wrap.
        assert_eq!(lines[5], "  \"total_items\": 18446744073709551615,");
        assert_eq!(lines[6], "  \"total_bytes\": 307");
        assert_eq!(
            bin_status_json(&[]),
            crate::status_json::document(&[], 0, 0)
        );
    }

    #[test]
    fn index_files_and_drive_roots_come_from_the_payload_path() {
        assert_eq!(
            index_file_for(Path::new("bin/$RAB12CD.txt")),
            Some(PathBuf::from("bin/$IAB12CD.txt"))
        );
        assert_eq!(index_file_for(Path::new("bin/notes.txt")), None);
        let id = Path::new(r"d:\$Recycle.Bin\S-1-5-21-1\$RX1.txt");
        assert_eq!(drive_root_of(id), Some(PathBuf::from(r"D:\")));
        assert_eq!(drive_root_of(Path::new("relative")), None);
    }

    #[test]
    fn recycled_size_reads_the_index_and_walks_without_one() {
        let dir = std::env::temp_dir().join(format!("rtrash-bin-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("$RFOLDER/sub")).unwrap();
        std::fs::write(dir.join("$RFOLDER/a"), [0u8; 300]).unwrap();
        std::fs::write(dir.join("$RFOLDER/sub/b"), [0u8; 700]).unwrap();
        std::fs::write(dir.join("$RFILE.txt"), b"five!").unwrap();
        let index = encode_recycle_i_v2(Path::new(r"C:\x.txt"), 4242, FILETIME_UNIX_EPOCH);
        std::fs::write(dir.join("$IFILE.txt"), index).unwrap();
        // The index wins: Windows records the size at deletion.
        assert_eq!(recycled_size(&dir.join("$RFILE.txt")), 4242);
        // No index: the files under the folder.
        assert_eq!(recycled_size(&dir.join("$RFOLDER")), 1000);
        // A broken index falls back to the payload too.
        std::fs::write(dir.join("$IFOLDER"), [1u8; 3]).unwrap();
        assert_eq!(recycled_size(&dir.join("$RFOLDER")), 1000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn remove_forcing_clears_readonly_and_leaves_a_link_target() {
        let dir = std::env::temp_dir().join(format!("rtrash-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("nested");
        std::fs::create_dir_all(nested.join("inner")).unwrap();
        std::fs::write(nested.join("inner/f"), b"x").unwrap();
        std::fs::write(nested.join("f"), b"y").unwrap();
        let outside = dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"keep").unwrap();
        let _ = std::os::windows::fs::symlink_dir(&outside, nested.join("link"));
        for p in [
            nested.join("inner/f"),
            nested.join("inner"),
            nested.join("f"),
            nested.clone(),
        ] {
            let mut perms = std::fs::symlink_metadata(&p).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        remove_forcing(&nested).unwrap();
        assert!(!nested.exists());
        assert_eq!(std::fs::read(outside.join("precious")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restores_count_only_items_that_change_drive() {
        let p = PathBuf::from;
        let items = [
            (p("D:\\$Recycle.Bin\\S-1\\$R1"), p("C:\\a\\x"), 10),
            (p("D:\\$Recycle.Bin\\S-1\\$R2"), p("D:\\b"), 99),
            (p("E:\\$Recycle.Bin\\S-1\\$R3"), p("c:/y"), 5),
            (p("relative"), p("C:\\z"), 7),
        ];
        assert_eq!(cross_drive_needs(&items), [(p("C:\\"), 15)]);
    }

    #[test]
    fn restores_onto_a_mounted_folder_count_against_that_volume() {
        let p = PathBuf::from;
        // C:\mnt\data is a volume of its own, as GetVolumePathNameW tells.
        let root_of = |x: &Path| {
            let s = x.to_string_lossy();
            if s.starts_with(r"C:\mnt\data\") {
                Some(p(r"C:\mnt\data\"))
            } else {
                drive_root_of(x)
            }
        };
        let items = [
            (p(r"C:\$Recycle.Bin\S-1\$R1"), p(r"C:\mnt\data\x"), 10),
            (
                p(r"C:\mnt\data\$Recycle.Bin\S-1\$R2"),
                p(r"C:\mnt\data\y"),
                99,
            ),
            (p(r"C:\mnt\data\$Recycle.Bin\S-1\$R3"), p(r"C:\z"), 5),
        ];
        assert_eq!(
            cross_volume_needs(&items, root_of),
            [(p(r"C:\"), 5), (p(r"C:\mnt\data\"), 10)]
        );
        // By drive letter alone, all three look like moves on C.
        assert_eq!(cross_drive_needs(&items), []);
    }

    #[test]
    fn bin_filters_parse_like_the_freedesktop_ones_and_apply() {
        let args: Vec<String> = ["--older-than=1", "-n", "--larger-than", "1K", "pat"]
            .map(String::from)
            .to_vec();
        let mut rest = Vec::new();
        let f = parse_with_filters("t", &args, |a| {
            rest.push(a.to_string());
            None
        })
        .unwrap();
        assert_eq!(rest, ["-n", "pat"]);
        assert_eq!(
            (f.age.older_than, f.size.larger_than),
            (Some(86_400), Some(1024))
        );
        let now = crate::util::now_epoch();
        let items = vec![
            (now - 3 * 86_400, 4096u64),
            (now - 60, 4096),
            (now - 3 * 86_400, 10),
        ];
        let kept = f.apply(items, |it| it.0, |it| it.1);
        assert_eq!(kept, [(now - 3 * 86_400, 4096)]);
        // No size bound: sizes are never asked for.
        let age_only = BinFilters {
            age: crate::filters::AgeFilter {
                older_than: None,
                newer_than: Some(86_400),
            },
            ..BinFilters::default()
        };
        let kept = age_only.apply(
            vec![now - 60, now - 9 * 86_400],
            |t| *t,
            |_| panic!("sized"),
        );
        assert_eq!(kept, [now - 60]);
        let bad = |a: &[&str]| {
            let a: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            parse_with_filters("t", &a, |_| None).unwrap_err()
        };
        assert_eq!(bad(&["--newer-than=x"]), 2);
        assert_eq!(bad(&["--larger-than=2K", "--smaller-than=1K"]), 2);
        let stop = parse_with_filters("t", &["--help".to_string()], |_| Some(0));
        assert_eq!(stop.unwrap_err(), 0);
    }

    #[test]
    fn recycle_i_rejects_short() {
        assert!(parse_recycle_i(&[0u8; 8]).is_none());
    }

    #[test]
    fn filetime_matches_a_known_date() {
        // 2026-01-01T00:00:00Z: 11644473600 s after 1601 plus the Unix time.
        assert_eq!(
            filetime_to_unix_epoch(134_116_992_000_000_000),
            1_767_225_600
        );
    }

    #[test]
    fn filetime_epoch_zero() {
        assert_eq!(filetime_to_unix_epoch(FILETIME_UNIX_EPOCH), 0);
        assert_eq!(filetime_to_unix_epoch(0), 0);
    }

    #[test]
    fn restore_payload_keeps_the_extension_and_drops_the_index() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-ext-{}", std::process::id()));
        let bin = top.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let payload = bin.join("$RAB12CD.txt");
        let index = bin.join("$IAB12CD.txt");
        std::fs::write(&payload, b"hello").unwrap();
        std::fs::write(&index, b"meta").unwrap();
        let dest = top.join("sub").join("notes.txt");
        restore_payload(&payload, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        assert!(!payload.exists());
        assert!(!index.exists());
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn restore_payload_moves_a_directory() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-dir-{}", std::process::id()));
        std::fs::create_dir_all(&top).unwrap();
        let payload = top.join("$RAB12CD");
        std::fs::create_dir(&payload).unwrap();
        std::fs::write(payload.join("a.txt"), b"a").unwrap();
        let dest = top.join("dir");
        restore_payload(&payload, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"a");
        assert!(!payload.exists());
        std::fs::remove_dir_all(&top).unwrap();
    }

    /// The copy for a restore to another volume, which keeps a list of
    /// the pairs left instead of recursing: each level and file arrives.
    #[test]
    fn copy_tree_copies_every_level_of_a_folder() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let src = top.join("src");
        let deep = src.join("a/b/c");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(src.join("top.txt"), b"t").unwrap();
        std::fs::write(deep.join("leaf.txt"), b"leaf").unwrap();
        std::fs::create_dir(src.join("a/empty")).unwrap();
        let dst = top.join("dst");
        copy_tree(&src, &dst).unwrap();
        assert_eq!(std::fs::read(dst.join("top.txt")).unwrap(), b"t");
        assert_eq!(std::fs::read(dst.join("a/b/c/leaf.txt")).unwrap(), b"leaf");
        assert!(dst.join("a/empty").is_dir());
        std::fs::remove_dir_all(&top).unwrap();
    }

    /// 34(i): the copy makes a symlink again, to the same target, and
    /// does not copy what it names.
    #[cfg(unix)]
    #[test]
    fn copy_tree_makes_a_symlink_again() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let src = top.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink("target-name", src.join("link")).unwrap();
        let dst = top.join("dst");
        copy_tree(&src, &dst).unwrap();
        let link = dst.join("link");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("target-name"));
        std::fs::remove_dir_all(&top).unwrap();
    }

    /// 34(i): the copy makes a junction again, to the same folder, and does
    /// not copy what it names; a volume mount point is not one to make.
    #[cfg(windows)]
    #[test]
    fn copy_tree_makes_a_junction_again() {
        let top = std::env::temp_dir().join(format!("rtrash-rp-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let target = top.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("t.txt"), b"t").unwrap();
        let src = top.join("src");
        std::fs::create_dir_all(&src).unwrap();
        make_junction(&src.join("link"), &target).unwrap();
        let dst = top.join("dst");
        copy_tree(&src, &dst).unwrap();
        let link = dst.join("link");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            std::fs::canonicalize(&link).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );
        assert!(names_a_volume(Path::new(r"\\?\Volume{12-ab}\")));
        assert!(!names_a_volume(&target));
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn path_key_reads_a_volume_guid_as_its_mount_point() {
        let mounts = vec![(
            r"\\?\Volume{1234-ab}\".to_string(),
            r"C:\rtrash-mnt\".to_string(),
        )];
        assert_eq!(
            path_key(r"\\?\Volume{1234-AB}\Run-A.txt", &mounts),
            path_key(r"C:\rtrash-mnt\run-a.txt", &mounts)
        );
        assert_eq!(
            path_key(r"\\?\Volume{1234-ab}\d\x.txt", &mounts),
            r"C:\RTRASH-MNT\D\X.TXT"
        );
    }

    #[test]
    fn path_key_strips_verbatim_and_case() {
        assert_eq!(path_key(r"\\?\C:\Users\A\B.TXT", &[]), r"C:\USERS\A\B.TXT");
        assert_eq!(path_key(r"\\?\UNC\srv\share\f", &[]), r"\\SRV\SHARE\F");
        assert_eq!(path_key("C:/x/y/", &[]), r"C:\X\Y");
        assert_eq!(path_key(r"C:\", &[]), r"C:\");
        // NTFS keeps U+212A apart from `k`, and `ß` apart from `ss`.
        assert_ne!(
            path_key("C:\\\u{212A}.txt", &[]),
            path_key(r"C:\k.txt", &[])
        );
        assert_ne!(path_key("C:\\\u{00DF}", &[]), path_key(r"C:\ss", &[]));
        assert_eq!(
            path_key(r"C:\Temp\x.txt", &[]),
            path_key(r"c:\temp\X.TXT", &[])
        );
    }

    /// `dir_forms` follows a junction. The path as typed stays narrow, and
    /// the canonical form of a junction to a drive root is that root. The
    /// mass guard refuses the root, a UNC share root and an empty key.
    #[test]
    fn a_canonical_drive_root_key_is_a_mass_prefix() {
        let typed = path_key(r"C:\safe-junction", &[]);
        let canonical = path_key(r"C:\", &[]);
        assert_eq!(typed, r"C:\SAFE-JUNCTION");
        assert_eq!(canonical, r"C:\");
        assert!(!mass_canonical_key(&typed));
        assert!(mass_canonical_key(&canonical));
        assert!(mass_canonical_key(&path_key("C:", &[])));
        assert!(mass_canonical_key(&path_key(r"\\?\C:\", &[])));
        assert_eq!(path_key(r"\\server\share\", &[]), r"\\SERVER\SHARE");
        assert!(mass_canonical_key(&path_key(r"\\server\share\", &[])));
        assert!(mass_canonical_key(&path_key(r"\\?\UNC\Server\Share", &[])));
        assert!(mass_canonical_key(&path_key(r"\\server", &[])));
        assert!(mass_canonical_key(&path_key("", &[])));
        assert!(mass_canonical_key(&path_key(r"\", &[])));
        assert!(!mass_canonical_key(&path_key(
            r"C:\safe-junction\keep.txt",
            &[]
        )));
        assert!(!mass_canonical_key(&path_key(r"D:\work", &[])));
        assert!(!mass_canonical_key(&path_key(r"\\server\share\dir", &[])));
        let keys = [typed, canonical.clone()];
        assert!(keys.iter().any(|k| mass_canonical_key(k)));
        let item = path_key(r"C:\Users\a\file.txt", &[]);
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &item,
            &keys
        ));
        assert!(!win_path_matches(
            crate::filters::Match::Prefix,
            &path_key(r"D:\x.txt", &[]),
            &keys
        ));
        // The root matches every item on its drive and nothing on another.
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &item,
            &[canonical]
        ));
    }

    /// A prefix keeps the final component, so a junction named `vendor`
    /// does not take the directory it points at. A drive-root key still
    /// matches every item on that drive.
    #[test]
    fn a_prefix_keeps_its_last_component() {
        // Slashes, so the split is the same on Linux as on Windows.
        let forms = forms_keeping_last(Path::new("/work/vendor"), Some(Path::new("/work")));
        let keys: Vec<String> = forms
            .iter()
            .map(|f| path_key(&f.to_string_lossy(), &[]))
            .collect();
        assert!(keys.iter().all(|k| k.ends_with(r"\VENDOR")), "{keys:?}");
        assert!(!win_path_matches(
            crate::filters::Match::Prefix,
            &path_key(r"C:\Users\me\a.txt", &[]),
            &keys
        ));
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &path_key("/work/vendor/a.txt", &[]),
            &keys
        ));
        assert!(!mass_canonical_key(&path_key(r"C:\Users\me", &[])));
        assert!(mass_canonical_key(&path_key(r"C:\", &[])));
    }

    /// The canonical target of a junction to a drive root is a mass key.
    /// The junction's own name, and every form that keeps that name, is not.
    #[test]
    fn a_canonical_volume_key_is_mass_only_for_the_target() {
        assert!(canonical_volume_key(Path::new(r"C:\"), &[]).is_some());
        assert!(canonical_volume_key(Path::new(r"\\server\share"), &[]).is_some());
        assert!(canonical_volume_key(Path::new(r"C:\safe-junction"), &[]).is_none());
        let forms = forms_keeping_last(Path::new(r"C:\safe-junction"), Some(Path::new(r"C:\")));
        assert!(
            forms.iter().all(|f| canonical_volume_key(f, &[]).is_none()),
            "{forms:?}"
        );
    }

    /// Two originals that share a match key are one exact selection, and
    /// so are a short name and the long name of the same parent.
    #[test]
    fn one_place_spelled_two_ways_is_one_exact_selection() {
        let typed = PathBuf::from(r"C:\Temp\x.txt");
        let other = PathBuf::from(r"c:\temp\X.TXT");
        assert!(!crate::rm_match::refuse_ambiguous(
            "rtrash",
            [typed.as_path(), other.as_path()],
            false
        ));
        let key = path_key(r"C:\Temp\x.txt", &[]);
        assert_eq!(key, path_key(r"c:\temp\X.TXT", &[]));
        let items = vec![(key.clone(), typed), (key.clone(), other)];
        let groups = vec![vec![key]];
        assert!(crate::rm_match::refuse_ambiguous_keys(
            "rtrash", &groups, &items, false
        ));
        assert!(!crate::rm_match::refuse_ambiguous_keys(
            "rtrash", &groups, &items, true
        ));
        let short = path_key(r"C:\Users\RUNNER~1\x.txt", &[]);
        let long = path_key(r"C:\Users\runneradmin\x.txt", &[]);
        assert_ne!(short, long);
        let items = vec![
            (short.clone(), PathBuf::from(r"C:\Users\RUNNER~1\x.txt")),
            (long.clone(), PathBuf::from(r"C:\Users\runneradmin\x.txt")),
        ];
        let groups = vec![vec![short, long]];
        assert!(crate::rm_match::refuse_ambiguous_keys(
            "rtrash", &groups, &items, false
        ));
    }

    #[test]
    fn win_path_matches_exact_and_prefix_by_normalized_key() {
        let exact = vec![path_key(r"\\?\C:\Users\Alice\In\x.txt", &[])];
        let orig = path_key("c:/users/alice/in/x.txt", &[]);
        assert!(win_path_matches(
            crate::filters::Match::Exact,
            &orig,
            &exact
        ));
        let sibling = path_key(r"C:\Users\Alice\In\x.txt.bak", &[]);
        assert!(!win_path_matches(
            crate::filters::Match::Exact,
            &sibling,
            &exact
        ));

        let prefix = vec![path_key(r"C:\Users\Alice\In\", &[])];
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &orig,
            &prefix
        ));
        let dir_itself = path_key(r"c:\users\alice\in", &[]);
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &dir_itself,
            &prefix
        ));
        let nearby = path_key(r"C:\Users\Alice\Inbox\x.txt", &[]);
        assert!(!win_path_matches(
            crate::filters::Match::Prefix,
            &nearby,
            &prefix
        ));

        let drive = vec![path_key(r"C:\", &[])];
        assert!(win_path_matches(
            crate::filters::Match::Prefix,
            &orig,
            &drive
        ));
        assert!(!win_path_matches(
            crate::filters::Match::Prefix,
            &path_key(r"D:\x.txt", &[]),
            &drive
        ));
    }

    /// A `$I` record whose name holds an unpaired surrogate (valid on
    /// NTFS) as raw little-endian units.
    fn record_with_lone_surrogate() -> Vec<u8> {
        let units: Vec<u16> = r"C:\d\a"
            .encode_utf16()
            .chain([0xD800])
            .chain(".txt".encode_utf16())
            .collect();
        let mut b = vec![0u8; 0x1C];
        b[0] = 2;
        b[0x18..0x1C].copy_from_slice(&(units.len() as u32 + 1).to_le_bytes());
        for u in units.iter().chain([&0u16]) {
            b.extend_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[cfg(windows)]
    #[test]
    fn lone_surrogate_name_parses_exactly_on_windows() {
        use std::os::windows::ffi::OsStrExt;
        let m = parse_recycle_i(&record_with_lone_surrogate()).expect("parsed");
        let units: Vec<u16> = m.original.as_os_str().encode_wide().collect();
        assert_eq!(units[6], 0xD800);
        assert!(m.original.to_string_lossy().ends_with(".txt"));
    }

    #[cfg(not(windows))]
    #[test]
    fn lone_surrogate_name_is_skipped_off_windows() {
        assert!(parse_recycle_i(&record_with_lone_surrogate()).is_none());
    }

    #[test]
    fn scan_bin_dir_pairs_records_with_payloads() {
        let dir = std::env::temp_dir().join(format!("rtrash-scanbin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ft = |s: u64| FILETIME_UNIX_EPOCH + s * 10_000_000;
        let put = |id: &str, orig: &str, secs: u64| {
            std::fs::write(dir.join(format!("$R{id}")), b"x").unwrap();
            let rec = encode_recycle_i_v2(Path::new(orig), 1, ft(secs));
            std::fs::write(dir.join(format!("$I{id}")), rec).unwrap();
        };
        put("BBBBBB.txt", r"C:\b\new.txt", 200);
        put("AAAAAA.txt", r"C:\a\old.txt", 100);
        // A record without its payload, a payload without its record and
        // a damaged record are skipped; the rest still list.
        std::fs::write(
            dir.join("$ICCCCCC.txt"),
            encode_recycle_i_v2(Path::new(r"C:\gone.txt"), 1, ft(50)),
        )
        .unwrap();
        std::fs::write(dir.join("$RDDDDDD"), b"x").unwrap();
        std::fs::write(dir.join("$REEEEEE"), b"x").unwrap();
        std::fs::write(dir.join("$IEEEEEE"), b"junk").unwrap();
        std::fs::write(dir.join("desktop.ini"), b"x").unwrap();
        let got = scan_bin_dir(&dir);
        let originals: Vec<String> = got
            .iter()
            .map(|r| r.original.to_string_lossy().into_owned())
            .collect();
        assert_eq!(originals, [r"C:\a\old.txt", r"C:\b\new.txt"]);
        assert_eq!(got[0].payload, dir.join("$RAAAAAA.txt"));
        assert_eq!(got[0].deleted, 100);
        // The three left out are counted: the dangling CCCCCC, the orphan
        // DDDDDD and the damaged EEEEEE; desktop.ini is not an entry.
        let counted = scan_bin_dir_counted(&dir);
        assert_eq!(counted.records, got);
        assert_eq!(counted.skipped, 3);
        // A $I name that is a folder cannot be read, so it counts too.
        std::fs::create_dir(dir.join("$IFFFFFF")).unwrap();
        std::fs::write(dir.join("$RFFFFFF"), b"x").unwrap();
        let counted = scan_bin_dir_counted(&dir);
        assert_eq!(counted.records, got);
        assert_eq!(counted.skipped, 4);
        assert!(scan_bin_dir(&dir.join("missing")).is_empty());
        assert_eq!(scan_bin_dir_counted(&dir.join("missing")).skipped, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unlisted_hint_names_status_check_only_when_something_was_skipped() {
        assert_eq!(unlisted_hint("rtrash", 0), None);
        assert_eq!(
            unlisted_hint("rtrash", 1).as_deref(),
            Some(
                "rtrash: 1 Recycle Bin entry could not be listed; \
                 `rtrash status --check` shows it"
            )
        );
        assert_eq!(
            unlisted_hint("trash-list", 3).as_deref(),
            Some(
                "trash-list: 3 Recycle Bin entries could not be listed; \
                 `rtrash status --check` shows them"
            )
        );
    }

    /// A record that cannot be read is named and kept. The open has to
    /// fail: building `BinProblem::Unread` by hand would still pass if
    /// `read_bin_index` mapped that error to `Bad`, which `--fix` removes.
    #[test]
    fn an_unreadable_record_is_kept() {
        let dir = std::env::temp_dir().join(format!("rtrash-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("$IUNREAD.txt");
        std::fs::write(&record, b"not a record").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // SAFETY: geteuid has no preconditions. Root can still read a
            // mode 000 file, and dropping euid would hit other tests.
            if unsafe { libc::geteuid() } == 0 {
                let _ = std::fs::remove_dir_all(&dir);
                crate::test_skip::skip("root reads a mode 000 file; skipping");
                return;
            }
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        #[cfg(windows)]
        let _hold = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&record)
                .unwrap()
        };
        let got = read_bin_index(&record);
        let IndexRead::Unread(why) = &got else {
            panic!("an unreadable $I mapped to {got:?}");
        };
        assert!(why.contains("cannot be read"), "{why}");
        let problems = check_bin_dir(&dir);
        let Some(problem) = problems
            .iter()
            .find(|p| matches!(p, BinProblem::Unread { .. }))
        else {
            panic!("check did not keep an unread record: {problems:?}");
        };
        assert!(problem.fix_target().is_none(), "{problem:?}");
        let line = problem.line();
        assert!(line.starts_with("unreadable:"), "{line}");
        assert!(line.contains("kept"), "{line}");
        assert!(problems
            .iter()
            .all(|p| !matches!(p, BinProblem::BadRecord { .. })));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o644));
        }
        #[cfg(windows)]
        drop(_hold);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreachable `$R` is its own kept line. `is_gone` is false there,
    /// so `--fix` must not remove the `$I`. The seam makes one sibling
    /// unreachable while the record still stats.
    #[test]
    #[cfg(debug_assertions)]
    fn an_unreachable_payload_is_reported_and_kept() {
        let dir = std::env::temp_dir().join(format!("rtrash-bineio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("$IEIO.txt");
        let payload = dir.join("$REIO.txt");
        std::fs::write(
            &record,
            encode_recycle_i_v2(Path::new(r"C:\eio.txt"), 1, FILETIME_UNIX_EPOCH),
        )
        .unwrap();
        std::fs::write(&payload, b"still here").unwrap();
        let old = std::env::var_os("RTRASH_TEST_LOOK_IO");
        struct PutBack(Option<std::ffi::OsString>);
        impl Drop for PutBack {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("RTRASH_TEST_LOOK_IO", v),
                    None => std::env::remove_var("RTRASH_TEST_LOOK_IO"),
                }
            }
        }
        let _back = PutBack(old);
        std::env::set_var("RTRASH_TEST_LOOK_IO", &payload);
        let scan = scan_bin_dir_counted(&dir);
        assert!(scan.records.is_empty());
        assert_eq!(scan.skipped, 1);
        let problems = check_bin_dir(&dir);
        assert_eq!(problems.len(), 1, "{problems:?}");
        match &problems[0] {
            BinProblem::Unreached { record: got, why } => {
                assert_eq!(got, &record);
                // The seam's text, not an OS strerror. glibc says
                // "Input/output error", musl says "I/O error (os error 5)",
                // and Windows uses 5 for access denied.
                assert_eq!(why, "rtrash test: stat failed", "{why}");
            }
            other => panic!("expected an unreached payload, got {other:?}"),
        }
        let line = problems[0].line();
        assert!(line.starts_with("unreadable:"), "{line}");
        assert!(line.contains("kept"), "{line}");
        assert!(line.contains("payload"), "{line}");
        assert!(line.contains("rtrash test: stat failed"), "{line}");
        assert!(problems[0].fix_target().is_none());
        let _ = check_bins("t", std::slice::from_ref(&dir), true, false);
        assert!(record.exists(), "an unreachable payload is not dangling");
        assert!(payload.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bin directory that denies search makes both the `$I` and the `$R`
    /// unstatable. That is unread, not stray and not an orphan, and `--fix`
    /// keeps the record.
    #[cfg(unix)]
    #[test]
    fn an_unsearchable_bin_keeps_its_record() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions. Root searches a mode 0600
        // directory, so the stat failure this test needs does not happen.
        if unsafe { libc::geteuid() } == 0 {
            crate::test_skip::skip("root searches a mode 0600 directory; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rtrash-binshut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("$ISHUT.txt");
        let payload = dir.join("$RSHUT.txt");
        std::fs::write(
            &record,
            encode_recycle_i_v2(Path::new(r"C:\shut.txt"), 1, FILETIME_UNIX_EPOCH),
        )
        .unwrap();
        std::fs::write(&payload, b"payload").unwrap();
        struct OpenDir(std::path::PathBuf);
        impl Drop for OpenDir {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _open = OpenDir(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o600)).unwrap();
        let problems = check_bin_dir(&dir);
        assert_eq!(problems.len(), 1, "{problems:?}");
        match &problems[0] {
            BinProblem::Unread { record: got, why } => {
                assert_eq!(got, &record);
                assert!(why.contains("cannot be read"), "{why}");
            }
            other => panic!("an unstatable record is unread, not {other:?}"),
        }
        let line = problems[0].line();
        assert!(line.starts_with("unreadable:"), "{line}");
        assert!(line.contains("kept"), "{line}");
        assert!(!line.contains("not a record file"), "{line}");
        assert!(problems[0].fix_target().is_none());
        let _ = check_bins("t", std::slice::from_ref(&dir), true, false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(record.exists());
        assert!(payload.exists());
    }

    /// `read_bin_index` takes what the check takes: a record file that
    /// parses. A link to a good record, a folder, a record padded past
    /// the cap and junk are left out of the scan, which counts one entry
    /// for each problem the check reports.
    #[test]
    fn scan_and_check_reject_the_same_index_names() {
        let dir = std::env::temp_dir().join(format!("rtrash-binidx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let w = |name: &str, body: &[u8]| std::fs::write(dir.join(name), body).unwrap();
        let rec = |orig: &str| encode_recycle_i_v2(Path::new(orig), 1, FILETIME_UNIX_EPOCH);
        w("$RAAAAAA.txt", b"x");
        w("$IAAAAAA.txt", &rec(r"C:\a.txt"));
        // Padding after the path still parses; only the size rejects it.
        let mut big = rec(r"C:\big.txt");
        big.resize(I_RECORD_CAP as usize + 1, 0);
        assert!(parse_recycle_i(&big).is_some());
        w("$RBIGBIG.txt", b"x");
        w("$IBIGBIG.txt", &big);
        w("$RJUNKJU", b"x");
        w("$IJUNKJU", b"junk");
        w("$RDIRDIR", b"x");
        std::fs::create_dir(dir.join("$IDIRDIR")).unwrap();
        let at = |name: &str| dir.join(name);
        assert!(matches!(
            read_bin_index(&at("$IAAAAAA.txt")),
            IndexRead::Record(m) if m.original == Path::new(r"C:\a.txt")
        ));
        assert_eq!(
            read_bin_index(&at("$IBIGBIG.txt")),
            IndexRead::Bad("larger than any $I record".to_string())
        );
        assert_eq!(
            read_bin_index(&at("$IJUNKJU")),
            IndexRead::Bad("cannot be parsed as a $I record".to_string())
        );
        assert_eq!(read_bin_index(&at("$IDIRDIR")), IndexRead::NotAFile);
        assert!(matches!(
            read_bin_index(&at("$IMISSING")),
            IndexRead::Unread(why) if why.contains("cannot be read")
        ));
        #[cfg(unix)]
        {
            w("$RLINKLI.txt", b"x");
            std::os::unix::fs::symlink(at("$IAAAAAA.txt"), at("$ILINKLI.txt")).unwrap();
            assert_eq!(read_bin_index(&at("$ILINKLI.txt")), IndexRead::NotAFile);
        }
        let scan = scan_bin_dir_counted(&dir);
        let originals: Vec<&Path> = scan.records.iter().map(|r| r.original.as_path()).collect();
        assert_eq!(originals, [Path::new(r"C:\a.txt")]);
        let problems = check_bin_dir(&dir);
        assert_eq!(scan.skipped, problems.len() as u64, "{problems:?}");
        let expected = if cfg!(unix) { 4 } else { 3 };
        assert_eq!(scan.skipped, expected, "{problems:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `status --check` on a Recycle Bin folder: the records in name
    /// order, then the orphans; a check and a dry run change nothing, and
    /// `--fix` removes only the dangling and bad records, so their
    /// payloads turn up as orphans.
    #[test]
    fn check_bin_dir_sorts_problems_and_fix_removes_only_records() {
        let dir = std::env::temp_dir().join(format!("rtrash-checkbin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let w = |name: &str, body: &[u8]| std::fs::write(dir.join(name), body).unwrap();
        let rec = |orig: &str| encode_recycle_i_v2(Path::new(orig), 1, FILETIME_UNIX_EPOCH);
        w("$RAAAAAA.txt", b"x");
        w("$IAAAAAA.txt", &rec(r"C:\a.txt"));
        w("$RBBBBBB", b"x");
        w("$IBBBBBB", &[0u8; I_RECORD_CAP as usize + 1]);
        w("$ICCCCCC.txt", &rec(r"C:\gone.txt"));
        w("$RDDDDDD", b"x");
        w("$REEEEEE", b"x");
        w("$IEEEEEE", b"junk");
        std::fs::create_dir(dir.join("$IFFFFFF")).unwrap();
        w("desktop.ini", b"x");
        let bad = |name: &str, why: &str| BinProblem::BadRecord {
            record: dir.join(name),
            why: why.to_string(),
        };
        let found = vec![
            bad("$IBBBBBB", "larger than any $I record"),
            BinProblem::Dangling {
                record: dir.join("$ICCCCCC.txt"),
                origin: PathBuf::from(r"C:\gone.txt"),
            },
            bad("$IEEEEEE", "cannot be parsed as a $I record"),
            BinProblem::Stray {
                path: dir.join("$IFFFFFF"),
            },
            BinProblem::Orphan {
                payload: dir.join("$RDDDDDD"),
            },
        ];
        assert_eq!(check_bin_dir(&dir), found);
        let prefixes: Vec<String> = found
            .iter()
            .map(|p| p.line().split(':').next().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            prefixes,
            ["bad record", "dangling", "bad record", "stray", "orphan"]
        );
        let fixable = found.iter().filter(|p| p.fix_target().is_some()).count();
        assert_eq!(fixable, 3);
        let dirs = [dir.clone()];
        // A check and a dry run remove nothing, so they name no folder
        // for the history.
        assert_eq!(check_bins("t", &dirs, false, false), (1, Vec::new()));
        assert_eq!(check_bins("t", &dirs, true, true), (1, Vec::new()));
        assert_eq!(check_bin_dir(&dir), found);
        // The guards are the integration tests' business; a set one here
        // would refuse the fix.
        let guarded = [
            "RTRASH_NO_PERMANENT",
            "RTRASH_MAX_PERMANENT",
            "RTRASH_ALLOW_ROOTS",
        ]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()));
        if !guarded {
            assert_eq!(check_bins("t", &dirs, true, false), (0, vec![dir.clone()]));
            // Nothing is left to fix, so a second fix names no folder.
            assert_eq!(check_bins("t", &dirs, true, false).1, Vec::<PathBuf>::new());
            let orphan = |name: &str| BinProblem::Orphan {
                payload: dir.join(name),
            };
            assert_eq!(
                check_bin_dir(&dir),
                [
                    BinProblem::Stray {
                        path: dir.join("$IFFFFFF")
                    },
                    orphan("$RBBBBBB"),
                    orphan("$RDDDDDD"),
                    orphan("$REEEEEE"),
                ]
            );
            assert!(dir.join("$IAAAAAA.txt").exists() && dir.join("desktop.ini").exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bin_dir_roots_name_each_volume_once_and_skip_bare_folders() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(
            bin_dir_root(&p("vol/$Recycle.Bin/S-1-5-21-1")),
            Some(p("vol"))
        );
        assert_eq!(
            bin_dir_root(&p("vol/$RECYCLE.BIN/S-1-5-21-1")),
            Some(p("vol"))
        );
        assert_eq!(bin_dir_root(&p("vol/bin")), None);
        assert_eq!(bin_dir_root(&p("S-1-5-21-1")), None);
        let dirs = [
            p("a/$Recycle.Bin/S-1"),
            p("bare"),
            p("b/$Recycle.Bin/S-1"),
            p("a/$Recycle.Bin/S-1"),
        ];
        assert_eq!(bin_dir_roots(&dirs), [p("a"), p("b")]);
        assert!(bin_dir_roots(&[]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn scan_bin_dir_keeps_a_payload_name_that_is_not_text() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("rtrash-scanbin-raw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = dir.join(std::ffi::OsStr::from_bytes(b"$RABCDEF.\xe9"));
        let i = dir.join(std::ffi::OsStr::from_bytes(b"$IABCDEF.\xe9"));
        // APFS and some other file systems refuse names that are not
        // UTF-8 (EILSEQ); there is nothing to check then.
        if let Err(e) = std::fs::write(&r, b"x") {
            if e.raw_os_error() == Some(libc::EILSEQ)
                || e.kind() == std::io::ErrorKind::InvalidInput
            {
                crate::test_skip::skip(&format!("skipped: the file system refused the name: {e}"));
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            panic!("cannot write {r:?}: {e}");
        }
        std::fs::write(
            &i,
            encode_recycle_i_v2(Path::new(r"C:\odd"), 1, FILETIME_UNIX_EPOCH),
        )
        .unwrap();
        let got = scan_bin_dir(&dir);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, r);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recheck_bin_item_reads_the_record_again() {
        use crate::util::Stale;
        let dir = std::env::temp_dir().join(format!("rtrash-binre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ft = FILETIME_UNIX_EPOCH + 50 * 10_000_000;
        let rec = |orig: &str| encode_recycle_i_v2(Path::new(orig), 1, ft);
        let payload = dir.join("$RAB12CD.txt");
        std::fs::write(&payload, b"x").unwrap();
        std::fs::write(dir.join("$IAB12CD.txt"), rec(r"C:\a.txt")).unwrap();
        let was_a = |o: &Path| o == Path::new(r"C:\a.txt");
        assert_eq!(recheck_bin_item(&payload, 50, was_a), Ok(()));
        assert_eq!(recheck_bin_item(&payload, 51, was_a), Err(Stale::Changed));
        // Another item took the name: its record gives another original.
        std::fs::write(dir.join("$IAB12CD.txt"), rec(r"C:\b.txt")).unwrap();
        assert_eq!(recheck_bin_item(&payload, 50, was_a), Err(Stale::Changed));
        std::fs::remove_file(&payload).unwrap();
        assert_eq!(recheck_bin_item(&payload, 50, was_a), Err(Stale::Gone));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
