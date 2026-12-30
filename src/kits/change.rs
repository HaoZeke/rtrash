//! When a file last changed, as Windows tells it. An edit can put back the
//! length and the last write time of a file, and the creation time stays, so
//! only the change time shows it. std does not give that one.

use std::path::Path;

/// What a volume must say of itself. By MS-FSA, NTFS and ReFS set this flag,
/// and both keep a change time. FAT and exFAT set neither. Samba does not set
/// it, and it gives the last write time as the change time.
#[cfg(any(windows, test))]
const FILE_SUPPORTS_USN_JOURNAL: u32 = 0x0200_0000;

/// Whether the file system of `dir` gives each file a time that every edit
/// moves. Debug builds take `RTRASH_TEST_KITS_CHANGE_TIME` for the answer.
pub fn is_kept_in(dir: &Path) -> bool {
    if cfg!(debug_assertions) {
        if let Some(set) = std::env::var_os("RTRASH_TEST_KITS_CHANGE_TIME") {
            return set == "1";
        }
    }
    #[cfg(windows)]
    return keeps(flags_of_volume(dir));
    #[cfg(not(windows))]
    {
        let _ = dir;
        true
    }
}

#[cfg(any(windows, test))]
fn keeps(flags: Option<u32>) -> bool {
    flags.is_some_and(|f| f & FILE_SUPPORTS_USN_JOURNAL != 0)
}

/// `raw`, in steps of 100 ns since 1601, as seconds and nanoseconds since
/// 1970. A file system without a change time gives 0.
#[cfg(any(windows, test))]
pub fn since_epoch(raw: Option<i64>) -> Option<(i64, i64)> {
    const TICKS: i64 = 10_000_000;
    const UNIX_EPOCH: i64 = 11_644_473_600;
    let raw = raw.filter(|&t| t > 0)?;
    Some((raw / TICKS - UNIX_EPOCH, raw % TICKS * 100))
}

#[cfg(windows)]
fn flags_of_volume(dir: &Path) -> Option<u32> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let root = crate::util::win_path(&crate::win_recycle::volume_root(dir)?);
    let mut flags = 0u32;
    // SAFETY: `root` is NUL-terminated; the other outputs are null or a u32.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    };
    (ok != 0).then_some(flags)
}

/// The change time of `path` itself, for [`since_epoch`]. The handle can read
/// attributes alone, so it opens a file that another process has open, and it
/// moves no time.
#[cfg(windows)]
pub fn time(path: &Path) -> Option<i64> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // SAFETY: the buffer holds exactly one FILE_BASIC_INFO.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileBasicInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    // SAFETY: a call that succeeded filled `info`.
    (ok != 0).then(|| unsafe { info.assume_init() }.ChangeTime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_volume_with_a_change_journal_keeps_change_times() {
        for (flags, want) in [
            (Some(0x03e7_2eff), true),  // NTFS
            (Some(0x0000_0206), false), // FAT32 and exFAT
            (Some(0x0001_006f), false), // Samba
            (None, false),
        ] {
            assert_eq!(keeps(flags), want, "{flags:x?}");
        }
    }

    #[test]
    fn a_change_time_of_0_is_none() {
        assert_eq!(since_epoch(None), None);
        assert_eq!(since_epoch(Some(0)), None);
        assert_eq!(since_epoch(Some(-1)), None);
        let at = 116_444_736_000_000_000 + 12_345_678;
        assert_eq!(since_epoch(Some(at)), Some((1, 234_567_800)));
    }
}
