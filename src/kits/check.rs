//! The verdict on one kit: what a run can cache. Holders, age and keep
//! lists are not looked at here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::git::{self, Change, Files, Peeled, Repo};
use super::mbox::{self, Patch};
use super::remote::{BadUrl, Match, Remote, Remotes, Scratch, Url};
use super::walk::{Blocked, Kind, Stores, Tree};

/// Why a kit is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub code: String,
    pub detail: String,
}

impl Reason {
    pub fn new(code: &str, detail: impl Into<String>) -> Reason {
        Reason {
            code: code.to_string(),
            detail: detail.into(),
        }
    }

    /// Whether git must not run in a kit with this reason: its files lead
    /// git to a place that is not read, or nobody looked where they lead.
    fn stops_git(&self) -> bool {
        ["stores-link", "unreadable", "config-include", "time-budget"].contains(&&*self.code)
    }
}

/// One checked ref or bundle head that a remote has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    /// The repository or bundle, as a path below the kit.
    pub repo: String,
    pub name: String,
    pub local: String,
    pub remote: String,
    pub found: Match,
}

/// A remote the verdict rests on, and the heads it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub key: String,
    pub shown: String,
    pub targets: Vec<(String, String)>,
    /// A digest of every branch and tag, when more than the target
    /// branches was looked at.
    pub all: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    /// What the report lists. A long list is cut, so nothing but whether it
    /// is empty may be decided from it.
    pub reasons: Vec<Reason>,
    /// Whether any reason, also one that the list leaves out, keeps git from
    /// running in the kit.
    pub stops_git: bool,
    pub evidence: Vec<Evidence>,
    pub uses: Vec<Use>,
    /// A failure that may be over by the next run, so nothing to cache.
    pub passing: bool,
}

impl Verdict {
    pub fn push(&mut self, reason: Reason) {
        self.stops_git |= reason.stops_git();
        self.reasons.push(reason);
    }
}

/// What the options say about remotes and files.
pub struct Rules {
    /// The URLs of each path of `--remote-map`.
    pub map: BTreeMap<PathBuf, Vec<String>>,
    pub remotes: Vec<String>,
    pub sidecars: Vec<String>,
}

impl Rules {
    /// The longest path in the map at or above `path`, and its URLs.
    fn mapped(&self, path: &Path) -> Option<(&PathBuf, &Vec<String>)> {
        path.ancestors().find_map(|p| self.map.get_key_value(p))
    }

    /// The part of the map that speaks for the kit at `path` and what is in
    /// it.
    pub fn mapped_in(&self, path: &Path) -> BTreeMap<&PathBuf, &Vec<String>> {
        let below = self.map.range(path.to_path_buf()..);
        let below = below.take_while(|(p, _)| p.starts_with(path));
        self.mapped(path).into_iter().chain(below).collect()
    }
}

pub struct Checker<'a> {
    pub bin: &'a Path,
    pub stores: &'a Stores,
    pub remotes: &'a Remotes,
    pub rules: &'a Rules,
    /// When the time budget ends.
    pub deadline: Option<Instant>,
}

/// How long it may take to read the files of a kit.
const HASH: Duration = Duration::from_secs(900);

/// The most reasons one kit lists.
const REASON_CAP: usize = 40;

/// The largest sidecar file, patch file and pack that is read whole.
const SIDECAR_CAP: u64 = 1 << 20;
const PATCH_CAP: u64 = 64 << 20;
const PACK_CAP: u64 = 256 << 20;

/// Names git itself keeps at the top of a git directory.
const GIT_NAMES: &[&str] = &[
    "HEAD",
    "ORIG_HEAD",
    "FETCH_HEAD",
    "COMMIT_EDITMSG",
    "MERGE_MSG",
    "SQUASH_MSG",
    "TAG_EDITMSG",
    "NOTES_EDITMSG",
    "MERGE_MODE",
    "MERGE_RR",
    "AUTO_MERGE",
    "config",
    "config.worktree",
    "description",
    "index",
    "packed-refs",
    "shallow",
    "commondir",
    "gitdir",
    "locked",
    "gc.log",
    "gc.pid",
    "git-daemon-export-ok",
    "hooks",
    "info",
    "logs",
    "objects",
    "refs",
    "reftable",
    "branches",
    "modules",
    "worktrees",
    "rr-cache",
    "filter-repo",
];

const STASH: &str = "refs/stash";

/// What git leaves while a merge, a rebase or the like is not done.
const UNFINISHED: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

/// A repository of the kit and the commits in it that a remote has.
struct Opened {
    repo: Repo,
    confirmed: Vec<String>,
}

/// A ref, a HEAD or a stash entry to confirm.
struct Item {
    name: String,
    ask: String,
    /// Any live branch or tag will do, as for `refs/remotes` and tags.
    any: bool,
}

/// The files of a kit that no repository of it holds, and which of them have
/// the content of a file in a confirmed commit.
struct Loose {
    files: Vec<(usize, String)>,
    /// Their blob ids by the width of an id, so each file is read once.
    ids: HashMap<usize, Vec<String>>,
    /// The commits that were compared.
    seen: HashSet<String>,
    known: HashSet<usize>,
}

impl Loose {
    fn is_done(&self) -> bool {
        self.known.len() == self.files.len()
    }

    /// Compare with `there`, the files of `commit`. The first call for a
    /// width hashes the loose files in `repo`, for at most `limit`.
    fn compare(
        &mut self,
        commit: &str,
        there: &Files,
        repo: &Repo,
        limit: Duration,
    ) -> Result<(), String> {
        let width = commit.len();
        if !self.ids.contains_key(&width) {
            let paths: String = self.files.iter().map(|(_, p)| format!("{p}\n")).collect();
            let mut c = repo.command();
            c.args(["hash-object", "--no-filters", "--stdin-paths"]);
            let out = git::run(c, git::Input::Text(paths), limit)?;
            let out = git::done(out, "hash-object")?.text();
            let ids: Vec<String> = out.lines().map(str::to_string).collect();
            if ids.len() != self.files.len() {
                return Err("git hash-object gave a short answer".to_string());
            }
            self.ids.insert(width, ids);
        }
        let blobs: HashSet<&String> = there.values().collect();
        for ((at, _), id) in self.files.iter().zip(&self.ids[&width]) {
            if blobs.contains(id) {
                self.known.insert(*at);
            }
        }
        self.seen.insert(commit.to_string());
        Ok(())
    }
}

struct Run<'a> {
    c: &'a Checker<'a>,
    tree: &'a Tree,
    top: usize,
    v: Verdict,
    left_out: usize,
    used: BTreeMap<Url, (Arc<Remote>, bool)>,
    opened: Vec<Opened>,
    /// Where each `.git` file points.
    git_files: Vec<(usize, PathBuf)>,
    /// Where the bundles are unpacked.
    scratch: &'a Scratch,
    /// The run ended before this check did, so there is no verdict.
    cut: bool,
}

impl Checker<'_> {
    /// Whether the run is over: no check starts or goes on.
    pub fn ends(&self) -> bool {
        super::stopped() || self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// How long a git that reads the files of a kit may take.
    fn reading(&self) -> Duration {
        let left = |d: Instant| d.saturating_duration_since(Instant::now());
        self.deadline.map_or(HASH, |d| left(d).min(HASH))
    }

    /// The verdict on the kit at `top`, or `None` when the run ended first.
    pub fn check(&self, tree: &Tree, top: usize) -> Option<Verdict> {
        if self.ends() {
            return None;
        }
        let scratch = self.remotes.scratch();
        let verdict = self.check_in(&scratch, tree, top);
        self.remotes.reuse(scratch);
        verdict
    }

    fn check_in(&self, scratch: &Scratch, tree: &Tree, top: usize) -> Option<Verdict> {
        let mut run = Run {
            c: self,
            tree,
            top,
            v: Verdict::default(),
            left_out: 0,
            used: BTreeMap::new(),
            opened: Vec::new(),
            git_files: Vec::new(),
            scratch,
            cut: false,
        };
        run.structure();
        // Git opens what the pointers name, so none runs while one names a
        // store or could not be read.
        if !run.v.stops_git {
            run.contents();
        }
        (!run.cut).then(|| run.finish())
    }

    /// Whether the remotes that `v` rests on answer in this run with the
    /// heads they had then.
    pub fn still_holds(&self, tree: &Tree, top: usize, v: &Verdict) -> bool {
        let mut urls: Vec<Url> = Vec::new();
        let given = self.rules.mapped_in(&tree.path(top));
        urls.extend(
            given
                .into_values()
                .flatten()
                .chain(&self.rules.remotes)
                .filter_map(|u| Url::parse(u).ok()),
        );
        let configs = tree.texts.iter().filter(|(&at, _)| {
            let name = &tree.nodes[at].name;
            tree.holds(top, at) && (name == "config" || name == "config.worktree")
        });
        for (_, text) in configs {
            let text = crate::util::str_from_bytes(text.clone());
            let values = text.lines().filter_map(|l| {
                let (key, value) = l.split_once('=')?;
                key.trim().eq_ignore_ascii_case("url").then_some(value)
            });
            urls.extend(values.filter_map(|u| Url::parse(u.trim().trim_matches('"')).ok()));
        }
        v.uses.iter().all(|used| {
            let Some(url) = urls.iter().find(|u| u.key() == used.key) else {
                return false;
            };
            let remote = self.remotes.get(url);
            remote.heads.as_ref().is_ok_and(|h| {
                h.targets == used.targets && used.all.as_ref().is_none_or(|d| *d == h.digest())
            })
        })
    }

    /// Whether the repository of the work tree `work` tracks `at` or a file
    /// below it.
    pub fn tracks(&self, tree: &Tree, work: usize, at: usize) -> Result<bool, String> {
        let root = tree.path(work);
        let repo = Repo::open(self.bin, &root.join(".git"))?;
        let what = format!(":(literal){}", tree.rel(work, at));
        let listed = repo.in_work_tree(&root, &["ls-files", "-z", "--", &what])?;
        Ok(!listed.out.is_empty())
    }

    /// The object directories each repository of `tree` borrows from, as
    /// (repository, object directory).
    pub fn borrowed(&self, tree: &Tree) -> Vec<(PathBuf, PathBuf)> {
        let mut found = Vec::new();
        for (&at, text) in &tree.texts {
            if tree.nodes[at].name != "alternates" {
                continue;
            }
            let path = tree.path(at);
            let Some(objects) = path.parent().and_then(Path::parent) else {
                continue;
            };
            let mut dirs = Vec::new();
            let _ = self.alternates(objects, text, 0, &mut dirs);
            found.extend(dirs.into_iter().map(|d| (objects.to_path_buf(), d)));
        }
        found
    }

    /// The object directories that `text`, the alternates file of
    /// `objects`, leads to, also through the alternates of those.
    fn alternates(
        &self,
        objects: &Path,
        text: &[u8],
        depth: usize,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), Blocked> {
        let text = crate::util::str_from_bytes(text.to_vec());
        for line in text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            if line.starts_with('"') || depth > 5 {
                return Err(Blocked::Io(format!(
                    "an alternate that is not read: {line}"
                )));
            }
            let raw = crate::util::arg_path(line);
            let dir = self.stores.resolve(objects, &raw)?;
            if out.contains(&dir) {
                continue;
            }
            let next = self.stores.resolve(&dir, Path::new("info/alternates"))?;
            out.push(dir.clone());
            match crate::util::open_regular_nofollow(&next) {
                Ok(f) => {
                    let mut text = Vec::new();
                    f.take(PATCH_CAP)
                        .read_to_end(&mut text)
                        .map_err(|e| Blocked::Io(e.to_string()))?;
                    self.alternates(&dir, &text, depth + 1, out)?;
                }
                Err(e) if crate::util::is_missing(&e) => {}
                Err(e) => return Err(Blocked::Io(format!("{}: {e}", next.display()))),
            }
        }
        Ok(())
    }
}

impl Run<'_> {
    fn refuse(&mut self, code: &str, detail: impl Into<String>) {
        let reason = Reason::new(code, detail);
        if self.v.reasons.len() < REASON_CAP {
            self.v.push(reason);
        } else {
            self.v.stops_git |= reason.stops_git();
            self.left_out += 1;
        }
    }

    /// Whether to stop short of a verdict. Asked before each piece of work.
    fn stops(&mut self) -> bool {
        self.cut |= self.c.ends();
        self.cut
    }

    /// A git run or a read that failed: refused, and tried again next run.
    fn failed(&mut self, code: &str, detail: impl Into<String>) {
        self.v.passing = true;
        self.refuse(code, detail);
    }

    fn rel(&self, at: usize) -> String {
        self.tree.rel(self.top, at)
    }

    /// `path`, when it is in the kit.
    fn inside(&self, path: &Path) -> Option<usize> {
        self.tree
            .find(path)
            .filter(|&at| self.tree.holds(self.top, at))
    }

    fn all(&self) -> std::ops::Range<usize> {
        self.top..self.tree.nodes[self.top].end
    }

    fn blocked(&mut self, at: usize, why: Blocked) {
        let rel = self.rel(at);
        match why {
            Blocked::Stores => {
                self.refuse("stores-link", format!("{rel} points into the agent stores"));
            }
            Blocked::Io(e) => self.failed("unreadable", format!("{rel}: {e}")),
        }
    }

    /// `text` as a path that is read from the directory `base`.
    fn pointer(&mut self, at: usize, base: &Path, text: &str) -> Option<PathBuf> {
        let raw = crate::util::arg_path(text.trim_end_matches(['\n', '\r']));
        match self.c.stores.resolve(base, &raw) {
            Ok(p) => Some(p),
            Err(why) => {
                self.blocked(at, why);
                None
            }
        }
    }

    fn text(&self, at: usize) -> String {
        let text = self.tree.texts.get(&at);
        crate::util::str_from_bytes(text.cloned().unwrap_or_default())
    }

    /// Where the `.git` file `at` points.
    fn git_file(&mut self, at: usize) {
        let text = self.text(at);
        let path = self.tree.path(at);
        let Some(to) = text.strip_prefix("gitdir: ") else {
            self.refuse(
                "broken-repository",
                format!("{} names no gitdir", self.rel(at)),
            );
            return;
        };
        let to = self.pointer(at, path.parent().unwrap_or(&path), to);
        self.git_files.extend(to.map(|to| (at, to)));
    }

    /// What the walk alone tells, and every pointer git would follow.
    fn structure(&mut self) {
        let tree = self.tree;
        for (at, e) in &tree.errors {
            if tree.holds(self.top, *at) {
                self.failed("unreadable", format!("{}: {e}", self.rel(*at)));
            }
        }
        let mut in_git = 0;
        for at in self.all() {
            let node = &tree.nodes[at];
            match node.kind {
                Kind::Dir if tree.is_git_dir(at) => in_git = in_git.max(node.end),
                Kind::Dir if node.name == ".git" => {
                    let rel = self.rel(at);
                    self.refuse("broken-repository", format!("{rel} is no git directory"));
                }
                Kind::Dir => {}
                Kind::File if node.name == ".git" => self.git_file(at),
                Kind::File => {}
                Kind::Link => {
                    let path = tree.path(at);
                    let base = path.parent().unwrap_or(&path);
                    let to = self.c.stores.resolve(base, Path::new(&node.name));
                    if to == Err(Blocked::Stores) {
                        self.blocked(at, Blocked::Stores);
                    } else if at < in_git || node.name == ".git" {
                        self.refuse("git-link", format!("{} is a link", self.rel(at)));
                    }
                }
                Kind::Special => {
                    if !tree.errors.iter().any(|(n, _)| *n == at) {
                        let rel = self.rel(at);
                        self.refuse("special-file", format!("{rel} is no file or directory"));
                    }
                }
                Kind::Mount => {
                    let rel = self.rel(at);
                    self.refuse("other-file-system", format!("{rel} is another mount"));
                }
                Kind::Trash => {
                    self.refuse("trash-inside", format!("{} is a trash", self.rel(at)));
                }
                Kind::Store => self.blocked(at, Blocked::Stores),
            }
        }
        for at in self.all() {
            let Some(text) = tree.texts.get(&at) else {
                continue;
            };
            let path = tree.path(at);
            let dir = path.parent().unwrap_or(&path).to_path_buf();
            match &*tree.nodes[at].name.to_string_lossy() {
                "alternates" => {
                    let objects = dir.parent().unwrap_or(&dir);
                    let read = self.c.alternates(objects, text, 0, &mut Vec::new());
                    if let Err(why) = read {
                        self.blocked(at, why);
                    }
                }
                "commondir" | "gitdir" => {
                    let text = self.text(at);
                    self.pointer(at, &dir, &text);
                }
                "config" | "config.worktree" => {
                    let text = self.text(at);
                    let rel = self.rel(at);
                    if text.to_ascii_lowercase().contains("[include") {
                        self.refuse("config-include", format!("{rel} includes another file"));
                    }
                    self.config_values(at, &dir, &text);
                }
                _ => {}
            }
        }
    }

    /// Follow the paths in a config that every git run opens.
    fn config_values(&mut self, at: usize, dir: &Path, text: &str) {
        for line in text.lines() {
            let Some((key, value)) = opened_key(line) else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            if value.contains(['\\', '"', ';', '#']) && !cfg!(windows) {
                let what = format!("a value of {key} that is not read: {value}");
                self.blocked(at, Blocked::Io(what));
                continue;
            }
            match value.strip_prefix("~/").zip(crate::util::home_dir()) {
                Some((rest, home)) => self.pointer(at, &home, rest),
                None => self.pointer(at, dir, value),
            };
        }
    }

    fn contents(&mut self) {
        let tree = self.tree;
        let mut works = HashMap::new();
        for (at, to) in std::mem::take(&mut self.git_files) {
            let work = tree.nodes[at].parent;
            let known = self.inside(&to).filter(|&g| {
                let up = tree.nodes[g].parent;
                let linked = tree.nodes[up].name == "worktrees";
                tree.is_git_dir(g) || (linked && tree.is_git_dir(tree.nodes[up].parent))
            });
            match known {
                Some(g) => {
                    // A check of `g` looks at one of its work trees only.
                    if let Some(other) = works.insert(g, work) {
                        let (one, two) = (self.rel(other), self.rel(work));
                        let what = format!("{one} and {two} name the same git directory");
                        self.refuse("broken-repository", what);
                    }
                }
                None => {
                    let to = crate::util::str_from_os_ref(to.as_os_str());
                    let rel = self.rel(work);
                    let what = format!("{rel} belongs to the repository {to}");
                    self.refuse("outside-repository", what);
                }
            }
        }
        let git_dirs: Vec<usize> = self.all().filter(|&at| tree.is_git_dir(at)).collect();
        for &at in &git_dirs {
            if self.stops() {
                return;
            }
            if let Err(e) = self.repository(at, &works) {
                self.failed("git-error", format!("{}: {e}", self.rel(at)));
            }
        }
        for at in self.all() {
            if is_bundle(tree, at) && !in_refs(tree, at, &git_dirs) {
                if self.stops() {
                    return;
                }
                if let Err(e) = self.bundle(at) {
                    self.failed("bundle-unreadable", format!("{}: {e}", self.rel(at)));
                }
            }
        }
        self.loose_files(&git_dirs);
    }

    fn repository(&mut self, at: usize, works: &HashMap<usize, usize>) -> Result<(), String> {
        let tree = self.tree;
        let dir = tree.path(at);
        let home = if tree.nodes[at].name == ".git" && at != self.top {
            tree.nodes[at].parent
        } else {
            at
        };
        let rel = self.rel(home);
        let mut trees_of: Vec<(usize, PathBuf)> = Vec::new();
        if home != at {
            trees_of.push((home, dir.clone()));
        }
        trees_of.extend(works.get(&at).map(|&w| (w, dir.clone())));
        let linked: Vec<usize> = tree
            .child(at, "worktrees")
            .map(|w| {
                tree.children(w)
                    .filter(|&x| tree.is(x, Kind::Dir))
                    .collect()
            })
            .unwrap_or_default();
        for &x in &linked {
            let path = tree.path(x);
            let back = tree.child(x, "gitdir").and_then(|g| {
                let text = self.text(g);
                self.pointer(g, &path, &text)
            });
            let common = tree.child(x, "commondir").and_then(|g| {
                let text = self.text(g);
                self.pointer(g, &path, &text)
            });
            let work = works.get(&x).copied();
            let same = work.is_some_and(|w| back == Some(tree.path(w).join(".git")));
            match work {
                Some(w) if same && common.as_ref() == Some(&dir) => trees_of.push((w, path)),
                _ => {
                    let place = back.map_or("an unknown place".to_string(), |b| {
                        crate::util::str_from_os_ref(b.as_os_str())
                    });
                    let what = format!("a linked work tree of {rel} is at {place}");
                    self.refuse("outside-work-tree", what);
                }
            }
        }
        for &place in std::iter::once(&at).chain(&linked) {
            for name in UNFINISHED {
                if tree.child(place, name).is_some() {
                    let rel = self.rel(place);
                    self.refuse("in-progress", format!("{rel} has {name}"));
                }
            }
        }
        let locks = (at..tree.nodes[at].end)
            .filter(|&n| tree.nodes[n].name.to_string_lossy().ends_with(".lock"));
        for n in locks {
            self.refuse("git-lock", self.rel(n));
        }
        let lfs = tree.child(at, "lfs");
        if lfs.is_some_and(|l| (l..tree.nodes[l].end).any(|n| tree.is(n, Kind::File))) {
            self.refuse("lfs-objects", format!("{rel} holds Git LFS objects"));
        }
        let repo = Repo::open(self.c.bin, &dir)?;
        if !self.config_paths(at, &repo, &trees_of) {
            return Ok(());
        }
        for (work, git_dir) in &trees_of {
            if self.stops() {
                return Ok(());
            }
            self.work_tree(*work, git_dir, &repo)?;
        }
        if trees_of.is_empty() && tree.child(at, "index").is_some() {
            self.refuse(
                "no-work-tree",
                format!("{rel} has an index and no work tree"),
            );
        }
        let items = self.items(at, &repo, &linked)?;
        let confirmed = self.confirm_items(&rel, home, &repo, items)?;
        self.opened.push(Opened { repo, confirmed });
        Ok(())
    }

    /// Whether the work tree that the config names, if any, is in the kit.
    fn config_paths(&mut self, at: usize, repo: &Repo, trees: &[(usize, PathBuf)]) -> bool {
        let Some(raw) = repo.value("core.worktree") else {
            return true;
        };
        let raw = raw.to_string();
        let Some(work) = self.pointer(at, &repo.dir, &raw) else {
            return false;
        };
        if trees.iter().any(|(w, _)| self.tree.path(*w) == work) {
            return true;
        }
        let place = crate::util::str_from_os_ref(work.as_os_str());
        let what = format!("the work tree of {} is {place}", self.rel(at));
        self.refuse("outside-work-tree", what);
        false
    }

    fn work_tree(&mut self, work: usize, git_dir: &Path, main: &Repo) -> Result<(), String> {
        let tree = self.tree;
        let root = tree.path(work);
        let linked;
        let repo = if git_dir == main.dir {
            main
        } else {
            linked = Repo::open(self.c.bin, git_dir)?;
            &linked
        };
        // The ctime of Git for Windows is the creation time, so its index
        // does not show an edit that put the last write time back.
        let copy = self.scratch.index();
        let reads = cfg!(windows).then(|| (&*copy, self.c.reading()));
        let changes = git::status(repo, &root, reads).inspect_err(|_| {
            self.stops();
        })?;
        for change in changes {
            let (code, path) = match &change {
                Change::Tracked(p) => ("uncommitted", p),
                Change::Untracked(p) => ("untracked", p),
                Change::Ignored(p) => ("ignored-file", p),
            };
            let at = tree.find(&root.join(crate::util::arg_path(path)));
            let up = std::iter::successors(at, |&n| Some(tree.nodes[n].parent));
            let mut up = up.take_while(|&n| n != work && n != 0);
            // A repository inside this one is checked as a repository.
            let known = match change {
                Change::Tracked(_) => false,
                Change::Untracked(_) => up.any(|n| self.is_repository(n)),
                Change::Ignored(_) => up.any(|n| self.is_repository(n) || self.is_regenerable(n)),
            };
            if !known {
                let place = tree.rel(self.top, work);
                self.refuse(code, format!("{path} in {place}"));
            }
        }
        let listed = repo.in_work_tree(&root, &["ls-files", "-s", "-v", "-z"])?;
        let mut folds = None;
        for line in listed.text().split('\0').filter(|l| !l.is_empty()) {
            let (entry, path) = line.split_once('\t').unwrap_or(("", line));
            let (flag, mode) = entry.split_once(' ').unwrap_or(("", entry));
            let full = root.join(crate::util::arg_path(path));
            let is_lower = flag.chars().any(|c| c.is_ascii_lowercase());
            // Such a file is the one that `git::status` cannot make git read.
            let is_undated = || {
                let there = self.in_any_case(work, path);
                there.into_iter().any(|n| tree.is_undated(n))
            };
            if is_lower
                || (flag == "S" && tree.find(&full).is_some())
                || (cfg!(windows) && is_undated())
            {
                let what = format!("git status skips {path}");
                self.refuse("hidden-changes", what);
            }
            // Git status leaves out what is in a submodule with no repository.
            if !mode.starts_with("160000 ") {
                continue;
            }
            if self.stops() {
                return Ok(());
            }
            let first_file = |sub: usize| {
                (sub..tree.nodes[sub].end)
                    .find(|&n| !tree.is(n, Kind::Dir))
                    .map(|n| tree.rel(work, n))
            };
            let mut file = match tree.find(&full) {
                Some(sub) if self.is_repository(sub) => None,
                Some(sub) => first_file(sub),
                // The disk can have the name in another case or Unicode form.
                None => (!crate::util::is_gone(&full)).then(|| path.to_string()),
            };
            // With core.ignorecase it leaves out that path in any case.
            if file.is_none() {
                let mut others = self.in_any_case(work, path).into_iter();
                file = others.find_map(first_file);
                if file.is_some() && folds.is_none() {
                    folds = Some(ignores_case(repo, &root)?);
                }
                file = file.filter(|_| folds == Some(true));
            }
            if let Some(file) = file {
                let place = tree.rel(self.top, work);
                self.refuse("untracked", format!("{file} in {place}"));
            }
        }
        Ok(())
    }

    /// What is at `path` below `work` when the case of ASCII letters does not
    /// count. A repository on the way is checked as a repository.
    fn in_any_case(&self, work: usize, path: &str) -> Vec<usize> {
        let mut found = vec![work];
        for part in crate::util::arg_path(path).iter() {
            let below = found.iter().flat_map(|&at| self.tree.children(at));
            found = below
                .filter(|&n| self.tree.nodes[n].name.eq_ignore_ascii_case(part))
                .filter(|&n| !self.is_repository(n))
                .collect();
        }
        found
    }

    fn is_repository(&self, at: usize) -> bool {
        self.tree.is_git_dir(at) || self.tree.child(at, ".git").is_some()
    }

    fn is_regenerable(&self, at: usize) -> bool {
        let name = self.tree.nodes[at].name.to_string_lossy();
        let has = |child: &str| self.tree.child(at, child).is_some();
        self.tree.is(at, Kind::Dir) && crate::du::artefact_kind(&name, has).is_some()
    }

    /// Every ref, HEAD and stash entry of the repository.
    fn items(&mut self, at: usize, repo: &Repo, linked: &[usize]) -> Result<Vec<Item>, String> {
        let tree = self.tree;
        let mut items = refs(repo)?;
        items.push(Item {
            name: "HEAD".to_string(),
            ask: "HEAD".to_string(),
            any: false,
        });
        let packed = !linked.is_empty() && self.packs_own_refs(at);
        for &x in linked {
            let name = tree.nodes[x].name.to_string_lossy();
            items.push(Item {
                name: format!("worktrees/{name}/HEAD"),
                ask: format!("worktrees/{name}/HEAD"),
                any: false,
            });
            let has_files = |dir| {
                let dir = tree.child(x, dir);
                dir.is_some_and(|d| (d..tree.nodes[d].end).any(|n| tree.is(n, Kind::File)))
            };
            if !packed && !has_files("refs") && !has_files("reftable") {
                continue;
            }
            let there = Repo::open(self.c.bin, &tree.path(x))?;
            for mut item in refs(&there)? {
                let of_name = || items.iter().filter(|i| i.name == item.name);
                if of_name().any(|i| i.ask == item.ask) {
                    continue;
                }
                // Each work tree has its own `refs/worktree`, `refs/bisect` and
                // `refs/rewritten`.
                if of_name().next().is_some() {
                    item.name = format!("worktrees/{name}/{}", item.name);
                }
                items.push(item);
            }
        }
        if let Some(tip) = items.iter().find(|i| i.name == STASH) {
            let tip = tip.ask.clone();
            let log = ["log", "-g", "--format=%H", STASH, "--"];
            let log = repo.git(&log, git::Input::None)?.text();
            let mut stashes: Vec<(String, String)> = Vec::new();
            for (n, oid) in log.lines().enumerate() {
                let name = format!("{STASH}@{{{n}}}");
                items.push(Item {
                    name: name.clone(),
                    ask: oid.to_string(),
                    any: false,
                });
                stashes.push((oid.to_string(), name));
            }
            // The log can be gone, and then git says nothing of it, or end
            // at another commit.
            if !stashes.iter().any(|(oid, _)| *oid == tip) {
                stashes.push((tip, STASH.to_string()));
            }
            let parents = stash_parents(repo, &stashes)?;
            items.extend(parents.into_iter().map(|(ask, name)| Item {
                name,
                ask,
                any: false,
            }));
        } else {
            let log = tree.child(at, "logs").and_then(|l| tree.child(l, "refs"));
            let log = log.and_then(|r| tree.child(r, "stash"));
            if log.is_some_and(|l| tree.len(l) > 0) {
                self.refuse("stash-log", "a stash log without refs/stash");
            }
        }
        Ok(items)
    }

    /// Whether `packed-refs` of the git directory `at` names a ref that each
    /// work tree has for itself. A linked one without a file for that ref
    /// reads it there. A file that cannot be read counts as one that does.
    fn packs_own_refs(&self, at: usize) -> bool {
        let Some(file) = self.tree.child(at, "packed-refs") else {
            return false;
        };
        let mut text = Vec::new();
        let read = crate::util::open_regular_nofollow(&self.tree.path(file))
            .and_then(|mut f| f.read_to_end(&mut text));
        let is_own = |line: &[u8]| {
            let name = line.splitn(2, u8::is_ascii_whitespace).nth(1);
            name.is_some_and(|n| {
                [&b"refs/worktree/"[..], b"refs/bisect/", b"refs/rewritten/"]
                    .iter()
                    .any(|own| n.starts_with(own))
            })
        };
        read.is_err() || text.split(|&b| b == b'\n').any(is_own)
    }

    /// Whether HEAD names a branch that has no commit yet.
    fn is_unborn(&self, repo: &Repo, items: &[Item]) -> Result<bool, String> {
        let mut c = repo.command();
        c.args(["symbolic-ref", "-q", "HEAD"]);
        let out = git::run(c, git::Input::None, git::LOCAL)?;
        let (code, name) = (out.code, out.text());
        Ok(code == 0 && !items.iter().any(|i| i.name == name.trim_end()))
    }

    /// The remotes that may confirm the work at `path`.
    fn remotes_for(&mut self, path: &Path, own: Option<&Repo>) -> Option<Vec<Arc<Remote>>> {
        let rules = self.c.rules;
        let mapped = rules.mapped(path);
        let mut raw: Vec<&str> = Vec::new();
        let mut found = Vec::new();
        if let Some((_, urls)) = mapped {
            raw.extend(urls.iter().map(String::as_str));
        } else if let Some(repo) = own {
            let urls = repo
                .own
                .iter()
                .filter(|(k, v)| k.starts_with("remote.") && k.ends_with(".url") && !v.is_empty());
            let (first, rest): (Vec<_>, Vec<_>) = urls.partition(|(k, _)| k == "remote.origin.url");
            raw.extend(first.into_iter().chain(rest).map(|(_, v)| v.as_str()));
        }
        for turn in 0..2 {
            for url in &raw {
                match Url::parse(url) {
                    Ok(u) => found.push(u),
                    Err(BadUrl::Password(shown)) => {
                        self.refuse("password-url", format!("the URL of {shown} has a password"));
                        return None;
                    }
                    Err(BadUrl::NotNetwork) => {}
                }
            }
            if !found.is_empty() || mapped.is_some() || turn == 1 {
                break;
            }
            raw = rules.remotes.iter().map(String::as_str).collect();
        }
        if found.is_empty() {
            let name = crate::util::str_from_os_ref(path.file_name().unwrap_or_default());
            self.refuse("no-remote", format!("{name} has no network remote"));
            return None;
        }
        let mut remotes: Vec<Arc<Remote>> = Vec::new();
        for url in found {
            if self.stops() {
                return None;
            }
            if !remotes.iter().any(|r| r.url == url) {
                remotes.push(self.c.remotes.get(&url));
            }
        }
        Some(remotes)
    }

    /// Where `p` is on one of `remotes`. The error is that of a remote
    /// that did not answer, when no other has the commit.
    fn confirm(
        &mut self,
        remotes: &[Arc<Remote>],
        p: &Peeled,
        any: bool,
    ) -> Result<Option<(String, Match)>, String> {
        let mut failure = None;
        for stage in 0..if any { 2 } else { 1 } {
            for remote in remotes {
                if self.stops() {
                    return Err("the run ended".to_string());
                }
                let wide = stage == 1;
                let used = self.used.entry(remote.url.clone());
                let used = used.or_insert_with(|| (remote.clone(), false));
                used.1 |= wide || p.kind == "blob";
                let found = match (&*p.kind, wide) {
                    ("commit", false) => self.c.remotes.confirm(remote, &p.oid, p.tree.as_deref()),
                    ("commit", true) => self.c.remotes.reached(remote, &p.oid),
                    ("tree", _) => self.c.remotes.confirm(remote, "", Some(&p.oid)),
                    _ => self.c.remotes.is_tip(remote, &p.oid),
                };
                match found {
                    Ok(Some(m)) => return Ok(Some((remote.url.shown.clone(), m))),
                    Ok(None) => {}
                    Err(e) => failure = Some(format!("{}: {e}", remote.url.shown)),
                }
            }
        }
        failure.map_or(Ok(None), Err)
    }

    fn confirm_items(
        &mut self,
        rel: &str,
        home: usize,
        repo: &Repo,
        items: Vec<Item>,
    ) -> Result<Vec<String>, String> {
        let asks: Vec<String> = items.iter().map(|i| i.ask.clone()).collect();
        let mut peeled = repo.peel(&asks)?;
        let mut items = items;
        let head = items.iter().position(|i| i.name == "HEAD");
        if let Some(n) = head.filter(|&n| peeled[n].is_none()) {
            if self.is_unborn(repo, &items)? {
                items.remove(n);
                peeled.remove(n);
            }
        }
        if items.is_empty() {
            let what = format!("{rel} has no commits and no refs");
            self.refuse("empty-repository", what);
            return Ok(Vec::new());
        }
        let path = self.tree.path(home);
        let Some(remotes) = self.remotes_for(&path, Some(repo)) else {
            return Ok(Vec::new());
        };
        let mut confirmed = Vec::new();
        for (item, p) in items.iter().zip(peeled) {
            let name = &item.name;
            let Some(p) = p else {
                let what = format!("{name} in {rel} names an object that is not there");
                self.refuse("missing-object", what);
                continue;
            };
            match self.confirm(&remotes, &p, item.any) {
                Ok(Some((remote, found))) => {
                    if p.kind == "commit" {
                        confirmed.push(p.oid.clone());
                    }
                    self.v.evidence.push(Evidence {
                        repo: rel.to_string(),
                        name: name.clone(),
                        local: p.oid,
                        remote,
                        found,
                    });
                }
                Ok(None) => self.unconfirmed(rel, name, &p, &remotes),
                Err(e) => {
                    self.failed("remote-failed", e);
                    break;
                }
            }
        }
        confirmed.sort();
        confirmed.dedup();
        Ok(confirmed)
    }

    fn unconfirmed(&mut self, rel: &str, name: &str, p: &Peeled, remotes: &[Arc<Remote>]) {
        let on: Vec<&str> = remotes.iter().map(|r| &*r.url.shown).collect();
        let what = format!("{name} ({} {:.12}) in {rel}", p.kind, p.oid);
        self.refuse(
            "unconfirmed",
            format!("{what} is not on {}", on.join(" or ")),
        );
    }

    fn bundle(&mut self, at: usize) -> Result<(), String> {
        let path = self.tree.path(at);
        let bundle = git::Bundle::read(&path)?;
        if !self.c.remotes.reads_whole(self.scratch, &path, &bundle)? {
            let rel = self.rel(at);
            self.refuse("bundle-unreadable", format!("the pack of {rel} is damaged"));
            return Ok(());
        }
        let Some(remotes) = self.remotes_for(&path, None) else {
            return Ok(());
        };
        let heads = self.bundle_heads(at, &bundle, &remotes)?;
        // A bundle has no log of its stashes, only the last one.
        let stash = |(_, name): &(String, String)| name == STASH;
        let stashes: Vec<_> = heads.iter().filter(|h| stash(h)).cloned().collect();
        if let Some(o) = self.opened.last().filter(|_| !stashes.is_empty()) {
            let heads = stash_parents(&o.repo, &stashes)?;
            self.bundle_heads(at, &git::Bundle { heads, ..bundle }, &remotes)?;
        }
        Ok(())
    }

    /// Confirm the heads of the bundle at `at`. The result is those that no
    /// remote has as they are, and the bundle was opened to read them.
    fn bundle_heads(
        &mut self,
        at: usize,
        bundle: &git::Bundle,
        remotes: &[Arc<Remote>],
    ) -> Result<Vec<(String, String)>, String> {
        let rel = self.rel(at);
        let mut open = Vec::new();
        for (oid, name) in &bundle.heads {
            let p = Peeled {
                oid: oid.clone(),
                kind: "commit".to_string(),
                tree: None,
            };
            match self.confirm(remotes, &p, false) {
                Ok(Some((remote, found))) => self.v.evidence.push(Evidence {
                    repo: rel.clone(),
                    name: name.clone(),
                    local: oid.clone(),
                    remote,
                    found,
                }),
                Ok(None) => open.push((oid.clone(), name.clone())),
                Err(e) => {
                    self.failed("remote-failed", e);
                    return Ok(Vec::new());
                }
            }
        }
        if open.is_empty() {
            return Ok(open);
        }
        let names: Vec<String> = open.iter().map(|(oid, _)| oid.clone()).collect();
        let mut peeled = Vec::new();
        let mut read = |repo: &Repo| {
            peeled = repo.peel(&names)?;
            Ok(peeled.iter().all(Option::is_some))
        };
        let path = self.tree.path(at);
        let repo = self
            .c
            .remotes
            .unpack(self.scratch, &path, bundle, remotes, &mut read)?;
        self.opened.push(Opened {
            repo,
            confirmed: Vec::new(),
        });
        for ((oid, name), p) in open.iter().zip(peeled) {
            let p = match p {
                Some(p) => p,
                // A bundle can leave out the parents of a stash.
                None if name.starts_with("refs/stash^") => Peeled {
                    oid: oid.clone(),
                    kind: "commit".to_string(),
                    tree: None,
                },
                None => return Err(format!("the commit of {name} ({oid:.12}) cannot be read")),
            };
            match self.confirm(remotes, &p, false) {
                Ok(Some((remote, found))) => self.v.evidence.push(Evidence {
                    repo: rel.clone(),
                    name: name.clone(),
                    local: p.oid,
                    remote,
                    found,
                }),
                Ok(None) => self.unconfirmed(&rel, name, &p, remotes),
                Err(e) => self.failed("remote-failed", e),
            }
        }
        Ok(open)
    }

    /// The files that are in no work tree and that git does not keep.
    fn loose_files(&mut self, git_dirs: &[usize]) {
        let tree = self.tree;
        let mut loose = Vec::new();
        for part in git_dirs.iter().flat_map(|&g| tree.children(g)) {
            let name = tree.nodes[part].name.to_string_lossy();
            let shared = name.starts_with("sharedindex.") || name == "lfs";
            if !shared && !GIT_NAMES.contains(&&*name) && !UNFINISHED.contains(&&*name) {
                loose.extend((part..tree.nodes[part].end).filter(|&n| !tree.is(n, Kind::Dir)));
            }
        }
        let mut at = self.top;
        while at < tree.nodes[self.top].end {
            // git status speaks for the files of a work tree.
            if git_dirs.contains(&at) || tree.child(at, ".git").is_some() {
                at = tree.nodes[at].end;
                continue;
            }
            if matches!(tree.nodes[at].kind, Kind::File | Kind::Link) && !is_bundle(tree, at) {
                loose.push(at);
            }
            at += 1;
        }
        let mut open = Vec::new();
        for at in loose {
            if self.stops() {
                return;
            }
            match self.allowed(at) {
                Ok(true) => {}
                Ok(false) => open.push(at),
                Err(e) => self.failed("unreadable", format!("{}: {e}", self.rel(at))),
            }
        }
        if open.is_empty() {
            return;
        }
        let known = self.known_blobs(&open);
        if self.cut {
            return;
        }
        for at in open {
            if !known.contains(&at) {
                self.refuse("other-file", self.rel(at));
            }
        }
    }

    /// Whether the loose file `at` is a sidecar or holds only patches of
    /// confirmed commits.
    fn allowed(&mut self, at: usize) -> Result<bool, String> {
        let tree = self.tree;
        if !tree.is(at, Kind::File) {
            return Ok(false);
        }
        let file = crate::util::open_regular_nofollow(&tree.path(at)).map_err(|e| e.to_string())?;
        let mut start = Vec::new();
        file.take(64)
            .read_to_end(&mut start)
            .map_err(|e| e.to_string())?;
        if start.starts_with(b"DIRC") {
            self.refuse("index-file", self.rel(at));
            return Ok(true);
        }
        let name = tree.nodes[at].name.to_string_lossy();
        let rel = self.rel(at);
        let sidecar = |glob: &String| {
            let text = if glob.contains('/') { &*rel } else { &*name };
            crate::util::fnmatch(glob, text)
        };
        if tree.len(at) <= SIDECAR_CAP && self.c.rules.sidecars.iter().any(sidecar) {
            return Ok(true);
        }
        let packed = name == "mbox.zst" || name.ends_with(".mbox.zst");
        if !(packed || start.starts_with(b"From ")) || tree.len(at) > PATCH_CAP {
            return Ok(false);
        }
        let mut text = std::fs::read(tree.path(at)).map_err(|e| e.to_string())?;
        if packed {
            let Some(whole) = mbox::unpack(&text, PATCH_CAP) else {
                return Ok(false);
            };
            text = whole;
        }
        let Some(patches) = mbox::parse(&crate::util::str_from_bytes(text)) else {
            return Ok(false);
        };
        Ok(match self.are_confirmed(&patches) {
            Ok(known) => known,
            Err(e) => {
                self.failed("remote-failed", e);
                true
            }
        })
    }

    /// Whether a remote of this kit has every commit of `patches`, or its
    /// tree, and each patch is of its commit. The lines of a hunk are not
    /// compared, since the content of a file is never fetched.
    fn are_confirmed(&mut self, patches: &[Patch]) -> Result<bool, String> {
        let remotes: Vec<Arc<Remote>> = self.used.values().map(|(r, _)| r.clone()).collect();
        let oids: Vec<String> = patches.iter().map(|p| p.oid.clone()).collect();
        let mut commits = HashMap::new();
        for o in &self.opened {
            commits.extend(o.repo.commits(&oids)?);
        }
        for oid in &oids {
            let p = Peeled {
                oid: oid.clone(),
                kind: "commit".to_string(),
                tree: commits.get(oid).map(|c| c.tree.clone()),
            };
            if self.confirm(&remotes, &p, false)?.is_none() {
                return Ok(false);
            }
        }
        let live = |r: &&Arc<Remote>| r.heads.is_ok();
        for remote in remotes.iter().filter(live) {
            for (oid, commit) in self.c.remotes.commits(remote, &oids)? {
                commits.entry(oid).or_insert(commit);
            }
        }
        let parents: Vec<String> = commits.values().filter_map(|c| c.parent.clone()).collect();
        let mut roots: HashMap<String, String> = HashMap::new();
        for o in &self.opened {
            let found = o.repo.peel(&parents)?;
            let tree = |p: Peeled| Some((p.oid, p.tree?));
            roots.extend(found.into_iter().flatten().filter_map(tree));
        }
        for remote in remotes.iter().filter(live) {
            let found = self.c.remotes.commits(remote, &parents)?;
            roots.extend(found.into_iter().map(|(oid, c)| (oid, c.tree)));
        }
        let trees = commits.values().map(|c| &c.tree).chain(roots.values());
        let trees: BTreeSet<&String> = trees.collect();
        let trees: Vec<String> = trees.into_iter().cloned().collect();
        let mut fetched = false;
        // A series goes from one tree to the next, so 2 are kept.
        let mut read: Vec<(String, Files)> = Vec::new();
        for patch in patches {
            let Some(commit) = commits.get(&patch.oid) else {
                return Ok(false);
            };
            let parent = commit.parent.as_ref().and_then(|p| roots.get(p));
            if !says(patch, commit) || (patch.files.is_empty() && parent != Some(&commit.tree)) {
                return Ok(false);
            }
            for tree in parent.into_iter().chain([&commit.tree]) {
                if read.iter().any(|(t, _)| t == tree) {
                    continue;
                }
                let here = self.opened.iter();
                let mut files = here.map(|o| git::files(&o.repo, tree)).find_map(Result::ok);
                if files.is_none() && !fetched {
                    for remote in remotes.iter().filter(live) {
                        self.c.remotes.fetch_trees(remote, &trees)?;
                    }
                    fetched = true;
                }
                for remote in remotes.iter().filter(live) {
                    if files.is_none() && self.c.remotes.has_tree(remote, tree)? {
                        files = Some(self.c.remotes.files(remote, tree)?);
                    }
                }
                read.extend(files.map(|f| (tree.clone(), f)));
                if read.len() > 2 {
                    read.remove(0);
                }
            }
            let files = |tree: &String| read.iter().find(|(t, _)| t == tree).map(|(_, f)| f);
            let Some(after) = files(&commit.tree) else {
                return Ok(false);
            };
            if !changes(patch, parent.and_then(files), after) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Which of `files` have the content of a blob in a confirmed tree. A
    /// remote that did not answer may do so the next time.
    fn known_blobs(&mut self, files: &[usize]) -> HashSet<usize> {
        let tree = self.tree;
        let files = files
            .iter()
            .filter(|&&at| tree.is(at, Kind::File))
            .map(|&at| (at, crate::util::str_from_os_ref(tree.path(at).as_os_str())))
            .filter(|(_, path)| !path.contains(['\n', '\r', '"']))
            .collect();
        let mut loose = Loose {
            files,
            ids: HashMap::new(),
            seen: HashSet::new(),
            known: HashSet::new(),
        };
        if self.match_blobs(&mut loose).is_err() {
            self.v.passing = true;
            self.stops();
        }
        loose.known
    }

    fn match_blobs(&mut self, loose: &mut Loose) -> Result<(), String> {
        super::pause::pause("blobs");
        for o in std::mem::take(&mut self.opened) {
            for commit in &o.confirmed {
                if loose.is_done() || self.stops() {
                    return Ok(());
                }
                if loose.seen.contains(commit) {
                    continue;
                }
                if let Ok(files) = git::files(&o.repo, commit) {
                    loose.compare(commit, &files, &o.repo, self.c.reading())?;
                }
            }
        }
        let remotes: Vec<Arc<Remote>> = self.used.values().map(|(r, _)| r.clone()).collect();
        for at in self.all().filter(|&at| is_bundle(self.tree, at)) {
            let rel = self.rel(at);
            let ends = self.v.evidence.iter();
            let ends = ends.filter(|e| e.repo == rel && !loose.seen.contains(&e.local));
            let ends: Vec<Evidence> = ends.cloned().collect();
            if ends.is_empty() || self.tree.len(at) > PACK_CAP {
                continue;
            }
            if loose.is_done() || self.stops() {
                return Ok(());
            }
            let path = self.tree.path(at);
            let mut lists: HashMap<&String, Files> = HashMap::new();
            let mut read = |repo: &Repo| {
                for e in &ends {
                    if !lists.contains_key(&e.local) {
                        lists.extend(git::files(repo, &e.local).ok().map(|f| (&e.local, f)));
                    }
                }
                Ok(ends.iter().all(|e| lists.contains_key(&e.local)))
            };
            let unpack = |b: git::Bundle| {
                let to = self.scratch;
                self.c.remotes.unpack(to, &path, &b, &remotes, &mut read)
            };
            let Ok(repo) = git::Bundle::read(&path).and_then(unpack) else {
                continue;
            };
            for e in &ends {
                if let Some(files) = lists.get(&e.local) {
                    loose.compare(&e.local, files, &repo, self.c.reading())?;
                    continue;
                }
                // A thin bundle has its trees as deltas of trees it leaves
                // out. The remote has a commit with the same tree.
                for remote in remotes.iter().filter(|r| r.url.shown == e.remote) {
                    if loose.is_done() || self.stops() {
                        return Ok(());
                    }
                    if loose.seen.contains(&e.local) {
                        break;
                    }
                    match self.c.remotes.files(remote, &e.found.commit) {
                        Ok(files) => loose.compare(&e.local, &files, &repo, self.c.reading())?,
                        Err(_) => self.v.passing = true,
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Verdict {
        if self.left_out > 0 {
            let more = Reason::new("more", format!("{} more reasons", self.left_out));
            self.v.push(more);
        }
        for (remote, all) in self.used.values() {
            if let Ok(heads) = &remote.heads {
                self.v.uses.push(Use {
                    key: remote.url.key(),
                    shown: remote.url.shown.clone(),
                    targets: heads.targets.clone(),
                    all: all.then(|| heads.digest()),
                });
            }
        }
        self.v
    }
}

/// The parents of each commit of `stashes`, as (commit, name): the HEAD that
/// the stash was made on, the index and the untracked files. A tree match of
/// the stash itself says nothing about them.
fn stash_parents(
    repo: &Repo,
    stashes: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let oids: Vec<String> = stashes.iter().map(|(oid, _)| oid.clone()).collect();
    let parents = repo.parents(&oids)?;
    let named = stashes.iter().zip(parents).flat_map(|((_, name), of)| {
        let nth = |(n, oid)| (oid, format!("{name}^{}", n + 1));
        of.into_iter().enumerate().map(nth).collect::<Vec<_>>()
    });
    Ok(named.collect())
}

/// Whether git status in `work` takes names that differ in case for one name.
fn ignores_case(repo: &Repo, work: &Path) -> Result<bool, String> {
    let key = "core.ignorecase";
    let ask = ["config", "--type=bool", "--default=false", "--get", key];
    Ok(repo.in_work_tree(work, &ask)?.text().trim_end() == "true")
}

/// The refs of a repository. A broken one is an error.
fn refs(repo: &Repo) -> Result<Vec<Item>, String> {
    let args = ["for-each-ref", "--format=%(objectname) %(refname)"];
    let out = repo.git(&args, git::Input::None)?;
    // A remote HEAD whose branch was pruned holds no commit.
    let gone = "warning: ignoring dangling symref refs/remotes/";
    if let Some(line) = out.err.lines().find(|l| !l.starts_with(gone)) {
        return Err(format!("git for-each-ref: {line}"));
    }
    let text = out.text();
    let mut items = Vec::new();
    for (oid, name) in text.lines().filter_map(|l| l.split_once(' ')) {
        items.push(Item {
            name: name.to_string(),
            ask: oid.to_string(),
            any: name.starts_with("refs/remotes/") || name.starts_with("refs/tags/"),
        });
    }
    Ok(items)
}

pub fn is_bundle(tree: &Tree, at: usize) -> bool {
    let name = tree.nodes[at].name.to_string_lossy();
    tree.is(at, Kind::File) && name.ends_with(".bundle")
}

/// Whether `at` is a ref or a ref log, whose name says nothing of its content.
pub fn in_refs(tree: &Tree, at: usize, git_dirs: &[usize]) -> bool {
    git_dirs.iter().any(|&g| {
        ["refs", "logs"]
            .iter()
            .filter_map(|name| tree.child(g, name))
            .any(|part| tree.holds(part, at))
    })
}

/// Whether `patch` has no text beside the message of `commit`, but for the
/// tag before the subject and the lines that format-patch may add.
fn says(patch: &Patch, commit: &git::Commit) -> bool {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (told, subject) = (words(&patch.subject), words(&commit.subject));
    let tag = told.strip_suffix(&subject).map(str::trim_end);
    let is_tag = |tag: &str| {
        let inner = tag.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
        inner.is_some_and(|t| t.len() <= 60 && !t.contains(['[', ']']))
    };
    let lines: HashSet<&str> = commit.message.lines().map(str::trim_end).collect();
    let mut body = patch.body.iter().map(|l| l.trim_end()).peekable();
    // The author, when the mail is from someone else.
    body.next_if(|l| l.starts_with("From: "));
    tag.is_some_and(|t| t.is_empty() || is_tag(t))
        && body.all(|l| l.is_empty() || lines.contains(l) || l.starts_with("Signed-off-by: "))
}

/// Whether each file of `patch` goes from what `before` has at its path to
/// what `after` has. `before` is not there when the parent cannot be read.
fn changes(patch: &Patch, before: Option<&Files>, after: &Files) -> bool {
    let fits = |files: &Files, path: &Option<String>, id: Option<&String>| match path {
        Some(path) => files
            .get(path)
            .is_some_and(|oid| id.is_none_or(|id| oid.starts_with(id.as_str()))),
        None => id.is_none_or(|id| id.bytes().all(|b| b == b'0')),
    };
    patch.files.iter().all(|f| {
        let (old, new) = f.ids.as_ref().map(|(a, b)| (a, b)).unzip();
        // A path whose type changes is deleted and then added again.
        let again = || {
            patch
                .files
                .iter()
                .any(|g| g.old.is_none() && g.new == f.old)
        };
        let gone = f.new.is_some()
            || f.old
                .as_ref()
                .is_some_and(|p| !after.contains_key(p) || again());
        fits(after, &f.new, new) && gone && before.is_none_or(|b| fits(b, &f.old, old))
    })
}

/// The key and value of a config line whose value is a path that every git
/// run opens. A section header may stand on the same line.
fn opened_key(line: &str) -> Option<(&'static str, &str)> {
    let lower = line.to_ascii_lowercase();
    line.match_indices('=').find_map(|(at, _)| {
        let before = lower[..at].trim_end();
        let keys = ["worktree", "excludesfile", "attributesfile"];
        let key = keys.into_iter().find(|key| {
            before
                .strip_suffix(key)
                .is_some_and(|b| b.is_empty() || b.ends_with([' ', '\t', ']']))
        })?;
        Some((key, &line[at + 1..]))
    })
}
