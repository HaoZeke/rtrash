//! A stop that a test sets to act at one point of a run.

use std::path::PathBuf;
use std::time::Duration;

/// Debug builds only: `RTRASH_TEST_KITS_PAUSE=PLACE=FILE` names the file of
/// [`pause`] at PLACE.
pub fn file(place: &str) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let v = std::env::var("RTRASH_TEST_KITS_PAUSE").ok()?;
    let (at, file) = v.split_once('=')?;
    (at == place).then(|| PathBuf::from(file))
}

/// Make the file a test named for `place` and go on once it is removed.
pub fn pause(place: &str) {
    let Some(file) = file(place) else {
        return;
    };
    let _ = crate::file_replace::write_own(&file, b"");
    for _ in 0..3000 {
        if crate::util::is_gone(&file) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
