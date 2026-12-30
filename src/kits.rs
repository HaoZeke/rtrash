//! `rtrash kits` reports which staged git kits below a directory are
//! wholly on their live remote. `--trash` removes the safe ones.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::holders::Snapshot;
use crate::util::{
    arg_path, err_path, err_text, format_bytes, json_escape, plural, str_from_os_ref, term_path,
    term_text,
};

mod change;
mod check;
mod git;
mod mbox;
mod pause;
mod remote;
mod remove;
mod state;
mod walk;

use check::{Checker, Reason, Rules, Verdict};
use walk::{Blocked, Fence, Kind, Print, Stores, Tree};

const HELP: &str = "\
Usage: {prog} [OPTION]... DIR
Report the staged git kits under DIR and whether all of their work is on
a live remote. A kit is a repository, a *.bundle file directly in DIR, or
a directory of those with only metadata files beside them. Nothing is
moved unless --trash is given.

A kit is safe when every ref, stash entry, HEAD and bundle head is on
the live remote, as git ls-remote lists it in this run. A target branch
must have the commit, or a commit with the same root tree. A
remote-tracking ref or a tag is also confirmed when any live branch or
tag has that same commit. refs/remotes in the kit is not evidence for
any other commit. A kit with uncommitted or unknown files is refused,
and so is one that a process holds, that changed within --older-than,
or that a keep list names. Holders, age, hold markers and the keep lists
are checked on every run. A cached verdict is reused only when the kit's
files, its lines of --remote-map, the remote heads and the options are
unchanged.

  -n, --dry-run          report only (the default)
      --trash            move each safe kit to the trash
      --purge            with --trash, also delete the trash entries that
                         this run made
      --json             print the report as JSON
      --depth=N          how far below DIR a kit may sit (default 3)
      --older-than=AGE   refuse a kit changed more recently than AGE
                         (default 1h; a bare number is days)
      --whole-entry-age  take that age from everything in the entry of DIR
                         that the kit is in
      --keep-from=FILE   paths to leave alone, one per line, absolute or
                         relative to DIR (repeatable)
      --remote-map=FILE  PATH<TAB>URL lines that name the remote of the kits
                         at or below PATH (repeatable; the longest PATH wins,
                         and more lines with it name more remotes)
      --remote=URL       a remote for kits that name none (repeatable)
      --target=BRANCH    a branch that confirms work (repeatable; default:
                         the default branch of the remote, main and develop)
      --sidecar=GLOB     one more metadata file a kit may carry, at most
                         1 MiB (repeatable)
      --hold-marker=GLOB one more file name that holds the directory it is
                         in, in any case (repeatable)
      --state-dir=PATH   where the verdicts, the fetched history and the run
                         lock live (default: rtrash/kits in the user's state
                         directory)
      --no-cache         check every kit again
      --time-budget=DURATION
                         end the checks after this long (90s, 30m, 2h).
                         When an entry is left, keep the verdicts and move
                         nothing. A kit whose check used most of the time
                         in 2 runs and did not end is refused with
                         time-budget, until the kit changes or a run has
                         more time or no budget
      --trash-dir=PATH   with --trash, put into this trash root
      --home-only        with --trash, use the home trash
      --help             display this help and exit
      --version          output version information and exit

Metadata files that need no --sidecar: HEAD.txt, SHA256SUMS, SHA256SUMS.*,
BODY.md, RESULT.md, MSG.txt, PROGRESS.md, LJOS-NOTES.org, LAND.md, STATUS,
BASE.txt, TIP, manifest.toml, *.log and *.log.zst. A git format-patch file,
also as *.mbox.zst, is known when its commits are confirmed and its
messages, paths and blob ids are theirs. The lines of its hunks are not
compared.

A file named KEEP.txt, KEEP.md, HOLD.txt or HOLD.md, in any case, holds the
directory it is in. A kit in, below or around that directory is refused.

Exit status is 0 when the report is done, also when kits are refused. It is
1 when DIR or a list cannot be read, another run works on DIR, or a safe
kit could not be removed, 2 on a usage error, 3 when the time budget ended
the run before every entry was checked, and 130 after Ctrl-C. A run that
ends early keeps its verdicts, and the next one goes on from them.
";

/// The metadata files a kit may carry.
const SIDECARS: &[&str] = &[
    "HEAD.txt",
    "SHA256SUMS",
    "SHA256SUMS.*",
    "BODY.md",
    "RESULT.md",
    "MSG.txt",
    "PROGRESS.md",
    "LJOS-NOTES.org",
    "LAND.md",
    "STATUS",
    "BASE.txt",
    "TIP",
    "manifest.toml",
    "*.log",
    "*.log.zst",
];

/// The files that hold the directory they are in, in lower case.
const MARKERS: &[&str] = &["keep.txt", "keep.md", "hold.txt", "hold.md"];

struct Args {
    dir: PathBuf,
    trash: bool,
    purge: bool,
    json: bool,
    depth: usize,
    older_than: i64,
    whole_entry_age: bool,
    keep_from: Vec<PathBuf>,
    remote_map: Vec<PathBuf>,
    remotes: Vec<String>,
    targets: Vec<String>,
    sidecars: Vec<String>,
    /// In lower case.
    markers: Vec<String>,
    state_dir: Option<PathBuf>,
    no_cache: bool,
    time_budget: Option<Duration>,
    trash_dir: Option<PathBuf>,
    home_only: bool,
}

fn usage_err(prog: &str, msg: &str) -> i32 {
    eprintln!("{prog}: {msg}");
    eprintln!("Try '{prog} --help' for more information.");
    2
}

fn parse(prog: &str, args: &[String]) -> Result<Option<Args>, i32> {
    let mut parsed = Args {
        dir: PathBuf::new(),
        trash: false,
        purge: false,
        json: false,
        depth: 3,
        older_than: 3600,
        whole_entry_age: false,
        keep_from: Vec::new(),
        remote_map: Vec::new(),
        remotes: Vec::new(),
        targets: Vec::new(),
        sidecars: SIDECARS.iter().map(|s| s.to_string()).collect(),
        markers: MARKERS.iter().map(|s| s.to_string()).collect(),
        state_dir: None,
        no_cache: false,
        time_budget: None,
        trash_dir: None,
        home_only: false,
    };
    let bad = |msg: &str| Err(usage_err(prog, msg));
    let mut dry_run = false;
    let mut dirs: Vec<&String> = Vec::new();
    let mut args_left = args.iter();
    while let Some(arg) = args_left.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", HELP.replace("{prog}", prog));
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("{prog} (rtrash) {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-n" | "--dry-run" => dry_run = true,
            "--trash" => parsed.trash = true,
            "--purge" => parsed.purge = true,
            "--json" => parsed.json = true,
            "--no-cache" => parsed.no_cache = true,
            "--home-only" => parsed.home_only = true,
            "--whole-entry-age" => parsed.whole_entry_age = true,
            "--" => dirs.extend(args_left.by_ref()),
            other if !other.starts_with('-') || other == "-" => dirs.push(arg),
            other => {
                let (name, value) = match other.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (other, None),
                };
                let known = [
                    "--depth",
                    "--older-than",
                    "--keep-from",
                    "--remote-map",
                    "--remote",
                    "--target",
                    "--sidecar",
                    "--hold-marker",
                    "--state-dir",
                    "--time-budget",
                    "--trash-dir",
                ];
                if !known.contains(&name) {
                    return bad(&format!("unrecognized option '{}'", err_text(name)));
                }
                let next = || args_left.next().map(String::as_str);
                let Some(value) = value.or_else(next).filter(|v| !v.is_empty()) else {
                    return bad(&format!("option '{name}' requires a value"));
                };
                match name {
                    "--depth" => match value.parse() {
                        Ok(n) if n > 0 => parsed.depth = n,
                        _ => return bad("--depth wants a whole number from 1 on"),
                    },
                    "--older-than" => match crate::filters::parse_age_secs(value) {
                        Ok(secs) => parsed.older_than = secs,
                        Err(e) => return bad(&format!("--older-than: {e}")),
                    },
                    "--keep-from" => parsed.keep_from.push(arg_path(value)),
                    "--remote-map" => parsed.remote_map.push(arg_path(value)),
                    "--remote" => parsed.remotes.push(value.to_string()),
                    "--target" => {
                        let name = value.strip_prefix("refs/heads/").unwrap_or(value);
                        parsed.targets.push(name.to_string());
                    }
                    "--sidecar" => parsed.sidecars.push(value.to_string()),
                    "--hold-marker" if value.contains('/') => {
                        return bad("--hold-marker wants a file name or a glob of one");
                    }
                    "--hold-marker" => parsed.markers.push(value.to_lowercase()),
                    "--time-budget" => {
                        // A bare number is days for an age, and a guess here.
                        let unit = value.contains(|c: char| c.is_ascii_alphabetic());
                        let secs = crate::filters::parse_age_secs(value).ok();
                        match secs.and_then(|s| u64::try_from(s).ok()).filter(|_| unit) {
                            Some(secs) => parsed.time_budget = Some(Duration::from_secs(secs)),
                            None => {
                                return bad("--time-budget wants a duration such as 90s or 30m")
                            }
                        }
                    }
                    "--state-dir" => parsed.state_dir = Some(arg_path(value)),
                    _ => parsed.trash_dir = Some(arg_path(value)),
                }
            }
        }
    }
    if dry_run && parsed.trash {
        return bad("--trash and --dry-run cannot be used together");
    }
    if parsed.purge && !parsed.trash {
        return bad("--purge needs --trash");
    }
    match dirs[..] {
        [dir] if !dir.is_empty() => parsed.dir = arg_path(dir),
        [] => return bad("missing DIR"),
        _ => return bad("one DIR at a time"),
    }
    Ok(Some(parsed))
}

/// 32 hex digits that name `text`, for file names and comparisons.
fn hash_text(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let half = |salt: u8| {
        let mut h = std::hash::DefaultHasher::new();
        h.write_u8(salt);
        text.hash(&mut h);
        h.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

/// What became of a kit.
enum Action {
    None,
    /// The name of the trash entry, where put gives one.
    Moved {
        entry: Option<String>,
        purged: bool,
    },
    /// Why, and the trash entry when the kit was moved.
    Failed(String, Option<String>),
}

struct Kit {
    path: PathBuf,
    bytes: u64,
    newest: i64,
    fingerprint: String,
    verdict: Verdict,
    /// Why this run refuses it, for what no cache holds.
    now: Vec<Reason>,
    cached: bool,
    action: Action,
}

impl Kit {
    fn is_safe(&self) -> bool {
        self.verdict.reasons.is_empty() && self.now.is_empty()
    }
}

/// The lists that keep a path from being removed.
struct Keeps {
    /// `--keep-from`, each path as written and with its links resolved.
    from: Vec<PathBuf>,
    file: crate::keep::Keep,
    config: Vec<String>,
}

impl Keeps {
    fn reasons(&self, tree: &Tree, at: usize, path: &Path) -> Vec<Reason> {
        let mut out = Vec::new();
        let near = |p: &Path| path.starts_with(p) || p.starts_with(path);
        if let Some(p) = self.from.iter().find(|p| near(p)) {
            out.push(Reason::new("keep-from", str_from_os_ref(p.as_os_str())));
        }
        if self.file.protects(path) {
            out.push(Reason::new("keep-file", "the rtrash keep file names it"));
        }
        for pattern in &self.config {
            let hit = if pattern.contains(['*', '?', '[']) {
                let matches =
                    |p: &Path| crate::util::fnmatch(pattern, &str_from_os_ref(p.as_os_str()));
                path.ancestors().any(matches)
                    || (at..tree.nodes[at].end).any(|n| matches(&tree.path(n)))
            } else {
                near(&arg_path(pattern))
            };
            if hit {
                out.push(Reason::new(
                    "protected",
                    format!("protect.paths has {pattern}"),
                ));
                break;
            }
        }
        #[cfg(unix)]
        if let Some(p) = crate::safety::protected_by(path, crate::put::protected()) {
            out.push(Reason::new(
                "protected",
                format!("the safe-rm list has {p}"),
            ));
        }
        out
    }
}

/// What one run needs to judge the entries of DIR.
struct Judge<'a> {
    dir: &'a Path,
    checker: Checker<'a>,
    fence: &'a Fence,
    cache: state::Cache,
    keeps: Keeps,
    holders: Snapshot,
    /// A kit changed after this time is too young.
    cutoff: i64,
    /// Whether everything in an entry of DIR counts for the age of its kits.
    whole_entry_age: bool,
    markers: &'a [String],
    depth: usize,
    time_budget: Option<Duration>,
    /// When the first check could start.
    start: Instant,
}

/// An objects directory and another one it borrows from.
type Borrow = (PathBuf, PathBuf);

#[derive(Default)]
struct Entry {
    name: OsString,
    kits: Vec<Kit>,
    borrows: Vec<Borrow>,
    /// The run ended before all in it was judged.
    cut: bool,
}

impl Judge<'_> {
    /// Judge the entry `name` of DIR, and what it holds when it is refused.
    fn entry(&self, name: &OsStr, borrows: &[Borrow]) -> Entry {
        let mut entry = Entry {
            name: name.to_owned(),
            cut: self.checker.ends(),
            ..Entry::default()
        };
        if entry.cut {
            return entry;
        }
        let start = Instant::now();
        let tree = Tree::walk(self.dir, name, self.fence);
        entry.borrows = self.checker.borrowed(&tree);
        let walk = start.elapsed();
        // Whether git may run in the work tree of each kit judged so far.
        let mut opens: HashMap<usize, bool> = HashMap::new();
        let mut todo = vec![(0, 1)];
        while let Some((at, depth)) = todo.pop() {
            if !holds_work(&tree, at) {
                continue;
            }
            let Some(mut kit) = self.kit(&tree, at, borrows, walk) else {
                entry.cut = true;
                break;
            };
            kit.now.extend(self.enclosing(&tree, at, &opens));
            opens.insert(at, !kit.verdict.stops_git);
            if !kit.is_safe() && depth < self.depth && !tree.is_git_dir(at) {
                // A bundle here is part of what was refused, not a kit.
                let below = tree
                    .children(at)
                    .filter(|&c| tree.nodes[c].name != ".git" && !check::is_bundle(&tree, c));
                todo.extend(below.map(|c| (c, depth + 1)));
            }
            entry.kits.push(kit);
        }
        if !entry.cut && !stopped() {
            self.cache.finish(name);
        }
        entry
    }

    /// Judge the kit at `at` in the entry `tree`, whose walk took `walk`.
    /// `None` when the run ended before there was a verdict.
    fn kit(&self, tree: &Tree, at: usize, borrows: &[Borrow], walk: Duration) -> Option<Kit> {
        let start = Instant::now();
        let entry = &tree.nodes[0].name;
        let path = tree.path(at);
        let fingerprint = tree.fingerprint(at, Print::Whole);
        let mapped = self.checker.rules.mapped_in(&path);
        let rests_on = hash_text(&format!("{fingerprint} {mapped:?}"));
        let name = str_from_os_ref(path.as_os_str());
        let mut now = self.keeps.reasons(tree, at, &path);
        now.extend(self.marker_in(tree, at));
        now.extend(self.marker_above(&path));
        let newest = tree.newest(at, &HashSet::new());
        if newest > self.cutoff {
            let when = crate::platform::epoch_to_iso_utc(newest);
            now.push(Reason::new("young", format!("changed at {when}")));
        } else {
            now.extend(self.young_entry(tree, &HashSet::new()));
        }
        // An edit could leave the fingerprint as it is, so no verdict on it is
        // used again and nothing moves on it.
        let guess = tree.guess(at);
        now.extend(guess.map(|n| {
            let what = format!("the file system has no change time for {}", tree.rel(at, n));
            Reason::new("no-change-time", what)
        }));
        now.extend(holder(&self.holders, &path));
        let lent = borrows
            .iter()
            .find(|(by, from)| from.starts_with(&path) && !by.starts_with(&path));
        if let Some((by, _)) = lent {
            let by = str_from_os_ref(by.as_os_str());
            now.push(Reason::new(
                "borrowed-objects",
                format!("{by} uses its objects"),
            ));
        }
        let kept = self.cache.get(&name, &rests_on);
        let kept = kept.filter(|_| guess.is_none());
        let kept = kept.filter(|(v, _)| self.checker.still_holds(tree, at, v));
        let budget = self.time_budget.map(|b| b.as_secs());
        let given_up = budget.filter(|_| kept.is_none());
        let given_up =
            given_up.and_then(|b| self.cache.gave_up(&name, &rests_on, b, !now.is_empty()));
        let gives_up = given_up.is_some();
        let (verdict, cached) = if let Some(kept) = kept {
            kept
        } else if let Some(why) = given_up {
            let mut verdict = Verdict::default();
            verdict.push(Reason::new("time-budget", why));
            (verdict, false)
        } else if let Some(verdict) = self.checker.check(tree, at) {
            (verdict, false)
        } else {
            let all = self.checker.deadline.map(|d| d.duration_since(self.start));
            let most = (walk + start.elapsed()) * 4 >= all.unwrap_or_default() * 3;
            if let Some(budget) = budget.filter(|_| !stopped()) {
                self.cache.cut(entry, name, rests_on, budget, most);
            }
            return None;
        };
        // Ctrl-C makes the git runs of a check fail.
        if !gives_up && !stopped() {
            if !verdict.passing {
                self.cache.note(name, rests_on, &verdict);
            } else if let Some(budget) = budget {
                self.cache.cut(entry, name, rests_on, budget, false);
            }
        }
        Some(Kit {
            bytes: tree.bytes(at),
            newest,
            fingerprint,
            cached,
            verdict,
            now,
            action: Action::None,
            path,
        })
    }

    /// Why the age of the whole entry `tree` of DIR keeps the kits in it.
    /// The directories in `emptied` do not count.
    fn young_entry(&self, tree: &Tree, emptied: &HashSet<PathBuf>) -> Option<Reason> {
        if !self.whole_entry_age {
            return None;
        }
        let newest = tree.newest(0, emptied);
        let name = tree.nodes[0].name.to_string_lossy();
        let when = crate::platform::epoch_to_iso_utc(newest);
        (newest > self.cutoff).then(|| Reason::new("young", format!("{name} changed at {when}")))
    }

    fn is_marker(&self, name: &OsStr) -> bool {
        let name = name.to_string_lossy().to_lowercase();
        let mut globs = self.markers.iter();
        globs.any(|glob| crate::util::fnmatch(glob, &name))
    }

    /// Why a hold marker at or below `at` keeps it.
    fn marker_in(&self, tree: &Tree, at: usize) -> Option<Reason> {
        let file = [Kind::File, Kind::Link, Kind::Special];
        let git_dirs = || -> Vec<usize> {
            let all = 0..tree.nodes.len();
            all.filter(|&n| tree.is_git_dir(n)).collect()
        };
        let found = (at..tree.nodes[at].end)
            .filter(|&n| file.contains(&tree.nodes[n].kind) && self.is_marker(&tree.nodes[n].name))
            .find(|&n| !check::in_refs(tree, n, &git_dirs()))?;
        Some(Reason::new("hold-marker", tree.rel(0, found)))
    }

    /// Why a hold marker beside `path`, or in a directory above it up to
    /// DIR, keeps it. The names are read anew each time.
    fn marker_above(&self, path: &Path) -> Option<Reason> {
        let above = path.ancestors().skip(1);
        for dir in above.take_while(|d| d.starts_with(self.dir)) {
            let names = std::fs::read_dir(dir).and_then(|d| {
                d.map(|e| e.and_then(|e| Ok((e.file_name(), e.file_type()?.is_dir()))))
                    .collect::<Result<Vec<_>, _>>()
            });
            let names = match names {
                Ok(names) => names,
                Err(e) => {
                    let what = format!("{}: {e}", str_from_os_ref(dir.as_os_str()));
                    return Some(Reason::new("unreadable", what));
                }
            };
            let mut names = names.iter();
            if let Some((name, _)) = names.find(|(n, is_dir)| !is_dir && self.is_marker(n)) {
                let place = str_from_os_ref(dir.join(name).as_os_str());
                return Some(Reason::new("hold-marker", place));
            }
        }
        None
    }

    /// Why `at` cannot go on its own: a repository around it tracks it, or
    /// cannot be asked.
    fn enclosing(&self, tree: &Tree, at: usize, opens: &HashMap<usize, bool>) -> Option<Reason> {
        let mut up = at;
        while up != 0 {
            up = tree.nodes[up].parent;
            let Some(git) = tree.child(up, ".git") else {
                continue;
            };
            let place = tree.rel(0, up);
            if !tree.is_git_dir(git) || opens.get(&up) != Some(&true) {
                let what = format!("the repository around it, {place}, cannot be asked");
                return Some(Reason::new("enclosing-repository", what));
            }
            match self.checker.tracks(tree, up, at) {
                Ok(false) => {}
                Ok(true) => {
                    let what = format!("the repository {place} tracks files in it");
                    return Some(Reason::new("enclosing-repository", what));
                }
                Err(e) => return Some(Reason::new("git-error", e)),
            }
        }
        None
    }
}

/// The processes that hold something in `dir`, and how many could not be
/// inspected. Every machine has some that a plain user cannot, so they are
/// counted apart and refuse no kit.
fn holders_in(dir: &Path) -> (Snapshot, usize) {
    let mut seen = Snapshot::take_under(&[dir.to_path_buf()]);
    let hidden = std::mem::take(&mut seen.unreadable);
    (seen, hidden)
}

/// Why `path` counts as held: a process holds it, or nobody could look.
fn holder(seen: &Snapshot, path: &Path) -> Option<Reason> {
    let probe = seen.probe(path);
    if !probe.holds.is_empty() {
        let who = crate::holders::describe(&probe.holds);
        return Some(Reason::new("in-use", who));
    }
    let gap = seen.gap_of(usize::from(probe.unchecked))?;
    Some(Reason::new("holder-check", gap))
}

/// Whether there is a repository or a bundle at or below `at`, or a place
/// that could hold one and was not read.
fn holds_work(tree: &Tree, at: usize) -> bool {
    let range = at..tree.nodes[at].end;
    tree.errors.iter().any(|(n, _)| range.contains(n))
        || range.clone().any(|n| {
            tree.nodes[n].name == ".git" || check::is_bundle(tree, n) || tree.is_git_dir(n)
        })
}

#[cfg(unix)]
fn stopped() -> bool {
    crate::interrupt::requested()
}

#[cfg(not(unix))]
fn stopped() -> bool {
    false
}

#[cfg(unix)]
fn as_root() -> bool {
    // SAFETY: geteuid takes nothing and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn as_root() -> bool {
    true
}

/// The lines of a list file but the blank ones and those that start with #.
fn read_list(prog: &str, file: &Path) -> Result<Vec<String>, i32> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(crate::util::str_from_bytes(bytes)
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .collect()),
        Err(e) => {
            eprintln!("{prog}: cannot read {}: {e}", err_path(file));
            Err(1)
        }
    }
}

/// The places `raw` may mean, read from DIR as typed and as resolved, with
/// and without the links on the way resolved.
fn places(raw: &str, dirs: &[&Path; 2], stores: &Stores) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        let path = dir.join(arg_path(raw));
        out.extend(walk::lexical(&path));
        out.extend(stores.resolve(dir, &path));
    }
    out.sort();
    out.dedup();
    out
}

fn read_lists(
    prog: &str,
    args: &Args,
    dirs: &[&Path; 2],
    stores: &Stores,
) -> Result<(Keeps, BTreeMap<PathBuf, Vec<String>>), i32> {
    let mut from = Vec::new();
    for file in &args.keep_from {
        for line in read_list(prog, file)? {
            from.extend(places(&line, dirs, stores));
            from.extend(places(line.trim(), dirs, stores));
        }
    }
    let mut map: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for file in &args.remote_map {
        for line in read_list(prog, file)? {
            let Some((path, url)) = line.split_once('\t') else {
                eprintln!("{prog}: {}: a line is not PATH<TAB>URL", err_path(file));
                return Err(1);
            };
            let url = url.trim().to_string();
            for place in places(path, dirs, stores) {
                let urls = map.entry(place).or_default();
                if !urls.contains(&url) {
                    urls.push(url.clone());
                }
            }
        }
    }
    let file = crate::keep::Keep::load().map_err(|e| {
        eprintln!("{prog}: cannot read the keep file: {e}");
        1
    })?;
    let config = crate::config::get().list("protect", "paths");
    let config = config
        .iter()
        .map(|p| p.trim().trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty() && !p.starts_with('#'))
        .collect();
    Ok((Keeps { from, file, config }, map))
}

/// The DIR to work on, resolved, once it is known to be no store.
fn open_dir(prog: &str, typed: &Path, stores: &Stores) -> Result<PathBuf, i32> {
    let failed = |e: String| {
        eprintln!("{prog}: {}: {}", err_path(typed), err_text(&e));
        1
    };
    let dir = match stores.resolve(typed, Path::new("")) {
        Ok(dir) => dir,
        Err(Blocked::Stores) => {
            let what = format!("{} is in the agent stores", err_path(typed));
            return Err(usage_err(prog, &what));
        }
        Err(Blocked::Io(e)) => return Err(failed(e)),
    };
    let meta = std::fs::symlink_metadata(&dir).map_err(|e| failed(e.to_string()))?;
    if !meta.is_dir() {
        return Err(failed("not a directory".to_string()));
    }
    if crate::util::is_there(&dir.join(".git")) {
        let what = format!(
            "{} is a repository itself; name the directory that holds it",
            err_path(&dir)
        );
        return Err(usage_err(prog, &what));
    }
    Ok(dir)
}

fn open_state(prog: &str, args: &Args, dir: &Path, stores: &Stores) -> Result<PathBuf, i32> {
    let Some(raw) = args.state_dir.clone().or_else(state::default_dir) else {
        return Err(usage_err(prog, "no home directory; give --state-dir"));
    };
    let place = walk::lexical(&raw).map_err(|e| Blocked::Io(e.to_string()));
    let place = match place.and_then(|p| stores.resolve(&p, Path::new(""))) {
        Ok(p) => p,
        Err(Blocked::Stores) => {
            return Err(usage_err(
                prog,
                "the state directory is in the agent stores",
            ));
        }
        Err(Blocked::Io(e)) => {
            eprintln!("{prog}: {}", err_text(&e));
            return Err(1);
        }
    };
    if place.starts_with(dir) {
        return Err(usage_err(prog, "the state directory must lie outside DIR"));
    }
    state::open(&place).map_err(|e| {
        eprintln!("{prog}: {}: {e}", err_path(&place));
        1
    })?;
    Ok(place)
}

fn fence(dir: &Path, args: &Args, stores: Stores) -> io::Result<Fence> {
    let mut trash: Vec<PathBuf> = Vec::new();
    trash.extend(args.trash_dir.iter().filter_map(|t| walk::lexical(t).ok()));
    #[cfg(unix)]
    let mounts = {
        trash.push(crate::trashdir::home_trash());
        crate::trashdir::mount_points().into_iter().collect()
    };
    #[cfg(not(unix))]
    let mounts = std::collections::HashSet::new();
    Fence::new(dir, mounts, trash, stores)
}

/// What every verdict rests on beside its kit and the remotes.
fn options_key(args: &Args) -> String {
    let mut text = String::new();
    for list in [&args.targets, &args.sidecars, &args.remotes] {
        list.iter().for_each(|v| text.push_str(&format!("{v:?},")));
        text.push('\n');
    }
    hash_text(&text)
}

pub fn run(prog: &str, args: &[String]) -> i32 {
    match parse(prog, args) {
        Ok(Some(args)) => run_inner(prog, &args).unwrap_or_else(|code| code),
        Ok(None) => 0,
        Err(code) => code,
    }
}

fn run_inner(prog: &str, args: &Args) -> Result<i32, i32> {
    let deadline = args
        .time_budget
        .and_then(|budget| Instant::now().checked_add(budget));
    let stores = Stores::new();
    let typed = walk::lexical(&args.dir).map_err(|e| {
        eprintln!("{prog}: {}: {e}", err_path(&args.dir));
        1
    })?;
    let dir = open_dir(prog, &typed, &stores)?;
    remove::refuse_early(prog, args, &dir)?;
    let (keeps, map) = read_lists(prog, args, &[&typed, &dir], &stores)?;
    let Some(bin) = crate::du_git::find_git() else {
        eprintln!("{prog}: git is not on PATH");
        return Err(1);
    };
    let state = open_state(prog, args, &dir, &stores)?;
    let key = hash_text(&str_from_os_ref(dir.as_os_str()));
    let _lock = match state::Lock::take(&state, &key) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("{prog}: another run works on {}", err_path(&dir));
            return Err(1);
        }
        Err(e) => {
            eprintln!("{prog}: cannot lock {}: {e}", err_path(&state));
            return Err(1);
        }
    };
    #[cfg(unix)]
    crate::interrupt::stop_then_quit();
    let unread = |e: io::Error| {
        eprintln!("{prog}: cannot read {}: {e}", err_path(&dir));
        1
    };
    let mut names: Vec<OsString> = std::fs::read_dir(&dir)
        .and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect())
        .map_err(unread)?;
    let fence = fence(&dir, args, stores).map_err(unread)?;
    let options = options_key(args);
    let rules = Rules {
        map,
        remotes: args.remotes.clone(),
        sidecars: args.sidecars.clone(),
    };
    let remotes = remote::Remotes::new(&bin, &state, &key, &args.targets);
    let (holders, hidden) = holders_in(&dir);
    if hidden > 0 {
        let hint = if as_root() { "" } else { "; root can" };
        eprintln!(
            "{prog}: note: {} could not be inspected, so a kit that one holds is not refused{hint}",
            plural(hidden as u64, "process", "processes")
        );
    }
    let judge = Judge {
        dir: &dir,
        checker: Checker {
            bin: &bin,
            stores: &fence.stores,
            remotes: &remotes,
            rules: &rules,
            deadline,
        },
        fence: &fence,
        cache: state::Cache::load(
            state.join(format!("verdicts-{key}")),
            &options,
            &dir,
            &names,
            !args.no_cache,
        ),
        keeps,
        holders,
        cutoff: crate::util::now_epoch().saturating_sub(args.older_than),
        whole_entry_age: args.whole_entry_age,
        markers: &args.markers,
        depth: args.depth,
        time_budget: args.time_budget,
        start: Instant::now(),
    };
    // A run that is cut again and again must still reach every entry.
    // par_bridge keeps the order.
    let budget = args.time_budget.map(|b| b.as_secs());
    names.sort_by_cached_key(|name| (judge.cache.turn(name, budget), name.clone()));
    let names = names.into_iter().par_bridge();
    let mut entries: Vec<Entry> = names.map(|n| judge.entry(&n, &[])).collect();
    let borrows: Vec<Borrow> = entries.iter().flat_map(|e| e.borrows.clone()).collect();
    if !borrows.is_empty() {
        let lends = |e: &Entry| {
            let top = dir.join(&e.name);
            borrows.iter().any(|(_, from)| from.starts_with(&top))
        };
        let again = entries.par_iter_mut().filter(|e| lends(e));
        again.for_each(|e| *e = judge.entry(&e.name, &borrows));
    }
    if let Err(e) = judge.cache.save() {
        eprintln!("{prog}: warning: the verdicts were not kept: {e}");
    }
    if stopped() {
        eprintln!("{prog}: stopped by Ctrl-C; nothing was moved");
        return Err(130);
    }
    let missed = entries.iter().filter(|e| e.cut).count();
    let other = entries
        .iter()
        .filter(|e| e.kits.is_empty() && !e.cut)
        .count();
    let mut kits: Vec<Kit> = entries.into_iter().flat_map(|e| e.kits).collect();
    kits.sort_by(|a, b| a.path.cmp(&b.path));
    let mut code = 0;
    if missed > 0 {
        let entries = plural(missed as u64, "entry", "entries");
        eprintln!(
            "{prog}: the time budget ran out with {entries} not reached; nothing was moved, \
             and the next run goes on from here"
        );
        code = 3;
    } else if args.trash {
        code = remove::run(prog, args, &judge, &mut kits);
    }
    if args.json {
        println!("{}", json(&dir, args, &kits, (other, missed), hidden));
    } else {
        print_report(&kits, other, missed);
    }
    Ok(code)
}

struct Totals {
    safe: usize,
    refused: usize,
    cached: usize,
    trashed: usize,
    purged: usize,
    failed: usize,
    bytes: u64,
    safe_bytes: u64,
}

fn totals(kits: &[Kit]) -> Totals {
    let count = |f: &dyn Fn(&Kit) -> bool| kits.iter().filter(|k| f(k)).count();
    let safe = |k: &&Kit| k.is_safe();
    let sum = |sum: u64, k: &Kit| sum.saturating_add(k.bytes);
    // A kit in a refused kit is listed beside it and counts once here.
    let mut outer: Vec<&Kit> = Vec::new();
    for kit in kits {
        if !outer.last().is_some_and(|o| kit.path.starts_with(&o.path)) {
            outer.push(kit);
        }
    }
    Totals {
        safe: count(&|k| k.is_safe()),
        refused: count(&|k| !k.is_safe()),
        cached: count(&|k| k.cached),
        trashed: count(&|k| matches!(k.action, Action::Moved { purged: false, .. })),
        purged: count(&|k| matches!(k.action, Action::Moved { purged: true, .. })),
        failed: count(&|k| matches!(k.action, Action::Failed(..))),
        bytes: outer.into_iter().fold(0, sum),
        safe_bytes: kits.iter().filter(safe).fold(0, sum),
    }
}

fn text(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

fn list<T>(items: impl IntoIterator<Item = T>, item: impl Fn(T) -> String) -> String {
    let items: Vec<String> = items.into_iter().map(item).collect();
    format!("[{}]", items.join(","))
}

fn json(
    dir: &Path,
    args: &Args,
    kits: &[Kit],
    (other, missed): (usize, usize),
    hidden: usize,
) -> String {
    let t = totals(kits);
    format!(
        "{{\"dir\":{},\"dry_run\":{},\"unreadable\":{hidden},\
         \"totals\":{{\"kits\":{},\"safe\":{},\"refused\":{},\"cached\":{},\
         \"trashed\":{},\"purged\":{},\"failed\":{},\"bytes\":{},\
         \"safe_bytes\":{},\"other_entries\":{other},\"not_reached\":{missed}}},\"kits\":{}}}",
        text(&str_from_os_ref(dir.as_os_str())),
        !args.trash,
        kits.len(),
        t.safe,
        t.refused,
        t.cached,
        t.trashed,
        t.purged,
        t.failed,
        t.bytes,
        t.safe_bytes,
        list(kits, kit_json)
    )
}

fn kit_json(kit: &Kit) -> String {
    let reasons = kit.verdict.reasons.iter().chain(&kit.now);
    let reasons = list(reasons, |r| {
        format!(
            "{{\"code\":{},\"detail\":{}}}",
            text(&r.code),
            text(&r.detail)
        )
    });
    let remotes = list(&kit.verdict.uses, |u| {
        let targets = list(&u.targets, |(branch, head)| {
            format!("{{\"branch\":{},\"head\":{}}}", text(branch), text(head))
        });
        format!("{{\"remote\":{},\"targets\":{targets}}}", text(&u.shown))
    });
    let evidence = list(&kit.verdict.evidence, |e| {
        format!(
            "{{\"repo\":{},\"ref\":{},\"local\":{},\"match\":\"{}\",\"remote\":{},\
             \"branch\":{},\"commit\":{}}}",
            text(&e.repo),
            text(&e.name),
            text(&e.local),
            if e.found.exact { "exact" } else { "tree" },
            text(&e.remote),
            text(&e.found.branch),
            text(&e.found.commit)
        )
    });
    let (action, entry, error) = match &kit.action {
        Action::None => ("none", None, None),
        Action::Moved { entry, purged } => {
            let done = if *purged { "purged" } else { "trashed" };
            (done, entry.as_deref(), None)
        }
        Action::Failed(why, name) => ("failed", name.as_deref(), Some(&**why)),
    };
    let or_null = |v: Option<&str>| v.map_or("null".to_string(), text);
    format!(
        "{{\"path\":{},\"bytes\":{},\"newest\":\"{}\",\"verdict\":\"{}\",\"reasons\":{reasons},\
         \"remotes\":{remotes},\"evidence\":{evidence},\"cached\":{},\"action\":\"{action}\",\
         \"entry\":{},\"error\":{}}}",
        text(&str_from_os_ref(kit.path.as_os_str())),
        kit.bytes,
        crate::platform::epoch_to_iso_utc(kit.newest),
        if kit.is_safe() { "safe" } else { "refused" },
        kit.cached,
        or_null(entry),
        or_null(error)
    )
}

/// The most reasons a line of the text report gives.
const SHOWN: usize = 3;

fn print_report(kits: &[Kit], other: usize, missed: usize) {
    for kit in kits {
        let word = match kit.action {
            Action::None if kit.is_safe() => "safe",
            Action::None => "refused",
            Action::Moved { purged: false, .. } => "trashed",
            Action::Moved { purged: true, .. } => "purged",
            Action::Failed(..) => "failed",
        };
        let reasons: Vec<&Reason> = kit.verdict.reasons.iter().chain(&kit.now).collect();
        let mut why: Vec<String> = reasons
            .iter()
            .take(SHOWN)
            .map(|r| format!("{} ({})", r.code, r.detail))
            .collect();
        if let Action::Failed(e, _) = &kit.action {
            why.insert(0, e.clone());
        }
        if reasons.len() > SHOWN {
            why.push(format!("{} more", reasons.len() - SHOWN));
        }
        let why = why.join("; ");
        let (size, path) = (format_bytes(kit.bytes), term_path(&kit.path));
        let gap = if why.is_empty() { "" } else { ": " };
        println!("{word:<8} {size:>8}  {path}{gap}{}", term_text(&why));
    }
    let t = totals(kits);
    let mut line = format!(
        "{}: {} safe ({}), {} refused, {} from the cache",
        plural(kits.len() as u64, "kit", "kits"),
        t.safe,
        format_bytes(t.safe_bytes),
        t.refused,
        t.cached
    );
    for (n, what) in [
        (t.trashed, "trashed"),
        (t.purged, "purged"),
        (t.failed, "failed"),
    ] {
        if n > 0 {
            line.push_str(&format!(", {n} {what}"));
        }
    }
    if other > 0 {
        let entries = plural(other as u64, "other entry", "other entries");
        line.push_str(&format!("; {entries} without git work"));
    }
    if missed > 0 {
        let entries = plural(missed as u64, "entry", "entries");
        line.push_str(&format!("; {entries} not reached"));
    }
    println!("{line}");
}
