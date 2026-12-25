//! Size-based retention: keep the trash under a byte budget by removing
//! the oldest (or the largest) items first. Used by `empty --max-size` and,
//! when `RTRASH_MAX_SIZE` is set, after every put.

use std::fs;
use std::io;

use rayon::prelude::*;

use crate::list;
use crate::trashdir::{self, TrashDir, TrashLock};
use crate::util::format_bytes;

pub use crate::budget::{budget, from_env, Policy};
pub use crate::filters::parse_size;

/// One trashed item considered for removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub root: usize,
    pub name: String,
    pub bytes: u64,
    pub epoch: i64,
    /// Inodes the item takes (its `.trashinfo` and payload tree), counted
    /// only when a prune must free inodes; 0 otherwise.
    pub inodes: u64,
    /// Never removed (items of the put run that triggered the prune).
    pub protected: bool,
    /// Payload identity at selection time, checked again before removal.
    identity: Option<trashdir::PayloadId>,
    /// Original path and batch the live record had when this was chosen.
    /// Removal checks them again, so a rewrite in between is left alone.
    original: std::path::PathBuf,
    batch: Option<String>,
}

/// Indices of `items` to remove, in removal order, so the rest totals at
/// most `max` bytes. Protected items count toward the total but are never
/// picked, so the budget can stay exceeded when they alone exceed it.
pub fn plan(items: &[Candidate], max: u64, policy: Policy) -> Vec<usize> {
    plan_freeing(items, max, policy, 0)
}

/// [`plan`] that also keeps picking until the picked items free at least
/// `free_inodes` inodes.
pub fn plan_freeing(items: &[Candidate], max: u64, policy: Policy, free_inodes: u64) -> Vec<usize> {
    let mut total: u64 = items.iter().map(|c| c.bytes).sum();
    let mut freed_inodes = 0u64;
    if total <= max && free_inodes == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..items.len()).filter(|&i| !items[i].protected).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (&items[a], &items[b]);
        match policy {
            Policy::Oldest => x.epoch.cmp(&y.epoch).then_with(|| y.bytes.cmp(&x.bytes)),
            Policy::Largest => y.bytes.cmp(&x.bytes).then_with(|| x.epoch.cmp(&y.epoch)),
        }
        .then_with(|| x.name.cmp(&y.name))
    });
    let mut out = Vec::new();
    for i in order {
        if total <= max && freed_inodes >= free_inodes {
            break;
        }
        total = total.saturating_sub(items[i].bytes);
        freed_inodes = freed_inodes.saturating_add(items[i].inodes);
        out.push(i);
    }
    out
}

/// What a prune did (or would do, on a dry run).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub removed: u64,
    pub bytes: u64,
    pub errors: u64,
    /// Inodes the removed items took, when the prune counted them.
    pub inodes: u64,
    /// Bytes left in the trash afterwards.
    pub left: u64,
}

/// Settings for [`prune`].
pub struct Prune<'a> {
    pub max: u64,
    pub policy: Policy,
    pub dry_run: bool,
    pub human: crate::util::HumanOutput,
    /// Items with this batch id are never removed.
    pub protect_batch: Option<&'a str>,
    /// Items trashed at or before this epoch count as already gone (an age
    /// pass of the same `empty` run takes them).
    pub gone_before: Option<i64>,
    /// Inodes the removed items must free besides the byte budget (0 for
    /// none); each item's inodes are then counted.
    pub free_inodes: u64,
    /// What an empty counted in each of the `dirs`, in the same order: an
    /// item it did not count still counts toward the budget but is never
    /// removed (round 245). `None` takes any item.
    pub only: Option<&'a [trashdir::Seen]>,
}

/// Bring the trash roots in `dirs`, taken together, under `p.max` bytes.
pub fn prune(prog: &str, dirs: &[TrashDir], p: &Prune) -> Outcome {
    let mut out = Outcome::default();
    let keep = match crate::keep::Keep::load() {
        Ok(keep) => keep,
        Err(e) => {
            eprintln!("{prog}: cannot read keep file: {e}; refusing retention deletion");
            out.errors = 1;
            return out;
        }
    };
    // Lock every root, in path order so two prunes cannot deadlock.
    let mut order: Vec<usize> = (0..dirs.len()).collect();
    order.sort_by(|&a, &b| dirs[a].root.cmp(&dirs[b].root));
    let mut locks = Vec::new();
    let mut usable = vec![false; dirs.len()];
    for &i in &order {
        match TrashLock::acquire(&dirs[i].root) {
            Ok(l) => {
                locks.push(l);
                usable[i] = true;
            }
            Err(e) => {
                eprintln!(
                    "{prog}: cannot lock trash '{}': {e}",
                    crate::util::err_path(&dirs[i].root)
                );
                out.errors += 1;
            }
        }
    }
    let mut items = Vec::new();
    for (ri, dir) in dirs.iter().enumerate() {
        if !usable[ri] {
            continue;
        }
        let sizes = trashdir::DirSizes::load(dir);
        let scanned: Vec<list::Entry> = list::collect(std::slice::from_ref(dir));
        // A catalog hit, or a scan, can be a coarse tick behind the record.
        // What is kept or removed is the record as it reads now.
        #[cfg(test)]
        crate::list::fire_after_collect();
        let entries: Vec<list::Entry> = scanned
            .iter()
            .filter_map(list::confirmed)
            .filter(|e| !p.gone_before.is_some_and(|cut| e.epoch <= cut))
            .collect();
        // Sizing stats every payload; spread it over the rayon pool.
        items.par_extend(entries.into_par_iter().map(|e| {
            let payload = crate::util::join_name(&dir.files(), &e.name);
            let kept = keep.protects(&e.original);
            if kept && (p.max != u64::MAX || p.free_inodes > 0) {
                eprintln!(
                    "{prog}: kept '{}' (listed in the keep file)",
                    crate::util::err_path(&e.original)
                );
            }
            let original = e.original.clone();
            let batch = e.batch.clone();
            Candidate {
                root: ri,
                bytes: sizes.entry_bytes(&e.name),
                epoch: e.epoch,
                inodes: if p.free_inodes > 0 {
                    1 + tree_inodes(&payload)
                } else {
                    0
                },
                protected: kept
                    || (p.protect_batch.is_some() && batch.as_deref() == p.protect_batch)
                    || p.only.is_some_and(|seen| {
                        let name = crate::util::os_from_str(&e.name);
                        !seen.get(ri).is_some_and(|s| s.saw_item(&name))
                    }),
                identity: trashdir::payload_id(&payload),
                name: e.name,
                original,
                batch,
            }
        }));
        sizes.write_back_locked();
    }
    let total: u64 = items.iter().map(|c| c.bytes).sum();
    out.left = total;
    // Per root (bytes, items) still in the trash, for its running total.
    let mut kept = vec![(0u64, 0u64); dirs.len()];
    for c in &items {
        kept[c.root].0 += c.bytes;
        kept[c.root].1 += 1;
    }
    for i in plan_freeing(&items, p.max, p.policy, p.free_inodes) {
        // After a Ctrl-C in a run that stops on it, the rest stay.
        if !p.dry_run && crate::interrupt::requested() {
            break;
        }
        let c = &items[i];
        let dir = &dirs[c.root];
        let shown = crate::util::join_name(&dir.files(), &c.name);
        if !p.dry_run {
            let live = list::confirmed_named(dir, &c.name);
            let same = live.is_some_and(|e| {
                e.original == c.original && e.epoch == c.epoch && e.batch == c.batch
            });
            if !same {
                eprintln!(
                    "{prog}: '{}' changed in the trash after it was read; left as it is",
                    crate::util::err_path(&shown)
                );
                out.errors += 1;
                continue;
            }
        }
        if p.dry_run {
            p.human.line(&format!(
                "would remove {} ({})",
                shown.display(),
                format_bytes(c.bytes)
            ));
        } else {
            if let Err((path, e)) = remove_entry(dir, c) {
                eprintln!(
                    "{prog}: cannot remove '{}': {e}",
                    crate::util::err_path(&path)
                );
                out.errors += 1;
                continue;
            }
            p.human.line(&format!("removed {}", shown.display()));
        }
        kept[c.root].0 -= c.bytes;
        kept[c.root].1 -= 1;
        if !p.dry_run {
            crate::trash_total::touched(dir);
        }
        out.removed += 1;
        out.bytes += c.bytes;
        out.inodes += c.inodes;
        out.left = out.left.saturating_sub(c.bytes);
    }
    if !p.dry_run && out.removed > 0 {
        for (ri, dir) in dirs.iter().enumerate() {
            if usable[ri] {
                // Drops the cache lines of removed directories.
                trashdir::DirSizes::load(dir).write_back_locked();
            }
        }
    }
    // A real prune leaves exactly what it counted; so does a dry run that
    // set nothing aside as already gone.
    if !p.dry_run || p.gone_before.is_none() {
        for (ri, dir) in dirs.iter().enumerate() {
            if usable[ri] {
                crate::trash_total::store(dir, kept[ri].0, kept[ri].1);
            }
        }
    }
    drop(locks);
    out
}

/// The inode of `path` and of everything below it, links not followed.
fn tree_inodes(path: &std::path::Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(path) else {
        return 0;
    };
    let mut n = 1u64;
    if !m.is_dir() {
        return n;
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            n += 1;
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            }
        }
    }
    n
}

fn remove_entry(dir: &TrashDir, c: &Candidate) -> Result<(), (std::path::PathBuf, io::Error)> {
    crate::catalog_cache::invalidate(dir);
    // prune already holds this trash's lock. Entry::relock would take it
    // again. This is the record read relock makes, and the payload
    // identity it would compare.
    let payload = crate::util::join_name(&dir.files(), &c.name);
    let changed = io::Error::other("item changed after it was selected; left as it is");
    let live =
        crate::list::confirmed_named(dir, &c.name).ok_or_else(|| (payload.clone(), changed))?;
    if live.original != c.original || live.epoch != c.epoch || live.batch != c.batch {
        return Err((
            payload,
            io::Error::other("item changed after it was selected; left as it is"),
        ));
    }
    if trashdir::payload_id(&payload) != c.identity {
        return Err((
            payload,
            io::Error::other("item changed after it was selected; left as it is"),
        ));
    }
    if let Err(e) = crate::permanent_guard::remove(&payload) {
        return Err((payload, e));
    }
    // The payload is gone: its record goes too before a Ctrl-C acts.
    let record = crate::util::join_info(&dir.info(), &c.name);
    let _section = crate::interrupt::critical();
    match crate::drm::drop_record(&record) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err((record, e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, bytes: u64, epoch: i64) -> Candidate {
        Candidate {
            root: 0,
            name: name.into(),
            bytes,
            epoch,
            inodes: 0,
            protected: false,
            identity: None,
            original: std::path::PathBuf::new(),
            batch: None,
        }
    }

    #[test]
    fn sizes_parse_with_binary_units() {
        assert_eq!(parse_size("123"), Some(123));
        assert_eq!(parse_size("64k"), Some(65_536));
        assert_eq!(parse_size("500M"), Some(500 << 20));
        assert_eq!(parse_size("1.5GiB"), Some(3 << 29));
        assert_eq!(parse_size("2TB"), Some(2 << 40));
        assert_eq!(parse_size("10X"), None);
        assert_eq!(parse_size("-1G"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn plan_freeing_keeps_picking_until_enough_inodes_go() {
        let mut items = vec![c("a", 10, 1), c("b", 10, 2), c("c", 10, 3)];
        for (it, n) in items.iter_mut().zip([2, 30, 2]) {
            it.inodes = n;
        }
        assert!(plan_freeing(&items, 1000, Policy::Oldest, 0).is_empty());
        assert_eq!(plan_freeing(&items, 1000, Policy::Oldest, 2), vec![0]);
        assert_eq!(plan_freeing(&items, 1000, Policy::Oldest, 3), vec![0, 1]);
        assert_eq!(plan_freeing(&items, 5, Policy::Oldest, 3), vec![0, 1, 2]);
    }

    #[test]
    fn oldest_first_stops_once_under_budget() {
        let items = vec![c("new", 50, 300), c("old", 30, 100), c("mid", 40, 200)];
        assert_eq!(plan(&items, 100, Policy::Oldest), vec![1]);
        assert!(plan(&items, 120, Policy::Oldest).is_empty());
        assert_eq!(plan(&items, 60, Policy::Oldest), vec![1, 2]);
        assert!(plan(&items, 1000, Policy::Oldest).is_empty());
    }

    #[test]
    fn largest_first_and_protected_items_stay() {
        let mut items = vec![c("a", 10, 1), c("big", 90, 3), c("b", 20, 2)];
        assert_eq!(plan(&items, 50, Policy::Largest), vec![1]);
        items[1].protected = true;
        // Even with everything else gone the budget stays exceeded.
        assert_eq!(plan(&items, 50, Policy::Largest), vec![2, 0]);
    }
}
