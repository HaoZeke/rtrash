//! The Finder Trash under the shared commands: the restore browser, undo,
//! status and trash-stats on macOS, where plain commands use `~/.Trash`
//! (see [`crate::finder::is_default`]).
//!
//! Finder keeps no `.trashinfo`, so plain put writes each run's items to
//! an undo log of its own: `$XDG_STATE_HOME/rtrash/finder-undo.tsv`, one
//! `BATCH<TAB>EPOCH<TAB>NAME<TAB>ORIGINAL<TAB>TRASH` line per item, the
//! last three percent-encoded (a line without TRASH means `~/.Trash`). Undo restores the items of a run that still
//! sit in the trash under the names the log gives.

use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::finder::{self, Item};
use crate::restore::Conflict;
use crate::util::{url_decode, url_encode, Stale};

/// One Finder Trash item as the shared commands see it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub trash: PathBuf,
    pub name: String,
    /// The Put Back place, when Finder recorded one.
    pub original: Option<PathBuf>,
    /// What rows show: the Put Back place, else the path in the trash.
    pub shown: PathBuf,
    /// Trash time as `YYYY-MM-DDTHH:MM:SS`, from the item's change time.
    pub date: String,
    pub epoch: i64,
    /// The item as the scan saw it, for [`Entry::checked`]; None when it
    /// could not be read then.
    id: Option<ItemId>,
}

/// Device, inode and change time of a Finder item: a new item that got
/// the name, or even the inode, of a removed one still differs.
type ItemId = (u64, u64, i64, i64);

/// Why [`Entry::recheck`] did not hand back the scanned item.
pub(crate) enum Check {
    /// Nothing is at the path.
    Gone,
    /// A different item is at the path.
    Changed,
    /// The stat failed, and the path may still be there.
    Os(std::io::Error),
}

fn item_id(m: &fs::Metadata) -> ItemId {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
}

impl Entry {
    /// The item `name` in `trash` as it is now, its date and identity read
    /// from the item itself; `original` is its Put Back place.
    fn scanned(trash: &Path, name: String, original: Option<PathBuf>) -> Entry {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(trash.join(&name)).ok();
        let epoch = meta.as_ref().map_or(0, |m| m.ctime());
        // Shown, listed and matched in NFC; `original` keeps the bytes
        // Finder recorded, so a restore lands on exactly that path.
        let shown = nfc_path(&original.clone().unwrap_or_else(|| trash.join(&name)));
        Entry {
            trash: trash.to_path_buf(),
            date: crate::info::local_string(epoch),
            epoch,
            shown,
            original,
            name,
            id: meta.as_ref().map(item_id),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.trash.join(&self.name)
    }

    /// The item's path, checked again just before rtrash acts on it: what
    /// sits there is still the item the scan saw. Finder gives a freed name
    /// to the next item, so a run that waited on a question would otherwise
    /// remove or restore another one (round 246). rm and restore take the
    /// path from here, and so do `prune_after_put` and `default_empty`.
    /// `purge_oldest` takes it from [`Entry::recheck`].
    pub fn checked(&self) -> Result<PathBuf, Stale> {
        self.recheck().map_err(|c| match c {
            Check::Changed => Stale::Changed,
            Check::Gone | Check::Os(_) => Stale::Gone,
        })
    }

    /// [`checked`] with the OS error kept when the stat failed for a
    /// reason other than a missing path.
    pub(crate) fn recheck(&self) -> Result<PathBuf, Check> {
        let path = self.path();
        match crate::util::look(&path) {
            crate::util::Look::Gone => Err(Check::Gone),
            crate::util::Look::Unreachable(e) => Err(Check::Os(e)),
            crate::util::Look::There(m) if Some(item_id(&m)) == self.id => Ok(path),
            crate::util::Look::There(_) => Err(Check::Changed),
        }
    }

    /// Move the item to `dest`; an existing `dest` stops it unless `force`.
    /// An item that [`Entry::checked`] does not pass stays.
    pub fn restore_to(&self, dest: &Path, force: bool) -> Result<(), String> {
        let src = self.checked().map_err(|s| s.reason(&self.name))?;
        if !force && dest.symlink_metadata().is_ok() {
            return Err(format!(
                "refusing to overwrite existing '{}' (use -f to force)",
                dest.display()
            ));
        }
        finder::move_back(&src, dest, force)
    }
}

/// Every item in every Finder trash ([`finder::trashes`]), oldest first.
pub fn entries() -> std::io::Result<Vec<Entry>> {
    let mut all = Vec::new();
    for t in finder::trashes() {
        all.extend(from_items(&t)?);
    }
    all.sort_by(|a, b| a.epoch.cmp(&b.epoch).then_with(|| a.name.cmp(&b.name)));
    Ok(all)
}

/// `s` in Unicode NFC, the form a user types and the FreeDesktop trash
/// keeps; Finder may hand back a name decomposed (NFD).
pub fn nfc(s: &str) -> String {
    crate::util::nfc(s)
}

/// The `rm --regex` expressions in NFC, as restore compiles its own, so a
/// regex typed decomposed matches the composed paths compared against it.
pub fn nfc_regexes(rs: &[regex_lite::Regex]) -> Vec<regex_lite::Regex> {
    rs.iter()
        .filter_map(|r| regex_lite::Regex::new(&nfc(r.as_str())).ok())
        .collect()
}

/// `p` in NFC when it is UTF-8; other bytes stay as they are.
pub fn nfc_path(p: &Path) -> PathBuf {
    match p.to_str() {
        Some(s) => PathBuf::from(nfc(s)),
        None => p.to_path_buf(),
    }
}

/// The entry of `dir` named `name`, or failing that the one whose
/// composed (NFC) form matches; None when neither is there.
pub fn resolve_name(dir: &Path, name: &str) -> Option<String> {
    if dir.join(name).symlink_metadata().is_ok() {
        return Some(name.to_string());
    }
    let want = nfc(name);
    fs::read_dir(dir).ok()?.flatten().find_map(|d| {
        let n = d.file_name().into_string().ok()?;
        (nfc(&n) == want).then_some(n)
    })
}

/// A path as Finder compares it: folders resolved through symbolic links
/// and firmlinks (/var is /private/var on macOS), then put in NFC (Finder
/// may hand back a decomposed name). Two spellings of one place give equal
/// values, so code and tests compare these and never assume Linux paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderPath(PathBuf);

impl FinderPath {
    /// `p` with its deepest existing folder resolved, component by
    /// component; a part that is gone keeps its written tail.
    pub fn resolved(p: &Path) -> Self {
        Self(nfc_path(&crate::trashdir::resolve_existing(p)))
    }

    /// `p` with its folder resolved and its last name kept as written, so
    /// an item that is itself a symbolic link stays that link.
    pub fn item(p: &Path) -> Self {
        match (p.parent(), p.file_name()) {
            (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => {
                let dir = crate::trashdir::resolve_existing(dir);
                Self(nfc_path(&dir.join(name)))
            }
            _ => Self(nfc_path(p)),
        }
    }

    /// Whether `self` is `dir` or below it.
    pub fn is_under(&self, dir: &FinderPath) -> bool {
        self.0.starts_with(&dir.0)
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Whether `a` and `b` name the same item as Finder sees it (see
/// [`FinderPath::item`]).
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || FinderPath::item(a) == FinderPath::item(b)
}

/// Whether `path` is `dir` or below it as Finder sees them (see
/// [`FinderPath::resolved`]).
pub fn under(path: &Path, dir: &Path) -> bool {
    if path.starts_with(dir) {
        return true;
    }
    let (path, dir) = (FinderPath::resolved(path), FinderPath::resolved(dir));
    path.is_under(&dir)
}

fn from_items(trash: &Path) -> std::io::Result<Vec<Entry>> {
    let mut out = match entries_in(trash) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    out.sort_by(|a, b| a.epoch.cmp(&b.epoch).then_with(|| a.name.cmp(&b.name)));
    Ok(out)
}

/// Every item in the Finder trash `trash`, in name order, each with what
/// [`Entry::checked`] needs; a trash that cannot be read is the error.
pub(crate) fn entries_in(trash: &Path) -> std::io::Result<Vec<Entry>> {
    let items: Vec<Item> = finder::items(trash)?;
    Ok(items
        .into_iter()
        .map(|i| Entry::scanned(trash, i.name, i.original))
        .collect())
}

/// Age and size filters over Finder items: the age counts from the time an
/// item went into the trash (its change time there), the size is its disk
/// usage, as on the FreeDesktop trash.
#[derive(Clone, Copy, Debug, Default)]
pub struct Filter {
    pub age: crate::filters::AgeFilter,
    pub size: crate::filters::SizeFilter,
}

impl Filter {
    pub fn apply(&self, v: Vec<Entry>) -> Vec<Entry> {
        let now = crate::util::now_epoch();
        v.into_iter()
            .filter(|e| self.age.keeps_at(Some(e.epoch), now))
            .filter(|e| {
                !self.size.is_set() || self.size.keeps(crate::fastdelete::disk_usage(&e.path()))
            })
            .collect()
    }
}

#[cfg(feature = "tui")]
impl crate::restore_tui::TuiItem for Entry {
    fn original(&self) -> &Path {
        &self.shown
    }
    fn date(&self) -> Option<&str> {
        Some(&self.date)
    }
    fn restore(&self, force: bool) -> Result<(PathBuf, Vec<String>), String> {
        let dest = self
            .original
            .clone()
            .ok_or_else(|| format!("'{}' has no Put Back record", self.name))?;
        self.restore_to(&dest, force).map(|()| (dest, Vec::new()))
    }
    fn missing(&self) -> bool {
        self.original.is_none()
    }
}

// ---- undo log ----

fn log_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })?;
    Some(state.join("rtrash").join("finder-undo.tsv"))
}

/// One logged item of a put run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub batch: String,
    pub epoch: i64,
    pub name: String,
    pub original: PathBuf,
    pub trash: PathBuf,
}

fn decode_path(s: &str) -> PathBuf {
    PathBuf::from(std::ffi::OsString::from_vec(url_decode(s)))
}

fn parse_line(line: &str) -> Option<Logged> {
    let mut f = line.split('\t');
    let batch = f.next()?.to_string();
    let epoch = f.next()?.parse().ok()?;
    let name = String::from_utf8_lossy(&url_decode(f.next()?)).into_owned();
    let original = decode_path(f.next()?);
    let trash = match f.next() {
        Some(t) => decode_path(t),
        None => finder::home_trash()?,
    };
    Some(Logged {
        batch,
        epoch,
        name,
        original,
        trash,
    })
}

pub(crate) fn read_log() -> Vec<Logged> {
    log_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.lines().filter_map(parse_line).collect())
        .unwrap_or_default()
}

/// Add this put run's Finder items to the undo log, dropping lines whose
/// item has left the trash, so the log stays as small as the trash.
pub fn log_batch(batch: &str, items: &[(String, PathBuf, PathBuf)]) -> std::io::Result<()> {
    let Some(path) = log_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME and XDG_STATE_HOME are unset",
        ));
    };
    let mut keep: Vec<Logged> = read_log()
        .into_iter()
        .filter(|l| l.trash.join(&l.name).symlink_metadata().is_ok())
        .collect();
    let now = crate::util::now_epoch();
    for (name, original, trash) in items {
        keep.push(Logged {
            batch: batch.to_string(),
            epoch: now,
            name: name.clone(),
            original: original.clone(),
            trash: trash.clone(),
        });
    }
    let mut body = String::new();
    for l in &keep {
        body.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            l.batch,
            l.epoch,
            url_encode(l.name.as_bytes()),
            url_encode(l.original.as_os_str().as_bytes()),
            url_encode(l.trash.as_os_str().as_bytes())
        ));
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    crate::file_replace::write_own(&path, body.as_bytes())
}

/// Put runs whose items still sit in the trash, newest first.
fn runs() -> Vec<(String, Vec<Logged>)> {
    let mut by: Vec<(String, Vec<Logged>)> = Vec::new();
    for mut l in read_log() {
        // Finder may store the name in another Unicode form than the one
        // put logged; find it by its composed form.
        match resolve_name(&l.trash, &l.name) {
            Some(n) => l.name = n,
            None => continue,
        }
        match by.iter_mut().find(|(b, _)| *b == l.batch) {
            Some((_, v)) => v.push(l),
            None => by.push((l.batch.clone(), vec![l])),
        }
    }
    // Batch ids start with milliseconds, so they order runs.
    let key = |b: &str| {
        b.split('-')
            .next()
            .and_then(|n| n.parse::<i64>().ok())
            .unwrap_or(0)
    };
    by.sort_by_key(|(b, _)| std::cmp::Reverse(key(b)));
    by
}

/// Items in the Finder trashes, and how many of them the latest put run
/// did not leave.
pub fn outside_latest_put() -> (usize, usize) {
    let all = entries().unwrap_or_default();
    let runs = runs();
    let latest = runs.first().map(|(_, v)| v.as_slice()).unwrap_or(&[]);
    let foreign = all
        .iter()
        .filter(|e| {
            !latest
                .iter()
                .any(|l| l.trash == e.trash && l.name == e.name)
        })
        .count();
    (all.len(), foreign)
}

/// `undo` on the Finder Trash.
pub fn undo(
    prog: &str,
    wanted: Option<&str>,
    list_only: bool,
    dry_run: bool,
    conflict: Conflict,
    json: bool,
) -> i32 {
    let runs = runs();
    let esc = crate::util::json_escape;
    if list_only {
        if json {
            let rows: Vec<String> = runs
                .iter()
                .map(|(b, v)| {
                    let o: Vec<String> = v
                        .iter()
                        .map(|l| format!("\"{}\"", esc(&l.original.to_string_lossy())))
                        .collect();
                    format!(
                        "{{\"batch\":\"{}\",\"deletion_date\":\"{}\",\"count\":{},\"originals\":[{}]}}",
                        esc(b),
                        crate::info::local_string(v[0].epoch),
                        v.len(),
                        o.join(",")
                    )
                })
                .collect();
            println!("[{}]", rows.join(","));
        } else {
            for (b, v) in &runs {
                let more = if v.len() > 1 {
                    format!(" (+{} more)", v.len() - 1)
                } else {
                    String::new()
                };
                println!(
                    "{b}  {}  {:>4} item{}  {}{more}",
                    crate::info::local_string(v[0].epoch).replacen('T', " ", 1),
                    v.len(),
                    if v.len() == 1 { " " } else { "s" },
                    crate::util::term_path(&v[0].original)
                );
            }
        }
        return 0;
    }
    let chosen = match wanted {
        Some(id) => runs.iter().find(|(b, _)| b == id),
        None => runs.first(),
    };
    let Some((batch, items)) = chosen else {
        match wanted {
            Some(id) => eprintln!("{prog}: no trashed items from put run '{id}'"),
            None => eprintln!("{prog}: no put run to undo in the Finder Trash"),
        }
        return 1;
    };
    // RTRASH_ALLOW_ROOTS: every destination in scope, or nothing moves.
    if !dry_run {
        let dests: Vec<PathBuf> = items.iter().map(|l| l.original.clone()).collect();
        if let Some(code) = crate::allow_roots::refuse_outside(prog, &dests) {
            return code;
        }
    }
    let (mut restored, mut failed, mut skipped) = (Vec::new(), 0usize, 0usize);
    for l in items {
        let exists = l.original.symlink_metadata().is_ok();
        let (dest, force) = match (exists, conflict) {
            (true, Conflict::Skip) => {
                eprintln!(
                    "{prog}: skipping '{}': it exists",
                    crate::util::err_path(&l.original)
                );
                skipped += 1;
                continue;
            }
            (true, Conflict::Rename) => (crate::restore::free_name(&l.original), false),
            (true, Conflict::Refuse) => {
                eprintln!(
                    "{prog}: refusing to overwrite existing '{}' (use -f to force)",
                    crate::util::err_path(&l.original)
                );
                failed += 1;
                continue;
            }
            (_, c) => (l.original.clone(), c == Conflict::Overwrite),
        };
        if dry_run {
            crate::util::HumanOutput::new(json, true)
                .line(&format!("would restore '{}'", dest.display()));
            restored.push(dest);
            continue;
        }
        match finder::move_back(&l.trash.join(&l.name), &dest, force) {
            Ok(()) => {
                if !json {
                    println!("restored '{}'", crate::util::term_path(&dest));
                }
                restored.push(dest);
            }
            Err(e) => {
                eprintln!("{prog}: {e}");
                failed += 1;
            }
        }
    }
    if json {
        let r: Vec<String> = restored
            .iter()
            .map(|d| format!("{{\"restored_to\":\"{}\"}}", esc(&d.to_string_lossy())))
            .collect();
        println!(
            "{{\"batch\":\"{}\",\"restored\":[{}],\"failed\":{failed},\"skipped\":{skipped}}}",
            esc(batch),
            r.join(",")
        );
    }
    i32::from(failed > 0)
}

// ---- status and trash-stats ----

/// `status` on the Finder trashes, in the shape of the FreeDesktop one.
pub fn status(prog: &str, json: bool, filter: Filter) -> i32 {
    struct Row {
        trash: PathBuf,
        items: u64,
        bytes: u64,
        unplaced: u64,
    }
    let mut rows = Vec::new();
    for trash in finder::trashes() {
        let all = match from_items(&trash) {
            Ok(a) => filter.apply(a),
            Err(e) => {
                eprintln!(
                    "{prog}: cannot read '{}': {e}",
                    crate::util::err_path(&trash)
                );
                return 1;
            }
        };
        rows.push(Row {
            items: all.len() as u64,
            bytes: all
                .iter()
                .map(|e| crate::fastdelete::disk_usage(&e.path()))
                .sum(),
            unplaced: all.iter().filter(|e| e.original.is_none()).count() as u64,
            trash,
        });
    }
    let items: u64 = rows.iter().map(|r| r.items).sum();
    let bytes: u64 = rows.iter().map(|r| r.bytes).sum();
    if json {
        let body: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "    {{\"path\":\"{}\",\"items\":{},\"bytes\":{},\"orphans\":0,\"dangling\":0,\"finder\":true,\"without_put_back\":{}}}",
                    crate::util::json_escape(&r.trash.to_string_lossy()),
                    r.items,
                    r.bytes,
                    r.unplaced
                )
            })
            .collect();
        println!(
            "{{\n  \"roots\": [\n{}\n  ],\n  \"total_items\": {items},\n  \"total_bytes\": {bytes}\n}}",
            body.join(",\n")
        );
        return 0;
    }
    for r in &rows {
        let note = if r.unplaced > 0 {
            format!(" ({} without Put Back)", r.unplaced)
        } else {
            String::new()
        };
        println!(
            "{}\t{}{note}\t{}",
            crate::util::term_path(&r.trash),
            crate::util::plural(r.items, "item", "items"),
            crate::fastdelete::format_bytes(r.bytes)
        );
    }
    println!(
        "Total: {} ({})",
        crate::util::plural(items, "item", "items"),
        crate::fastdelete::format_bytes(bytes)
    );
    for r in &rows {
        if let Ok(s) = crate::space::query(&r.trash) {
            println!(
                "Free on {}: {}",
                crate::util::term_path(&r.trash),
                crate::space::free_line(&s)
            );
        }
    }
    0
}

/// The bytes on disk and item count of one Finder trash.
pub fn size_of(trash: &Path) -> (u64, u64) {
    let items = from_items(trash).unwrap_or_default();
    let bytes = items
        .iter()
        .map(|e| crate::fastdelete::disk_usage(&e.path()))
        .sum();
    (bytes, items.len() as u64)
}

/// The trash-stats summaries of the Finder trashes.
pub fn stats(top: usize) -> Vec<crate::trash_stats::Stats> {
    finder::trashes()
        .into_iter()
        .filter(|t| t.is_dir())
        .map(|trash| {
            let items: Vec<crate::trash_stats::Item> = from_items(&trash)
                .unwrap_or_default()
                .into_iter()
                .map(|e| crate::trash_stats::Item {
                    bytes: crate::fastdelete::disk_usage(&e.path()),
                    name: e.name,
                    original: e.shown,
                    date: Some(e.date),
                    epoch: e.epoch,
                })
                .collect();
            let inodes = crate::trash_stats::count_inodes(&trash);
            crate::trash_stats::summarize(trash, items, inodes, 0, top)
        })
        .collect()
}

/// `rm` on the Finder trashes: permanently remove the items whose Put Back
/// place, its file name or the name in the trash matches a pattern.
pub struct RmOpts<'a> {
    pub ids: &'a [String],
    pub all_matches: bool,
    pub keep: &'a crate::keep::Keep,
    pub batch: Option<&'a str>,
    pub dry_run: bool,
    pub force: bool,
    pub verbose: bool,
    pub json: bool,
    pub filter: Filter,
    /// Refuse when the selection covers every listed entry under a scope.
    pub refuse_covered: bool,
}

/// `rm` on the Finder trashes: permanently remove the items whose Put Back
/// place, its file name or the name in the trash matches a pattern.
pub fn rm(prog: &str, patterns: &crate::filters::Patterns, opts: RmOpts<'_>) -> i32 {
    let RmOpts {
        ids,
        all_matches,
        keep,
        batch,
        dry_run,
        force,
        verbose,
        json,
        filter,
        refuse_covered,
    } = opts;
    let all = match entries() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{prog}: cannot read the Finder Trash: {e}");
            return 1;
        }
    };
    let census: Vec<PathBuf> = all.iter().map(|e| e.shown.clone()).collect();
    // Shown paths before the age and size filters, so a path the window
    // leaves out is still visible to the hint.
    let mut pre: Vec<(PathBuf, PathBuf, String)> = all
        .iter()
        .map(|e| (e.trash.clone(), e.shown.clone(), e.name.clone()))
        .collect();
    let rows = filter.apply(all);
    // --batch: only the items one put run left (`last`: the latest).
    let rows = match batch {
        None => rows,
        Some(want) => {
            let runs = runs();
            let run = if want == "last" {
                runs.first()
            } else {
                runs.iter().find(|(b, _)| b == want)
            };
            let Some((_, items)) = run else {
                match want {
                    "last" => eprintln!("{prog}: no put run in the Finder Trash"),
                    id => eprintln!("{prog}: no trashed items from put run '{id}'"),
                }
                return 1;
            };
            pre.retain(|(trash, _, name)| {
                items.iter().any(|l| l.trash == *trash && l.name == *name)
            });
            rows.into_iter()
                .filter(|e| items.iter().any(|l| l.trash == e.trash && l.name == e.name))
                .collect()
        }
    };
    let have: Vec<PathBuf> = pre.into_iter().map(|(_, shown, _)| shown).collect();
    let (mut removed, mut bytes, mut status) = (0u64, 0u64, 0);
    let mut matched: Vec<String> = Vec::new();
    let regex = nfc_regexes(&patterns.regex);
    // Substring and exact texts compare with the composed paths too.
    let texts = crate::filters::Patterns {
        texts: patterns.texts.iter().map(|t| nfc(t)).collect(),
        ..patterns.clone()
    };
    let hit = |e: &Entry| -> bool {
        let path_s = e.shown.to_string_lossy();
        let base = e
            .shown
            .file_name()
            .map(|b| b.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = nfc(&e.name);
        let pattern_hit = match patterns.kind {
            crate::filters::Match::Exact => crate::orig_path::selects(&patterns.texts, &e.shown),
            crate::filters::Match::Glob => texts.glob_hit(&nfc(&path_s), &nfc(&base), &name),
            crate::filters::Match::Regex => {
                let path_s = nfc(&path_s);
                regex.iter().any(|r| r.is_match(&path_s))
            }
            crate::filters::Match::Id => {
                texts.selects(&nfc(&path_s), &base, &name, &e.date, &e.trash)
            }
            _ => texts.hit(&nfc(&path_s), &base, &name),
        };
        crate::rm_match::chosen(
            pattern_hit,
            crate::rm_match::id_hit(ids, &e.name),
            !ids.is_empty(),
        )
    };
    if patterns.kind == crate::filters::Match::Exact {
        let kept: Vec<PathBuf> = rows.iter().map(|e| e.shown.clone()).collect();
        let window = crate::orig_path::window(filter.age.is_set(), filter.size.is_set());
        crate::orig_path::hint(prog, &patterns.operands, &have, &kept, window);
    }
    let hits: Vec<&Entry> = rows.iter().filter(|e| hit(e)).collect();
    if patterns.kind == crate::filters::Match::Exact
        && ids.is_empty()
        && crate::rm_match::refuse_ambiguous(
            prog,
            hits.iter().map(|e| e.shown.as_path()),
            all_matches,
        )
    {
        return 2;
    }
    if hits.is_empty() {
        return crate::rm_match::rm_no_matches(prog, json, dry_run);
    }
    if refuse_covered {
        let originals: Vec<PathBuf> = hits.iter().map(|e| e.shown.clone()).collect();
        if crate::rm_match::refuse_pattern_selection(
            prog,
            patterns,
            &patterns.texts,
            false,
            false,
            &originals,
            &census,
        ) {
            return 2;
        }
    }
    for e in hits.iter().filter(|e| keep.protects(&e.shown)) {
        eprintln!(
            "{prog}: kept '{}' (listed in the keep file)",
            crate::util::err_path(&e.shown)
        );
    }
    let hits: Vec<&Entry> = hits
        .into_iter()
        .filter(|e| !keep.protects(&e.shown))
        .collect();
    if hits.is_empty() {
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
    // A cap counts the matches first, and RTRASH_ALLOW_ROOTS checks where
    // they came from (an item with no Put Back place counts as outside),
    // so a refused rm deletes nothing.
    if !dry_run {
        let origins: Vec<(PathBuf, Option<PathBuf>)> = hits
            .iter()
            .map(|e| (e.path(), e.original.clone()))
            .collect();
        if let Some(code) = crate::allow_roots::refuse_outside_or_unplaced(prog, &origins) {
            return code;
        }
        if let Some(code) = crate::permanent_guard::check_count(prog, hits.len() as u64) {
            return code;
        }
    }
    // On a terminal, or with -i, rm names the matches and asks once.
    if crate::rm_ask::would_ask(dry_run, json) {
        let named: Vec<(String, u64)> = hits
            .iter()
            .map(|e| {
                let size = crate::finder_total::measure_item(&e.path()).0;
                (crate::util::term_path(&e.shown), size)
            })
            .collect();
        if !crate::rm_ask::confirm(prog, &named) {
            return 0;
        }
    }
    for e in hits {
        let path_s = e.shown.to_string_lossy();
        // The git scan reads the whole tree and can take a while, so it comes
        // first; the item must still be the one listed after it, and after
        // the question. One already gone needs nothing done; another in its
        // place stays.
        if !force && !crate::util::is_gone(&e.path()) {
            if let Some(work) = crate::du_git::risky_tree(&e.path()) {
                eprintln!(
                    "{prog}: refusing to remove '{}': it holds {} git work; \
                     restore it, or pass -f to remove it anyway",
                    crate::util::err_path(&e.shown),
                    work.label()
                );
                status = 1;
                continue;
            }
        }
        let path = match e.checked() {
            Ok(p) => p,
            Err(_) if dry_run => e.path(),
            Err(Stale::Gone) => continue,
            Err(s) => {
                eprintln!("{prog}: {}", s.reason(&e.name));
                status = 1;
                continue;
            }
        };
        let m = crate::finder_total::measure_item(&path);
        let sz = m.0;
        if dry_run {
            crate::util::HumanOutput::new(json, !json || verbose)
                .line(&e.shown.display().to_string());
        } else if let Err(err) = crate::permanent_guard::remove(&path) {
            crate::finder_total::uncarried(&e.trash);
            eprintln!(
                "{prog}: cannot remove '{}': {err}",
                crate::util::err_path(&path)
            );
            status = 1;
            continue;
        } else {
            crate::finder_total::carry(&e.trash, m, false);
            crate::util::HumanOutput::new(json, verbose)
                .line(&format!("removed '{}'", e.shown.display()));
        }
        removed += 1;
        bytes = bytes.saturating_add(sz);
        matched.push(path_s.into_owned());
    }
    let noun = if removed == 1 { "item" } else { "items" };
    if json {
        let m: Vec<String> = matched
            .iter()
            .map(|p| format!("\"{}\"", crate::util::json_escape(p)))
            .collect();
        println!(
            "{{\"dry_run\":{},\"removed\":{removed},\"bytes\":{bytes},\"matches\":[{}]}}",
            dry_run,
            m.join(",")
        );
    } else if dry_run {
        eprintln!(
            "Would permanently remove {removed} {noun} ({}, approximately reclaimable)",
            crate::fastdelete::format_bytes(bytes)
        );
    } else if removed > 0 || verbose {
        eprintln!("Permanently removed {removed} {noun}");
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rm_regexes_compose_a_decomposed_pattern() {
        let typed = regex_lite::Regex::new("/ne\u{301}e\\.txt$").unwrap();
        let rs = nfc_regexes(&[typed]);
        assert!(rs[0].is_match("/tmp/n\u{e9}e.txt"));
    }

    #[test]
    fn under_sees_through_a_linked_folder_on_either_side() {
        let base = std::env::temp_dir().join(format!("rtrash-under-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real/sub")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(base.join("real"), &link).unwrap();
        let real = std::fs::canonicalize(base.join("real")).unwrap();
        // The record names the link, the scope the real folder, and back.
        assert!(under(&link.join("sub/gone.txt"), &real.join("sub")));
        assert!(under(&real.join("sub/gone.txt"), &link.join("sub")));
        assert!(!under(&real.join("subway/x"), &link.join("sub")));
        assert!(!under(&real.join("other.txt"), &link.join("sub")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn finder_paths_match_across_a_link_and_a_decomposed_name() {
        let base = std::env::temp_dir().join(format!("rtrash-fpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(base.join("real"), &link).unwrap();
        // Composed through the link, decomposed through the real folder.
        let typed = link.join("n\u{e9}e.txt");
        let given = base.join("real/ne\u{301}e.txt");
        assert_eq!(FinderPath::item(&typed), FinderPath::item(&given));
        assert!(same_path(&typed, &given));
        let (inside, top) = (FinderPath::resolved(&typed), FinderPath::resolved(&base));
        assert!(inside.is_under(&top));
        // An item that is itself a link keeps its own name.
        let item = FinderPath::item(&link);
        assert_ne!(item, FinderPath::resolved(&link));
        assert_eq!(
            item.as_path().file_name(),
            Some(std::ffi::OsStr::new("link"))
        );
        assert!(!same_path(&typed, &base.join("real/other.txt")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn log_lines_round_trip_odd_names() {
        let l = Logged {
            batch: "1700000000000-42".into(),
            epoch: 1_700_000_000,
            name: "a\tb %é".into(),
            original: PathBuf::from("/x/a\tb %é"),
            trash: PathBuf::from("/Volumes/X/.Trashes/501"),
        };
        let line = format!(
            "{}\t{}\t{}\t{}\t{}",
            l.batch,
            l.epoch,
            url_encode(l.name.as_bytes()),
            url_encode(l.original.as_os_str().as_bytes()),
            url_encode(l.trash.as_os_str().as_bytes())
        );
        assert_eq!(parse_line(&line), Some(l));
        assert_eq!(parse_line("broken"), None);
    }

    #[cfg(feature = "tui")]
    #[test]
    fn browser_restore_refuses_a_taken_place_unless_forced() {
        use crate::restore_tui::TuiItem;
        let base = std::env::temp_dir().join(format!("rtrash-fs-{}", std::process::id()));
        let trash = base.join(".Trash");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("f"), b"old").unwrap();
        fs::write(base.join("f"), b"taken").unwrap();
        let e = Entry::scanned(&trash, "f".into(), Some(base.join("f")));
        assert!(e.restore(false).is_err());
        assert_eq!(fs::read(base.join("f")).unwrap(), b"taken");
        assert_eq!(e.restore(true).unwrap().0, base.join("f"));
        assert_eq!(fs::read(base.join("f")).unwrap(), b"old");
        let none = Entry {
            original: None,
            ..e
        };
        assert!(none.missing());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_to_leaves_an_item_that_took_the_name() {
        let base = std::env::temp_dir().join(format!("rtrash-took-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let trash = base.join(".Trash");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("a.o"), "listed").unwrap();
        let e = Entry::scanned(&trash, "a.o".into(), Some(base.join("a.o")));
        // A later item takes the freed name before the restore runs.
        fs::write(base.join("next"), "later").unwrap();
        fs::rename(base.join("next"), trash.join("a.o")).unwrap();
        let err = e.restore_to(&base.join("a.o"), false).unwrap_err();
        assert!(err.contains("changed in the trash"), "{err}");
        assert!(fs::symlink_metadata(base.join("a.o")).is_err());
        fs::remove_file(trash.join("a.o")).unwrap();
        let err = e.restore_to(&base.join("a.o"), false).unwrap_err();
        assert!(err.contains("no longer in the trash"), "{err}");
        let _ = fs::remove_dir_all(&base);
    }
}
