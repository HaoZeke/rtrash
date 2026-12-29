//! The removal of the safe kits: a last check of each one, put's own move,
//! and with `--purge` the deletion of the entry that move made.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use super::Action;
use super::{Args, Judge, Kit, Print};

/// What can be refused before the first kit is judged.
pub fn refuse_early(prog: &str, args: &Args, dir: &Path) -> Result<(), i32> {
    if !args.purge {
        return Ok(());
    }
    #[cfg(unix)]
    let named = !crate::finder::is_default(args.trash_dir.is_some())
        && (args.trash_dir.is_some() || !crate::wsl::applies(dir));
    #[cfg(not(unix))]
    let named = {
        let _ = dir;
        false
    };
    if named {
        return Ok(());
    }
    let msg = "--purge needs a FreeDesktop trash, whose entries have a name; \
               this trash gives none";
    Err(super::usage_err(prog, msg))
}

/// Move the safe ones of `kits`. The result is the exit code.
#[cfg(unix)]
pub fn run(prog: &str, args: &Args, judge: &Judge, kits: &mut [Kit]) -> i32 {
    unix::run(prog, args, judge, kits)
}

/// Move the safe ones of `kits` to the Recycle Bin, which names no entry.
/// The other entries stay, whatever the retention budget is.
#[cfg(windows)]
pub fn run(prog: &str, args: &Args, judge: &Judge, kits: &mut [Kit]) -> i32 {
    let mut code = 0;
    let mut emptied = HashSet::new();
    for kit in kits.iter_mut().filter(|k| k.is_safe()) {
        if let Err(why) = judge.still_safe(kit, &emptied) {
            kit.now.push(why);
            kit.action = Action::Failed("not moved".to_string(), None);
            code = 1;
            continue;
        }
        emptied.extend(kit.path.parent().map(Path::to_path_buf));
        let mut put = vec!["-r".to_string(), "--plain".to_string()];
        put.push("--in-use=refuse".to_string());
        if args.home_only {
            put.push("--home-only".to_string());
        }
        if let Some(dir) = &args.trash_dir {
            let dir = crate::util::str_from_os_ref(dir.as_os_str());
            put.push(format!("--trash-dir={dir}"));
        }
        put.push("--".to_string());
        put.push(crate::util::str_from_os_ref(kit.path.as_os_str()));
        kit.action = if crate::put::run_unpruned(prog, &put) == 0 {
            Action::Moved {
                entry: None,
                purged: false,
            }
        } else {
            code = 1;
            Action::Failed("put did not trash it".to_string(), None)
        };
    }
    code
}

impl Judge<'_> {
    /// Whether the live heads and the kit are the ones the verdict is of.
    /// The result is the kit's fingerprint for after the move, and whether
    /// a remote was asked on the way. This run moved a kit out of each
    /// directory in `emptied`, so those times say nothing.
    fn still_safe(
        &self,
        kit: &Kit,
        emptied: &HashSet<PathBuf>,
    ) -> Result<(String, bool), super::Reason> {
        let changed = |what: String| super::Reason::new("changed", what);
        let mut asked = false;
        for used in &kit.verdict.uses {
            let remote = self.checker.remotes.by_key(&used.key);
            let remote = remote.ok_or_else(|| changed(format!("{} is gone", used.shown)))?;
            let now = self.checker.remotes.recheck(&remote, used.all.is_some());
            asked |= now.map_err(changed)?;
        }
        if let Some(marker) = self.marker_above(&kit.path) {
            return Err(marker);
        }
        let (Some(base), Some(name)) = (kit.path.parent(), kit.path.file_name()) else {
            return Err(changed("it has no name".to_string()));
        };
        let entry = kit.path.strip_prefix(self.dir).ok();
        let entry = entry.and_then(|rel| rel.iter().next());
        if let Some(entry) = entry.filter(|_| self.whole_entry_age) {
            let entry = super::Tree::walk(self.dir, entry, self.fence);
            if let Some(young) = self.young_entry(&entry, emptied) {
                return Err(young);
            }
        }
        let tree = super::Tree::walk(base, name, self.fence);
        if tree.fingerprint(0, Print::Whole) != kit.fingerprint {
            let what = "its files changed since it was checked";
            return Err(changed(what.to_string()));
        }
        Ok((tree.fingerprint(0, Print::Moved), asked))
    }
}

#[cfg(unix)]
mod unix {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::holders::Snapshot;
    use crate::put::{self, InUse, Trashed};
    use crate::trashdir::TrashDir;

    use super::super::{holder, holders_in, Action, Args, Judge, Kit, Print, Tree};

    /// Debug builds only: `RTRASH_TEST_KITS_PAUSE=PLACE=FILE` makes FILE when
    /// the run reaches `place` and goes on once it is removed.
    fn pause(place: &str) {
        if !cfg!(debug_assertions) {
            return;
        }
        let Ok(v) = std::env::var("RTRASH_TEST_KITS_PAUSE") else {
            return;
        };
        let Some((at, file)) = v.split_once('=') else {
            return;
        };
        if at != place {
            return;
        }
        let file = Path::new(file);
        let _ = crate::file_replace::write_own(file, b"");
        for _ in 0..3000 {
            if crate::util::is_gone(file) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub fn run(prog: &str, args: &Args, judge: &Judge, kits: &mut [Kit]) -> i32 {
        let safe = kits.iter().filter(|k| k.is_safe()).count();
        if args.purge {
            if let Some(code) = crate::permanent_guard::check_count(prog, safe as u64) {
                return code;
            }
        }
        let paths: Vec<PathBuf> = kits
            .iter()
            .filter(|k| k.is_safe())
            .map(|k| k.path.clone())
            .collect();
        if let Some(code) = crate::allow_roots::refuse_outside(prog, &paths) {
            return code;
        }
        let finder = crate::finder_total::snapshot();
        let mut moved = Vec::new();
        let mut emptied = HashSet::new();
        let mut holders: Option<(Instant, Arc<Snapshot>)> = None;
        let mut code = 0;
        let mut left = safe;
        if safe > 0 {
            pause("move");
        }
        for kit in kits.iter_mut().filter(|k| k.is_safe()) {
            if crate::interrupt::requested() {
                eprintln!("{prog}: stopped by Ctrl-C: {left} not reached");
                code = 130;
                break;
            }
            left -= 1;
            let mut seen = None;
            let checked = judge.still_safe(kit, &emptied).and_then(|(print, asked)| {
                pause("holders");
                // A remote may take a minute to answer, so a scan from before
                // that says nothing about the kit now.
                let recent = holders
                    .take()
                    .filter(|(at, _)| !asked && at.elapsed() < Duration::from_secs(2));
                let (at, now) =
                    recent.unwrap_or_else(|| (Instant::now(), Arc::new(holders_in(judge.dir).0)));
                holders = Some((at, now.clone()));
                let held = holder(&now, &kit.path);
                seen = Some(now);
                held.map_or(Ok(print), Err)
            });
            let print = match checked {
                Ok(print) => print,
                Err(why) => {
                    kit.action = Action::Failed("not moved".to_string(), None);
                    kit.now.push(why);
                    code = 1;
                    continue;
                }
            };
            emptied.extend(kit.path.parent().map(Path::to_path_buf));
            let opts = put::Opts {
                recursive: true,
                quiet: true,
                json: true,
                in_use: InUse::Refuse,
                trash_pin: args.trash_dir.clone(),
                home_only: args.home_only,
                holders: seen,
                git_checked: true,
                ..put::Opts::default()
            };
            let (done, said) = put::heard(|| put::put_one(prog, &kit.path, &opts));
            kit.action = match done {
                Ok(Some(entry)) => {
                    let name = entry.name.clone();
                    let action = if args.purge {
                        pause("purge");
                        match purge(judge, kit, &entry, &print) {
                            Ok(()) => Action::Moved {
                                entry: Some(name),
                                purged: true,
                            },
                            Err(e) => Action::Failed(e, Some(name)),
                        }
                    } else {
                        Action::Moved {
                            entry: Some(name),
                            purged: false,
                        }
                    };
                    moved.push(entry);
                    action
                }
                Ok(None) => Action::Moved {
                    entry: None,
                    purged: false,
                },
                Err(_) => Action::Failed(put::why(prog, &said), None),
            };
            if matches!(kit.action, Action::Failed(..)) {
                code = 1;
            }
            crate::interrupt::test_seam("after-item");
        }
        crate::trash_total::log_touched("put");
        if crate::finder::is_default(args.trash_dir.is_some()) && !moved.is_empty() {
            let items: Vec<(String, PathBuf, PathBuf)> = moved
                .into_iter()
                .map(|t| (t.name, t.original, t.trash_dir))
                .collect();
            let batch = crate::info::batch_id();
            if let Err(e) = crate::finder_shared::log_batch(batch, &items) {
                eprintln!("{prog}: warning: undo will not find this run: {e}");
            }
        }
        crate::finder_total::log("put", &finder);
        code
    }

    /// Delete the entry that put made of `kit`. The live remote has the
    /// work of the content the verdict is of, so the payload must still
    /// have that content; the guards on every other deletion hold here too.
    fn purge(judge: &Judge, kit: &Kit, moved: &Trashed, print: &str) -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        let dir = TrashDir::from_root(&moved.trash_dir).map_err(text)?;
        let entry = crate::list::entry_named(&dir, &moved.name)
            .filter(|e| e.original == kit.path && moved.original == kit.path)
            .filter(|e| e.batch.as_deref() == Some(crate::info::batch_id()))
            .ok_or("its trash entry is not the one this run made")?;
        crate::allow_roots::check(&entry.original).map_err(text)?;
        if crate::keep::Keep::load().map_err(text)?.protects(&kit.path) {
            return Err("the rtrash keep file names it".to_string());
        }
        let held = entry
            .relock()
            .map_err(|why| why.reason(&entry).to_string())?;
        let (payload, record) = (held.payload(), held.record());
        if let Some(why) = holder(&holders_in(&payload).0, &payload) {
            return Err(format!("{}: {}", why.code, why.detail));
        }
        let (Some(base), Some(name)) = (payload.parent(), payload.file_name()) else {
            return Err("its trash entry has no name".to_string());
        };
        let tree = Tree::walk(base, name, &judge.fence.inside_trash(base).map_err(text)?);
        if tree.fingerprint(0, Print::Moved) != print {
            return Err("its files changed on the way to the trash".to_string());
        }
        let size = crate::fastdelete::disk_usage(&payload);
        if held.swapped() {
            return Err("its trash entry changed".to_string());
        }
        crate::catalog_cache::invalidate(&dir);
        crate::permanent_guard::remove(&payload).map_err(text)?;
        let section = crate::interrupt::critical();
        let total = crate::trash_total::cached(&dir);
        crate::trash_total::touched(&dir);
        crate::trash_total::forget(&dir);
        crate::drm::drop_record(&record).map_err(text)?;
        if let Some((bytes, items)) = total {
            let (bytes, items) = (bytes.saturating_sub(size), items.saturating_sub(1));
            crate::trash_total::store(&dir, bytes, items);
        }
        crate::trashdir::directorysizes_remove(&dir, &moved.name);
        drop(section);
        Ok(())
    }
}
