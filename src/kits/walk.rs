//! The walk below DIR. It takes an lstat of each entry, follows no link,
//! enters no other mount and never looks into the agent stores.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Trees that no run may look into, compared as text before any stat.
pub struct Stores(Vec<PathBuf>);

/// Why a link or a pointer file was not followed to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    Stores,
    Io(String),
}

impl Stores {
    pub fn new() -> Stores {
        let mut roots = vec![PathBuf::from("/cursor/stores")];
        if cfg!(debug_assertions) {
            roots.extend(std::env::var_os("RTRASH_TEST_STORES").map(PathBuf::from));
        }
        Stores(roots)
    }

    pub fn covers(&self, path: &Path) -> bool {
        self.0.iter().any(|r| path.starts_with(r))
    }

    /// `raw` read from `base`, with every link on the way resolved one
    /// component at a time. A component inside a store ends the search
    /// before its stat. The part that does not exist is kept as written.
    pub fn resolve(&self, base: &Path, raw: &Path) -> Result<PathBuf, Blocked> {
        let mut todo = parts(&base.join(raw));
        let mut at = PathBuf::new();
        let mut links = 0;
        let mut missing = false;
        while let Some(part) = todo.pop_front() {
            match Path::new(&part).components().next() {
                Some(Component::ParentDir) => {
                    at.pop();
                    continue;
                }
                Some(Component::Normal(_)) => at.push(&part),
                _ => {
                    at.push(&part);
                    continue;
                }
            }
            if self.covers(&at) {
                return Err(Blocked::Stores);
            }
            if missing {
                continue;
            }
            let meta = match fs::symlink_metadata(&at) {
                Ok(m) => m,
                Err(e) if crate::util::is_missing(&e) => {
                    missing = true;
                    continue;
                }
                Err(e) => return Err(Blocked::Io(format!("{}: {e}", at.display()))),
            };
            if !meta.file_type().is_symlink() {
                continue;
            }
            links += 1;
            if links > 40 {
                return Err(Blocked::Io(format!("{}: too many links", at.display())));
            }
            let target =
                fs::read_link(&at).map_err(|e| Blocked::Io(format!("{}: {e}", at.display())))?;
            at.pop();
            let mut next = parts(&target);
            next.append(&mut todo);
            todo = next;
        }
        Ok(crate::util::plain_path(&at))
    }
}

fn parts(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_owned())
        .collect()
}

/// `path` made absolute and without `.` and `..`, read as text alone.
pub fn lexical(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Dir,
    File,
    Link,
    /// A socket, a pipe or a device.
    Special,
    /// A directory on another file system or under another mount.
    Mount,
    /// A trash directory.
    Trash,
    /// A directory of the agent stores.
    Store,
}

#[derive(Debug, Clone, Copy, Default, Hash)]
struct Stat {
    len: u64,
    dev: u64,
    ino: u64,
    links: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
    /// An edit may leave `ctime` as it is.
    is_guess: bool,
}

impl Stat {
    #[cfg(unix)]
    fn of(m: &fs::Metadata) -> Stat {
        use std::os::unix::fs::MetadataExt;
        Stat {
            len: m.len(),
            dev: m.dev(),
            ino: m.ino(),
            links: m.nlink(),
            mode: m.mode(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
            is_guess: false,
        }
    }

    #[cfg(windows)]
    fn of(m: &fs::Metadata) -> Stat {
        use std::os::windows::fs::MetadataExt;
        const TICKS: u64 = 10_000_000;
        const UNIX_EPOCH: i64 = 11_644_473_600;
        let at = |t: u64| ((t / TICKS) as i64 - UNIX_EPOCH, (t % TICKS) as i64 * 100);
        Stat {
            len: m.len(),
            mode: m.file_attributes(),
            mtime: at(m.last_write_time()),
            ctime: at(m.creation_time().max(m.last_write_time())),
            is_guess: true,
            ..Stat::default()
        }
    }

    /// With `raw`, the change time that Windows gives, as the ctime.
    #[cfg(any(windows, test))]
    fn changed_at(mut self, raw: Option<i64>) -> Stat {
        let at = super::change::since_epoch(raw);
        self.is_guess = at.is_none();
        self.ctime = at.unwrap_or(self.ctime);
        self
    }
}

pub struct Node {
    pub name: OsString,
    pub parent: usize,
    /// One past the last node below this one.
    pub end: usize,
    pub kind: Kind,
    stat: Stat,
    disk: u64,
    /// A hash of the content, for the files that hold refs and pointers.
    content: u64,
    /// A file in the object store of a git directory. Clones on one file
    /// system share these by hard link, so a sibling that goes changes the
    /// ctime. Git writes each under a new name, which changes the directory.
    object: bool,
}

/// What a fingerprint covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Print {
    Whole,
    /// All but the name and the times of the top, which a rename changes.
    Moved,
}

/// What the walk must not enter.
pub struct Fence {
    dev: u64,
    /// Whether an edit moves the ctime of a file.
    keeps_ctime: bool,
    mounts: HashSet<PathBuf>,
    trash: Vec<PathBuf>,
    pub stores: Stores,
}

impl Fence {
    /// The bounds of a walk on the file system of `dir`.
    pub fn new(
        dir: &Path,
        mounts: HashSet<PathBuf>,
        trash: Vec<PathBuf>,
        stores: Stores,
    ) -> io::Result<Fence> {
        let dev = Stat::of(&fs::symlink_metadata(dir)?).dev;
        Ok(Fence {
            dev,
            keeps_ctime: super::change::is_kept_in(dir),
            mounts,
            trash,
            stores,
        })
    }

    /// The bounds of a walk below `files`, the payloads of a trash.
    #[cfg(unix)]
    pub fn inside_trash(&self, files: &Path) -> io::Result<Fence> {
        let stores = Stores(self.stores.0.clone());
        Fence::new(files, self.mounts.clone(), Vec::new(), stores)
    }

    fn kind(&self, path: &Path, name: &OsStr, stat: &Stat) -> Kind {
        let text = name.to_string_lossy();
        if text == ".Trash" || text == ".Trashes" || text.starts_with(".Trash-") {
            return Kind::Trash;
        }
        if self.trash.iter().any(|t| t == path) {
            return Kind::Trash;
        }
        if stat.dev != self.dev || self.mounts.contains(path) {
            return Kind::Mount;
        }
        Kind::Dir
    }
}

/// One entry of DIR and everything below it, parents first. The nodes
/// below a node follow it without a gap.
pub struct Tree {
    /// The directory that holds node 0.
    pub base: PathBuf,
    pub nodes: Vec<Node>,
    /// Entries that could not be read.
    pub errors: Vec<(usize, String)>,
    /// The text of configs, `.git` files and other pointer files.
    pub texts: HashMap<usize, Vec<u8>>,
}

struct Frame {
    at: usize,
    path: PathBuf,
    names: std::vec::IntoIter<OsString>,
}

/// The most a config or a pointer file may hold.
const TEXT_CAP: u64 = 4 << 20;

impl Tree {
    pub fn walk(base: &Path, name: &OsStr, fence: &Fence) -> Tree {
        let mut tree = Tree {
            base: base.to_path_buf(),
            nodes: Vec::new(),
            errors: Vec::new(),
            texts: HashMap::new(),
        };
        let mut stack = Vec::new();
        stack.extend(tree.add(0, base.join(name), name.to_owned(), fence));
        while let Some(frame) = stack.last_mut() {
            let Some(name) = frame.names.next() else {
                let end = tree.nodes.len();
                tree.nodes[frame.at].end = end;
                stack.pop();
                continue;
            };
            let (at, path) = (frame.at, frame.path.join(&name));
            stack.extend(tree.add(at, path, name, fence));
        }
        tree.read_texts();
        tree
    }

    fn add(
        &mut self,
        parent: usize,
        path: PathBuf,
        name: OsString,
        fence: &Fence,
    ) -> Option<Frame> {
        let at = self.nodes.len();
        let mut node = Node {
            name,
            parent,
            end: at + 1,
            kind: Kind::Store,
            stat: Stat::default(),
            disk: 0,
            content: 0,
            object: false,
        };
        if fence.stores.covers(&path) {
            self.nodes.push(node);
            return None;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                node.kind = Kind::Special;
                self.nodes.push(node);
                self.errors.push((at, e.to_string()));
                return None;
            }
        };
        node.stat = Stat::of(&meta);
        #[cfg(windows)]
        {
            node.stat = node.stat.changed_at(super::change::time(&path));
        }
        node.stat.is_guess |= !fence.keeps_ctime;
        node.disk = crate::du_fs::disk_bytes(&path, &meta);
        let kind = meta.file_type();
        node.kind = if kind.is_symlink() {
            Kind::Link
        } else if kind.is_dir() {
            fence.kind(&path, &node.name, &node.stat)
        } else if kind.is_file() {
            Kind::File
        } else {
            Kind::Special
        };
        let enter = node.kind == Kind::Dir;
        self.nodes.push(node);
        if !enter {
            return None;
        }
        let listed = fs::read_dir(&path).and_then(|d| {
            d.map(|e| e.map(|e| e.file_name()))
                .collect::<io::Result<Vec<_>>>()
        });
        match listed {
            Ok(mut names) => {
                names.sort_unstable();
                Some(Frame {
                    at,
                    path,
                    names: names.into_iter(),
                })
            }
            Err(e) => {
                self.errors.push((at, e.to_string()));
                None
            }
        }
    }

    pub fn path(&self, at: usize) -> PathBuf {
        let mut names = vec![&self.nodes[at].name];
        let mut at = at;
        while at != 0 {
            at = self.nodes[at].parent;
            names.push(&self.nodes[at].name);
        }
        let mut path = self.base.clone();
        path.extend(names.iter().rev());
        path
    }

    /// The path of `at` below `top`, for messages.
    pub fn rel(&self, top: usize, at: usize) -> String {
        let path = self.path(at);
        let rel = path.strip_prefix(self.path(top)).unwrap_or(&path);
        if rel.as_os_str().is_empty() {
            return ".".to_string();
        }
        crate::util::str_from_os_ref(rel.as_os_str())
    }

    pub fn children(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        let mut next = at + 1;
        let end = self.nodes[at].end;
        std::iter::from_fn(move || {
            let here = next;
            (here < end).then(|| {
                next = self.nodes[here].end;
                here
            })
        })
    }

    pub fn child(&self, at: usize, name: &str) -> Option<usize> {
        self.children(at).find(|&c| self.nodes[c].name == name)
    }

    /// The node of `path`, when the walk saw it.
    pub fn find(&self, path: &Path) -> Option<usize> {
        let rel = path.strip_prefix(&self.base).ok()?;
        let mut names = rel.components().map(|c| c.as_os_str());
        if names.next()? != self.nodes[0].name {
            return None;
        }
        let mut at = 0;
        for name in names {
            at = self.children(at).find(|&c| self.nodes[c].name == name)?;
        }
        Some(at)
    }

    pub fn holds(&self, top: usize, at: usize) -> bool {
        (top..self.nodes[top].end).contains(&at)
    }

    pub fn is(&self, at: usize, kind: Kind) -> bool {
        self.nodes[at].kind == kind
    }

    pub fn len(&self, at: usize) -> u64 {
        self.nodes[at].stat.len
    }

    /// Whether `at` holds a repository's own files, as a `.git` directory
    /// and a bare repository do.
    pub fn is_git_dir(&self, at: usize) -> bool {
        self.is(at, Kind::Dir)
            && self.child(at, "HEAD").is_some()
            && self.child(at, "objects").is_some()
            && self.child(at, "refs").is_some()
    }

    /// Disk use below `at`. A file with 2 names in it counts once.
    pub fn bytes(&self, at: usize) -> u64 {
        let mut seen = HashSet::new();
        self.nodes[at..self.nodes[at].end]
            .iter()
            .filter(|n| {
                n.kind == Kind::Dir || n.stat.links < 2 || seen.insert((n.stat.dev, n.stat.ino))
            })
            .fold(0, |sum, n| sum.saturating_add(n.disk))
    }

    /// The first entry at or below `at` whose ctime says nothing of an edit.
    pub fn guess(&self, at: usize) -> Option<usize> {
        (at..self.nodes[at].end).find(|&n| self.nodes[n].stat.is_guess)
    }

    /// Whether the file `at` is of the first second of 1970, as an index
    /// tells it, which has 32 bits for the seconds.
    pub fn is_undated(&self, at: usize) -> bool {
        self.is(at, Kind::File) && self.nodes[at].stat.mtime.0 as u32 == 0
    }

    /// The newest mtime or ctime below `at`, in seconds since the epoch,
    /// but for the directories in `skip`. A git object counts with its mtime
    /// alone.
    pub fn newest(&self, at: usize, skip: &HashSet<PathBuf>) -> i64 {
        (at..self.nodes[at].end)
            .filter(|&n| skip.is_empty() || !self.is(n, Kind::Dir) || !skip.contains(&self.path(n)))
            .map(|n| &self.nodes[n])
            .map(|n| match n.object {
                true => n.stat.mtime.0,
                false => n.stat.mtime.0.max(n.stat.ctime.0),
            })
            .max()
            .unwrap_or(0)
    }

    /// 128 bits over the names, sizes, inodes, modes and times below `at`
    /// and the content of the files that hold refs.
    pub fn fingerprint(&self, at: usize, what: Print) -> String {
        let mut a = std::hash::DefaultHasher::new();
        let mut b = std::hash::DefaultHasher::new();
        b.write_u8(1);
        for (n, node) in self.nodes[at..self.nodes[at].end].iter().enumerate() {
            let mut stat = node.stat;
            if n == 0 && what == Print::Moved {
                stat.ctime = (0, 0);
                stat.mtime = (0, 0);
            } else {
                node.name.hash(&mut a);
                node.name.hash(&mut b);
            }
            if node.object {
                stat.ctime = (0, 0);
                stat.links = 0;
            }
            let rest = (node.kind, stat, node.content, node.end - at);
            rest.hash(&mut a);
            rest.hash(&mut b);
        }
        format!("{:016x}{:016x}", a.finish(), b.finish())
    }

    fn read_texts(&mut self) {
        let mut git_dirs = Vec::new();
        for at in 0..self.nodes.len() {
            if self.is_git_dir(at) {
                git_dirs.push(at);
                if let Some(objects) = self.child(at, "objects") {
                    for n in objects..self.nodes[objects].end {
                        self.nodes[n].object = self.nodes[n].kind == Kind::File;
                    }
                }
            } else if self.nodes[at].name == ".git" && self.is(at, Kind::File) {
                self.read_text(at, true);
            }
        }
        for top in git_dirs {
            for part in self.children(top).collect::<Vec<_>>() {
                let first = self.nodes[part].name.to_string_lossy().into_owned();
                if first == "objects" {
                    let info = self.child(part, "info");
                    if let Some(at) = info.and_then(|i| self.child(i, "alternates")) {
                        self.read_text(at, true);
                    }
                    continue;
                }
                for at in part..self.nodes[part].end {
                    if !self.is(at, Kind::File) {
                        continue;
                    }
                    let name = self.nodes[at].name.to_string_lossy();
                    let pointer = matches!(
                        &*name,
                        "config" | "config.worktree" | "commondir" | "gitdir" | "alternates"
                    );
                    let refs = matches!(&*first, "refs" | "reftable")
                        || (first == "logs" && name == "stash")
                        || name == "packed-refs"
                        || name.ends_with("HEAD");
                    if pointer || refs {
                        self.read_text(at, pointer);
                    }
                }
            }
        }
    }

    fn read_text(&mut self, at: usize, keep: bool) {
        let read = crate::util::open_regular_nofollow(&self.path(at)).and_then(|f| {
            let mut text = Vec::new();
            let cap = if keep { TEXT_CAP } else { u64::MAX };
            f.take(cap).read_to_end(&mut text)?;
            Ok(text)
        });
        match read {
            Ok(text) => {
                let mut h = std::hash::DefaultHasher::new();
                text.hash(&mut h);
                self.nodes[at].content = h.finish();
                if keep {
                    self.texts.insert(at, text);
                }
            }
            Err(e) => self.errors.push((at, e.to_string())),
        }
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn walk(base: &Path, name: &str) -> Tree {
        let fence = Fence {
            dev: Stat::of(&fs::symlink_metadata(base).unwrap()).dev,
            keeps_ctime: true,
            mounts: HashSet::new(),
            trash: Vec::new(),
            stores: Stores(Vec::new()),
        };
        Tree::walk(base, OsStr::new(name), &fence)
    }

    #[test]
    fn the_ctime_is_the_change_time_or_a_guess() {
        let old = Stat {
            ctime: (5, 0),
            ..Stat::default()
        };
        let known = old.changed_at(Some(116_444_736_000_000_000 + 90_000_000));
        assert_eq!((known.ctime, known.is_guess), ((9, 0), false));
        for raw in [None, Some(0)] {
            let guess = old.changed_at(raw);
            assert_eq!((guess.ctime, guess.is_guess), ((5, 0), true));
        }
    }

    /// The first walk is of the whole entry and the last check of a kit is of
    /// the kit alone.
    #[test]
    fn a_fingerprint_shows_an_edit_that_puts_the_write_time_back() {
        let dir = std::env::temp_dir().join(format!("rtrash-kits-time-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let kit = dir.join("entry").join("kit");
        fs::create_dir_all(kit.join("sub")).unwrap();
        let file = kit.join("sub").join("a.txt");
        fs::write(&file, "one\n").unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        let date = |path: &Path, to| {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(to).unwrap();
        };
        date(&file, hour_ago);
        let written = fs::metadata(&file).unwrap().modified().unwrap();

        let entry = walk(&dir, "entry");
        let at = entry.find(&kit).unwrap();
        assert_eq!(entry.guess(0), None);
        let alone = || walk(&dir.join("entry"), "kit");
        let before = entry.fingerprint(at, Print::Whole);
        // Another process may have the file open for itself.
        let mut open = fs::File::options();
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut open, 0);
        let held = open.read(true).open(&file).unwrap();
        let again = alone();
        assert_eq!(again.guess(0), None);
        assert_eq!(again.fingerprint(0, Print::Whole), before);
        drop(held);

        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&file, "two\n").unwrap();
        date(&file, written);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), written);
        let after = alone();
        assert_ne!(after.fingerprint(0, Print::Whole), before);
        assert!(after.newest(0, &HashSet::new()) >= start.as_secs() as i64);

        assert!(!after.is_undated(after.find(&file).unwrap()));
        date(&file, UNIX_EPOCH);
        let undated = alone();
        assert!(undated.is_undated(undated.find(&file).unwrap()));
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rtrash-kits-walk-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn fence(dir: &Path) -> Fence {
        Fence {
            dev: Stat::of(&fs::symlink_metadata(dir).unwrap()).dev,
            keeps_ctime: true,
            mounts: HashSet::new(),
            trash: Vec::new(),
            stores: Stores(vec![dir.join("store")]),
        }
    }

    #[test]
    fn resolve_stops_before_a_store() {
        let dir = scratch("resolve");
        let stores = Stores(vec![dir.join("store")]);
        std::os::unix::fs::symlink("store/x", dir.join("link")).unwrap();
        std::os::unix::fs::symlink("link", dir.join("again")).unwrap();
        fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink("real", dir.join("fine")).unwrap();
        let at = |raw: &str| stores.resolve(&dir, Path::new(raw));
        assert_eq!(at("again"), Err(Blocked::Stores));
        assert_eq!(at("real/../store"), Err(Blocked::Stores));
        assert_eq!(at("fine/x"), Ok(dir.join("real/x")));
        std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
        assert!(matches!(at("loop"), Err(Blocked::Io(_))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_walk_keeps_subtrees_together_and_enters_no_link() {
        let dir = scratch("walk");
        fs::create_dir_all(dir.join("k/a/b")).unwrap();
        fs::write(dir.join("k/a/b/f"), "1").unwrap();
        fs::write(dir.join("k/z"), "2").unwrap();
        std::os::unix::fs::symlink("a", dir.join("k/l")).unwrap();
        let tree = Tree::walk(&dir, OsStr::new("k"), &fence(&dir));
        let names: Vec<String> = (0..tree.nodes.len()).map(|n| tree.rel(0, n)).collect();
        assert_eq!(names, [".", "a", "a/b", "a/b/f", "l", "z"]);
        assert_eq!(tree.children(0).collect::<Vec<_>>(), [1, 4, 5]);
        assert_eq!(tree.find(&dir.join("k/a/b")), Some(2));
        assert_eq!(tree.find(&dir.join("other")), None);
        let whole = tree.fingerprint(0, Print::Whole);
        let moved = tree.fingerprint(0, Print::Moved);
        fs::rename(dir.join("k"), dir.join("m")).unwrap();
        let after = Tree::walk(&dir, OsStr::new("m"), &fence(&dir));
        assert_ne!(after.fingerprint(0, Print::Whole), whole);
        assert_eq!(after.fingerprint(0, Print::Moved), moved);
        fs::write(dir.join("m/z"), "33").unwrap();
        let edited = Tree::walk(&dir, OsStr::new("m"), &fence(&dir));
        assert_ne!(edited.fingerprint(0, Print::Moved), moved);
        fs::remove_dir_all(&dir).unwrap();
    }
}
