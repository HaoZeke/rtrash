//! The state directory: the run lock and the verdicts of the last run.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::check::{Evidence, Reason, Use, Verdict};
use super::remote::Match;

/// `--state-dir`, or `kits` in the user's own state directory for rtrash.
pub fn default_dir() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let base = if cfg!(windows) {
        set("LOCALAPPDATA")
    } else {
        let xdg = set("XDG_STATE_HOME").filter(|p| p.is_absolute());
        xdg.or_else(|| crate::util::home_dir().map(|h| h.join(".local/state")))
    };
    Some(base?.join("rtrash").join("kits"))
}

/// Create the state directory for this user alone. A verdict there can
/// remove a kit, so one that another user could write to is an error.
#[cfg(unix)]
pub fn open(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: getegid(2) reads no memory and cannot fail.
    let own_group = meta.gid() == unsafe { libc::getegid() };
    let open = meta.mode() & 0o002 != 0 || (meta.mode() & 0o020 != 0 && !own_group);
    if !meta.is_dir() || meta.uid() != crate::trashdir::uid() || open {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the state directory must be yours and closed to other writers",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn open(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// The lock on one DIR, kept until the process ends.
pub struct Lock {
    #[cfg(unix)]
    _held: crate::trashdir::TrashLock,
    #[cfg(not(unix))]
    _held: std::fs::File,
}

impl Lock {
    /// `None` when another run has it.
    #[cfg(unix)]
    pub fn take(state: &Path, key: &str) -> io::Result<Option<Lock>> {
        let place = state.join(format!("lock-{key}"));
        match crate::trashdir::TrashLock::try_acquire(&place) {
            Ok(held) => Ok(Some(Lock { _held: held })),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    #[cfg(windows)]
    pub fn take(state: &Path, key: &str) -> io::Result<Option<Lock>> {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARING_VIOLATION: i32 = 32;
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(state.join(format!("lock-{key}")));
        match opened {
            Ok(held) => Ok(Some(Lock { _held: held })),
            Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The most the verdict file of one DIR may take.
const FILE_CAP: usize = 64 << 20;

/// How often the file is written while a run goes on, and how much longer
/// than one write the wait for the next is.
const SAVE_GAP: Duration = Duration::from_secs(5);
const SAVE_SHARE: u32 = 20;

/// The verdicts of one DIR: a line for each kit, reason, ref and remote.
/// Only the entries that DIR has now are kept, so the file stays bounded.
pub struct Cache {
    file: PathBuf,
    head: String,
    /// The verdicts of earlier runs, and whether this one may use them.
    kept: HashMap<String, Kept>,
    /// The checks that the time budget cut in earlier runs, by kit.
    cuts: HashMap<String, Cut>,
    read: bool,
    now: Mutex<Now>,
}

struct Kept {
    /// The entry of DIR that the kit is in.
    entry: OsString,
    of: String,
    verdict: Verdict,
}

/// A check of a run with a time budget that gave no verdict to keep, since
/// the budget cut it or something failed. It orders the next run, and at
/// most it refuses the kit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cut {
    entry: OsString,
    of: String,
    /// The smallest budget of the runs in `times`, in seconds.
    budget: u64,
    /// How many runs gave the check most of their time and then cut it.
    times: u32,
}

impl Cut {
    /// Whether a run with `budget` has no use in trying again. One run is
    /// not enough, since it may have fetched the history of a remote.
    fn is_final(&self, budget: u64) -> bool {
        self.times >= 2 && budget <= self.budget
    }
}

/// What this run has judged.
struct Now {
    made: BTreeMap<String, (String, Verdict)>,
    cuts: BTreeMap<String, Cut>,
    /// The entries whose earlier verdicts are replaced.
    finished: HashSet<OsString>,
    next_save: Instant,
}

impl Cache {
    /// Read `file`, the verdicts on the entries `names` of `dir`. `options`
    /// is a hash of what else the verdicts depend on.
    pub fn load(file: PathBuf, options: &str, dir: &Path, names: &[OsString], read: bool) -> Cache {
        let head = format!("rtrash kits 5 {} {options}", env!("CARGO_PKG_VERSION"));
        let mut text = Vec::new();
        let took = crate::util::open_regular_nofollow(&file)
            .and_then(|f| f.take(FILE_CAP as u64).read_to_end(&mut text));
        let (mut kept, mut cuts) = (HashMap::new(), HashMap::new());
        if took.is_ok() {
            let names: HashSet<&OsString> = names.iter().collect();
            let entry = |path: &str| {
                let entry = entry_of(dir, path)?;
                names.contains(&entry).then_some(entry)
            };
            let (verdicts, cut) = parse(&String::from_utf8_lossy(&text), &head);
            for (path, (of, verdict)) in verdicts {
                if let Some(entry) = entry(&path) {
                    kept.insert(path, Kept { entry, of, verdict });
                }
            }
            for (path, (of, budget, times)) in cut {
                if let Some(entry) = entry(&path) {
                    let one = Cut {
                        entry,
                        of,
                        budget,
                        times,
                    };
                    cuts.insert(path, one);
                }
            }
        }
        Cache {
            file,
            head,
            kept,
            cuts,
            read,
            now: Mutex::new(Now {
                made: BTreeMap::new(),
                cuts: BTreeMap::new(),
                finished: HashSet::new(),
                next_save: Instant::now() + SAVE_GAP,
            }),
        }
    }

    /// When a run with `budget` seconds looks at `entry`: first what no run
    /// has looked at, then what has no verdict yet, then what has one, and
    /// last what is given up. So a kit that is too large for one run holds up
    /// no other, and it gets a whole run once there is nothing new.
    pub fn turn(&self, entry: &OsStr, budget: Option<u64>) -> u8 {
        let mut cuts = self.cuts.values().filter(|c| c.entry == entry).peekable();
        if cuts.peek().is_some() {
            let is_open = |c: &Cut| budget.is_some_and(|b| !c.is_final(b));
            return if cuts.any(is_open) { 1 } else { 3 };
        }
        match self.kept.values().any(|k| k.entry == entry) {
            true => 2,
            false => 0,
        }
    }

    /// Why a run with `budget` seconds refuses the kit at `path`, which rests
    /// on `of`, without a check. When the run refuses the kit in any case, as
    /// `settled` says, one whole budget is enough, whatever has changed since.
    pub fn gave_up(&self, path: &str, of: &str, budget: u64, settled: bool) -> Option<String> {
        let cut = self.cuts.get(path).filter(|_| self.read)?;
        let why = if cut.of == of && cut.is_final(budget) {
            format!("2 runs of {} s or more did not end its check", cut.budget)
        } else if settled && cut.times > 0 && budget <= cut.budget {
            format!("a run of {} s did not end its check", cut.budget)
        } else {
            return None;
        };
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.cuts.insert(path.to_string(), cut.clone());
        Some(why + "; allow more time")
    }

    /// Note that the check of the kit at `path` in `entry` gave no verdict to
    /// keep. `most` says that it had most of the `budget` seconds and was cut.
    pub fn cut(&self, entry: &OsStr, path: String, of: String, budget: u64, most: bool) {
        let before = self.cuts.get(&path).filter(|c| c.of == of);
        let before = before.filter(|c| !most || budget <= c.budget);
        let one = Cut {
            entry: entry.to_owned(),
            of,
            budget: before.filter(|_| !most).map_or(budget, |c| c.budget),
            times: before.map_or(0, |c| c.times) + u32::from(most),
        };
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.cuts.insert(path, one);
    }

    /// The verdict on the kit at `path`, when it rests on `of`, and whether
    /// it is of an earlier run.
    pub fn get(&self, path: &str, of: &str) -> Option<(Verdict, bool)> {
        let now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, verdict)) = now.made.get(path).filter(|(made, _)| made == of) {
            return Some((verdict.clone(), false));
        }
        let kept = self.kept.get(path).filter(|k| self.read && k.of == of)?;
        Some((kept.verdict.clone(), true))
    }

    /// Take in a verdict of this run, and write the file now and then, so
    /// that a run that is killed keeps most of them.
    pub fn note(&self, path: String, of: String, verdict: &Verdict) {
        let pauses = super::pause::file("saved").is_some();
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.cuts.remove(&path);
        now.made.insert(path, (of, verdict.clone()));
        if pauses || Instant::now() >= now.next_save {
            let start = Instant::now();
            // The save at the end of the run tells of an error.
            let _ = self.write(&now);
            now.next_save = Instant::now() + SAVE_GAP.max(start.elapsed() * SAVE_SHARE);
        }
        drop(now);
        super::pause::pause("saved");
    }

    /// Everything in `entry` is judged, so its earlier verdicts can go.
    pub fn finish(&self, entry: &OsStr) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.finished.insert(entry.to_owned());
    }

    /// Replace the file with the verdicts of this run and the earlier ones
    /// on what it did not reach.
    pub fn save(&self) -> io::Result<()> {
        self.write(&self.now.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn write(&self, now: &Now) -> io::Result<()> {
        let made = now.made.iter().map(|(path, (of, v))| (path, of, v));
        let earlier = self.kept.iter();
        let earlier = earlier
            .filter(|(path, k)| !now.made.contains_key(*path) && !now.finished.contains(&k.entry))
            .map(|(path, k)| (path, &k.of, &k.verdict));
        let cuts = self.cuts.iter().filter(|(path, c)| {
            let judged = now.made.contains_key(*path) || now.finished.contains(&c.entry);
            !judged && !now.cuts.contains_key(*path)
        });
        let cuts = now.cuts.iter().chain(cuts).map(|(path, c)| {
            let (budget, times) = (c.budget.to_string(), c.times.to_string());
            row(&["cut", path, &c.of, &budget, &times])
        });
        let mut text = format!("{}\n", self.head);
        let verdicts = made.chain(earlier).map(|(path, of, v)| record(path, of, v));
        for record in cuts.chain(verdicts) {
            if text.len() + record.len() < FILE_CAP {
                text.push_str(&record);
            }
        }
        crate::file_replace::write_own(&self.file, text.as_bytes())
    }
}

/// The entry of `dir` that `path` is in.
fn entry_of(dir: &Path, path: &str) -> Option<OsString> {
    let path = crate::util::arg_path(path);
    Some(path.strip_prefix(dir).ok()?.iter().next()?.to_owned())
}

fn row(fields: &[&str]) -> String {
    let fields: Vec<String> = fields.iter().map(|f| hide(f)).collect();
    fields.join("\t") + "\n"
}

fn record(path: &str, fingerprint: &str, v: &Verdict) -> String {
    let mut out = String::new();
    let mut line = |fields: &[&str]| out.push_str(&row(fields));
    line(&["kit", path, fingerprint]);
    for r in &v.reasons {
        line(&["reason", &r.code, &r.detail]);
    }
    if v.stops_git {
        line(&["stops-git"]);
    }
    for e in &v.evidence {
        let kind = if e.found.exact { "exact" } else { "tree" };
        let (branch, commit) = (&e.found.branch, &e.found.commit);
        line(&[
            "ref", &e.repo, &e.name, &e.local, &e.remote, kind, branch, commit,
        ]);
    }
    for u in &v.uses {
        let mut fields = vec!["remote", &u.key, &u.shown, u.all.as_deref().unwrap_or("")];
        for (branch, oid) in &u.targets {
            fields.extend([branch.as_str(), oid.as_str()]);
        }
        line(&fields);
    }
    line(&["end"]);
    out
}

/// What each verdict rests on, and the verdict, by the path of the kit.
type Verdicts = HashMap<String, (String, Verdict)>;

/// The `of`, `budget` and `times` of each [`Cut`], by the path of the kit.
type Cuts = HashMap<String, (String, u64, u32)>;

/// Read the lines of [`Cache::write`] under the line `head`. A kit whose
/// lines do not end is dropped.
fn parse(text: &str, head: &str) -> (Verdicts, Cuts) {
    let (mut kept, mut cuts) = (HashMap::new(), HashMap::new());
    let mut lines = text.lines();
    if lines.next() != Some(head) {
        return (kept, cuts);
    }
    let mut now: Option<(String, String, Verdict)> = None;
    for line in lines {
        let fields: Vec<String> = line.split('\t').map(show).collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        match (&fields[..], &mut now) {
            (["kit", path, of], _) => {
                now = Some((path.to_string(), of.to_string(), Verdict::default()));
            }
            (["reason", code, detail], Some((_, _, v))) => {
                v.push(Reason::new(code, *detail));
            }
            (["stops-git"], Some((_, _, v))) => v.stops_git = true,
            (["ref", repo, name, local, remote, kind, branch, commit], Some((_, _, v))) => {
                v.evidence.push(Evidence {
                    repo: repo.to_string(),
                    name: name.to_string(),
                    local: local.to_string(),
                    remote: remote.to_string(),
                    found: Match {
                        exact: *kind == "exact",
                        branch: branch.to_string(),
                        commit: commit.to_string(),
                    },
                });
            }
            (["remote", key, shown, all, targets @ ..], Some((_, _, v)))
                if targets.len() % 2 == 0 =>
            {
                v.uses.push(Use {
                    key: key.to_string(),
                    shown: shown.to_string(),
                    targets: targets
                        .chunks(2)
                        .map(|t| (t[0].to_string(), t[1].to_string()))
                        .collect(),
                    all: Some(all.to_string()).filter(|a| !a.is_empty()),
                });
            }
            (["cut", path, of, budget, times], None) => {
                if let (Ok(budget), Ok(times)) = (budget.parse(), times.parse()) {
                    cuts.insert(path.to_string(), (of.to_string(), budget, times));
                }
            }
            (["end"], Some(_)) => {
                if let Some((path, of, v)) = now.take() {
                    kept.insert(path, (of, v));
                }
            }
            _ => now = None,
        }
    }
    (kept, cuts)
}

fn hide(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for c in field.chars() {
        match c {
            '%' | '\t' | '\n' | '\r' => out.push_str(&format!("%{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn show(field: &str) -> String {
    String::from_utf8_lossy(&crate::util::url_decode(field)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_reads_back_as_written() {
        let verdict = Verdict {
            reasons: vec![Reason::new("other-file", "a\tb\n%09%250a")],
            stops_git: true,
            evidence: vec![Evidence {
                repo: ".".to_string(),
                name: "refs/heads/x".to_string(),
                local: "a".repeat(40),
                remote: "https://h/a".to_string(),
                found: Match {
                    exact: false,
                    branch: "main".to_string(),
                    commit: "b".repeat(40),
                },
            }],
            uses: vec![Use {
                key: "k".to_string(),
                shown: "https://h/a".to_string(),
                targets: vec![("main".to_string(), "b".repeat(40))],
                all: None,
            }],
            passing: false,
        };
        let cut = row(&["cut", "/d/k\t2", "g", "90", "1"]);
        let text = format!("head\n{cut}{}", record("/d/k 1", "f", &verdict));
        let (kept, cuts) = parse(&text, "head");
        assert_eq!(kept["/d/k 1"], ("f".to_string(), verdict));
        assert_eq!(cuts["/d/k\t2"], ("g".to_string(), 90, 1));
        assert!(parse(&text, "other").0.is_empty());
        let short = text.strip_suffix("end\n").unwrap();
        assert!(parse(short, "head").0.is_empty());
    }

    /// Each round is a run: it reads the file, and saves it at its end.
    #[test]
    fn a_kit_that_two_whole_budgets_did_not_judge_is_given_up() {
        let dir = std::env::temp_dir().join(format!("rtrash-kits-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let names = ["big", "new"].map(OsString::from);
        let load = || Cache::load(dir.join("verdicts"), "", Path::new("/d"), &names, true);
        let big = OsStr::new("big");
        let path = "/d/big".to_string();
        let run = |of: &str, budget: u64, most: bool| {
            let cache = load();
            cache.cut(big, path.clone(), of.to_string(), budget, most);
            cache.save().unwrap();
        };
        assert_eq!(load().turn(big, Some(9)), 0);
        run("f", 9, true);
        run("f", 9, false);
        let cache = load();
        assert_eq!(cache.turn(big, Some(9)), 1);
        assert_eq!(cache.turn(OsStr::new("new"), Some(9)), 0);
        let gives_up =
            |c: &Cache, of: &str, budget: u64| c.gave_up(&path, of, budget, false).is_some();
        assert!(!gives_up(&cache, "f", 9));
        // A kit that is refused in any case is not checked again.
        assert!(cache.gave_up(&path, "g", 9, true).is_some());
        assert!(cache.gave_up(&path, "g", 10, true).is_none());
        run("f", 9, true);
        let cache = load();
        assert_eq!(cache.turn(big, Some(9)), 3);
        assert!(gives_up(&cache, "f", 9) && gives_up(&cache, "f", 5));
        // A longer budget or another content is a new try.
        assert!(!gives_up(&cache, "f", 10) && !gives_up(&cache, "g", 9));
        assert_eq!(cache.turn(big, Some(10)), 1);
        // The note stays while it refuses the kit, and a verdict ends it.
        assert!(gives_up(&cache, "f", 9));
        cache.finish(big);
        cache.save().unwrap();
        assert!(gives_up(&load(), "f", 9));
        run("f", 10, true);
        assert!(!gives_up(&load(), "f", 9));
        let cache = load();
        cache.note(path.clone(), "f".to_string(), &Verdict::default());
        cache.finish(big);
        cache.save().unwrap();
        assert_eq!(load().turn(big, Some(9)), 2);
        assert!(load().cuts.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
