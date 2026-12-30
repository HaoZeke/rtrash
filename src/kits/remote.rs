//! What the live remotes hold: their heads, asked once per run, and the
//! commits and root trees of their target branches, fetched without file
//! content into a repository of our own.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::git::{self, Files, Input};

/// How long a remote may take to list its refs, and to send history.
const ASK: Duration = Duration::from_secs(60);
const FETCH: Duration = Duration::from_secs(900);

/// The most KiB of unpacked bundles that a [`Scratch`] takes to another kit.
const SCRATCH_CAP: u64 = 32 << 10;

/// How much of a bundle is unpacked at first.
const FIRST_PART: u64 = 256 << 10;

/// How long one answer serves the moves that follow it.
const RECHECK: Duration = Duration::from_secs(10);

/// The name of the remote in the cache repositories.
const NAME: &str = "rtrash-kits";

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Url {
    /// What git connects to. It has no user part for http and https.
    connect: String,
    /// What reports and the cache show: never a user part.
    pub shown: String,
}

/// Why a URL is not one to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BadUrl {
    /// It carries a password; the URL without its user part.
    Password(String),
    /// It is a local path, a bundle or a transport that may run a program.
    NotNetwork,
}

impl Url {
    pub fn parse(raw: &str) -> Result<Url, BadUrl> {
        let raw = raw.trim();
        let odd = |c: char| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#');
        if raw.is_empty() || raw.starts_with('-') {
            return Err(BadUrl::NotNetwork);
        }
        if test_local(raw) {
            return Ok(Url {
                connect: raw.to_string(),
                shown: raw.to_string(),
            });
        }
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Url::scp(raw)
                .filter(|_| !raw.contains(odd))
                .unwrap_or(Err(BadUrl::NotNetwork));
        };
        let scheme = scheme.to_ascii_lowercase();
        let http = matches!(&*scheme, "http" | "https");
        if !http && !matches!(&*scheme, "ssh" | "git") {
            return Err(BadUrl::NotNetwork);
        }
        let (host, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let (user, host) = split_user(host);
        let shown = format!(
            "{scheme}://{host}{}",
            path.split(['?', '#']).next().unwrap_or("")
        );
        if user.as_ref().is_some_and(|u| decoded(u).contains(':')) {
            return Err(BadUrl::Password(shown));
        }
        let hidden = |part: &str| part.contains(odd) || part.contains(['/', '\\']);
        let port = host.rsplit(']').next().and_then(|h| h.split_once(':'));
        if host.is_empty()
            || host.starts_with('-')
            || raw.contains(odd)
            || hidden(&host)
            || user.as_deref().is_some_and(hidden)
            || port.is_some_and(|(_, port)| !port.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(BadUrl::NotNetwork);
        }
        let connect = match user {
            Some(user) if !http => format!("{scheme}://{user}@{host}{path}"),
            _ => format!("{scheme}://{host}{path}"),
        };
        Ok(Url { connect, shown })
    }

    /// `[user@]host:path`, which ssh takes.
    fn scp(raw: &str) -> Option<Result<Url, BadUrl>> {
        let (host, path) = raw.split_once(':')?;
        let drive = cfg!(windows) && host.len() == 1;
        if host.contains('/') || path.starts_with(':') || path.is_empty() || drive {
            return None;
        }
        // `user:password@host:path` splits at the first colon. An encoded @
        // counts when a host and its colon follow, else it is in the path.
        let first = path.split('/').next()?;
        if let Some((_, rest)) = decoded(first).rsplit_once('@') {
            if first.contains('@') || rest.contains(':') {
                return Some(Err(BadUrl::Password(rest.to_string())));
            }
        }
        let (user, name) = split_user(host);
        let shown = format!("{name}:{path}");
        if user.as_ref().is_some_and(|u| decoded(u).contains(':')) {
            return Some(Err(BadUrl::Password(shown)));
        }
        if name.is_empty() || name.starts_with('-') || host.contains("%3") {
            return None;
        }
        let connect = match user {
            Some(user) => format!("{user}@{shown}"),
            None => shown.clone(),
        };
        Some(Ok(Url { connect, shown }))
    }

    /// A name for this URL that does not show it.
    pub fn key(&self) -> String {
        super::hash_text(&self.connect)
    }
}

/// `text` with each `%XX` decoded until none is left, since a URL can be
/// encoded more than once.
fn decoded(text: &str) -> String {
    let mut now = text.to_string();
    loop {
        let next = String::from_utf8_lossy(&crate::util::url_decode(&now)).into_owned();
        if next.len() >= now.len() {
            return now;
        }
        now = next;
    }
}

/// The user part and the host of `authority`, also when the `@` between
/// them is encoded.
fn split_user(authority: &str) -> (Option<String>, String) {
    let part = |(user, host): (&str, &str)| (Some(user.to_string()), host.to_string());
    let plain = authority.rsplit_once('@');
    if let Some(found) = plain.filter(|(_, host)| !decoded(host).contains('@')) {
        return part(found);
    }
    decoded(authority)
        .rsplit_once('@')
        .map_or((None, authority.to_string()), part)
}

/// A path below `RTRASH_TEST_KITS_REMOTES` stands for a network remote.
fn test_local(raw: &str) -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("RTRASH_TEST_KITS_REMOTES")
            .is_some_and(|dir| Path::new(raw).starts_with(dir))
}

/// The refs a remote listed.
pub struct Heads {
    /// Branches and tags by full name, tags also peeled (`NAME^{}`).
    refs: BTreeMap<String, String>,
    /// The branches that confirm work, the default branch first.
    pub targets: Vec<(String, String)>,
    digest: OnceLock<String>,
}

impl Heads {
    fn parse(text: &str, wanted: &[String]) -> Result<Heads, String> {
        let mut refs = BTreeMap::new();
        let mut default = None;
        for line in text.lines() {
            let Some((what, name)) = line.split_once('\t') else {
                continue;
            };
            if let Some(branch) = what.strip_prefix("ref: refs/heads/") {
                if name == "HEAD" {
                    default = Some(branch.to_string());
                }
            } else if git::is_oid(what) && name.starts_with("refs/") {
                refs.insert(name.to_string(), what.to_string());
            }
        }
        let names: Vec<String> = if wanted.is_empty() {
            let usual = ["main", "develop"].map(str::to_string);
            default.into_iter().chain(usual).collect()
        } else {
            wanted.to_vec()
        };
        let mut targets: Vec<(String, String)> = Vec::new();
        for name in names {
            if let Some(oid) = refs.get(&format!("refs/heads/{name}")) {
                if !targets.iter().any(|(n, _)| *n == name) {
                    targets.push((name, oid.clone()));
                }
            }
        }
        if targets.is_empty() {
            return Err("the remote has none of the target branches".to_string());
        }
        Ok(Heads {
            refs,
            targets,
            digest: OnceLock::new(),
        })
    }

    /// The branch or tag whose tip is `oid`.
    fn named(&self, oid: &str) -> Option<&str> {
        self.refs
            .iter()
            .find(|(_, o)| *o == oid)
            .map(|(name, _)| name.trim_end_matches("^{}"))
    }

    /// A digest of every branch and tag.
    pub fn digest(&self) -> String {
        let made = self.digest.get_or_init(|| {
            let mut text = String::new();
            for (name, oid) in &self.refs {
                text.push_str(&format!("{name} {oid}\n"));
            }
            super::hash_text(&text)
        });
        made.clone()
    }
}

/// The history of the target branches.
struct Index {
    /// Commit to target branch.
    commits: HashMap<String, usize>,
    /// Root tree to target branch and the newest commit that has it.
    trees: HashMap<String, (usize, String)>,
}

pub struct Remote {
    pub url: Url,
    pub heads: Answer,
    repo: PathBuf,
    index: OnceLock<Result<Index, String>>,
    /// Commit to the branch or tag that reaches it.
    all: OnceLock<Result<HashMap<String, String>, String>>,
}

/// How and where a commit was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub exact: bool,
    pub branch: String,
    pub commit: String,
}

type Answer = Result<Arc<Heads>, String>;

pub struct Remotes {
    bin: PathBuf,
    state: PathBuf,
    targets: Vec<String>,
    known: Mutex<HashMap<Url, Arc<OnceLock<Arc<Remote>>>>>,
    /// What each remote said when [`Remotes::recheck`] asked it, and when.
    asked: Mutex<HashMap<Url, (Instant, Answer)>>,
    /// The repositories of our own that this run has set up.
    made: Mutex<HashSet<PathBuf>>,
    /// Those that no check uses now. Kits often have bundles of the same
    /// history, and an object that is there is not written again.
    spare: Mutex<Vec<Scratch>>,
    /// How many of them this run has made.
    scratches: AtomicUsize,
    /// Holds them all.
    unpacked: Scratch,
}

/// A directory of our own in the state directory for unpacked bundles,
/// removed when it is dropped.
pub struct Scratch(PathBuf);

impl Scratch {
    /// A place for a copy of an index.
    pub fn index(&self) -> PathBuf {
        self.0.join("index")
    }

    /// Remove it, but nothing in a mount: with one below it, all of it stays
    /// until a run after the unmount.
    fn clear(&self) {
        let _ = crate::safe_walk::unlink_tree(&self.0, &mut crate::safe_walk::Allow);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Remotes {
    /// `key` names DIR, whose lock this run holds, so what an earlier run
    /// left under that name is in no use.
    pub fn new(bin: &Path, state: &Path, key: &str, targets: &[String]) -> Remotes {
        let unpacked = Scratch(state.join(format!("unpacked-{key}")));
        unpacked.clear();
        // Earlier builds kept the unpacked bundles of all runs here.
        for width in [40, 64] {
            Scratch(state.join(format!("bundles-{width}.git"))).clear();
        }
        Remotes {
            bin: bin.to_path_buf(),
            state: state.to_path_buf(),
            targets: targets.to_vec(),
            known: Mutex::default(),
            asked: Mutex::default(),
            made: Mutex::default(),
            spare: Mutex::default(),
            scratches: AtomicUsize::new(0),
            unpacked,
        }
    }

    /// A place for the unpacked bundles of one kit, for [`Remotes::reuse`]
    /// when its check ends.
    pub fn scratch(&self) -> Scratch {
        let spare = self.spare.lock().unwrap_or_else(|e| e.into_inner()).pop();
        spare.unwrap_or_else(|| {
            let n = self.scratches.fetch_add(1, Ordering::Relaxed);
            Scratch(self.unpacked.0.join(n.to_string()))
        })
    }

    /// Keep `scratch` for the next kit, unless it is over [`SCRATCH_CAP`].
    pub fn reuse(&self, scratch: Scratch) {
        let size = |width: &str| {
            let dir = scratch.0.join(width);
            if !crate::util::is_there(&dir) {
                return Some(0);
            }
            let mut c = git::local(&self.bin, &dir, &git::guards());
            c.args(["count-objects", "-v"]);
            let out = git::done(git::run(c, Input::None, git::LOCAL).ok()?, "count").ok()?;
            let out = out.text();
            let size = out.lines().find_map(|l| l.strip_prefix("size: "))?;
            size.parse::<u64>().ok()
        };
        let sizes = size("40.git").zip(size("64.git"));
        if sizes.is_some_and(|(a, b)| a + b <= SCRATCH_CAP) {
            let mut spare = self.spare.lock().unwrap_or_else(|e| e.into_inner());
            spare.push(scratch);
        }
    }

    /// The repository in `scratch` for the objects of `bundle`.
    fn bundle_repo(&self, scratch: &Scratch, bundle: &git::Bundle) -> Result<PathBuf, String> {
        let width = if bundle.sha256 { 64 } else { 40 };
        let dir = scratch.0.join(format!("{width}.git"));
        self.make_repo(&dir, width)?;
        Ok(dir)
    }

    /// The remote at `url`. The first call asks it for its heads.
    pub fn get(&self, url: &Url) -> Arc<Remote> {
        let slot = {
            let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
            known.entry(url.clone()).or_default().clone()
        };
        let remote = slot.get_or_init(|| {
            let heads = self.ask(url);
            let width = match &heads {
                Ok(h) => h.targets[0].1.len(),
                Err(_) => 40,
            };
            Arc::new(Remote {
                url: url.clone(),
                heads,
                repo: self.state.join(format!("remote-{}-{width}.git", url.key())),
                index: OnceLock::new(),
                all: OnceLock::new(),
            })
        });
        remote.clone()
    }

    /// A remote this run asked, by [`Url::key`].
    pub fn by_key(&self, key: &str) -> Option<Arc<Remote>> {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let (_, slot) = known.iter().find(|(url, _)| url.key() == key)?;
        slot.get().cloned()
    }

    fn ask(&self, url: &Url) -> Answer {
        let mut c = self.network(url, &self.state);
        c.args([
            "ls-remote",
            "--symref",
            NAME,
            "HEAD",
            "refs/heads/*",
            "refs/tags/*",
        ]);
        let out = git::done(git::run(c, Input::None, ASK)?, "ls-remote")?;
        Ok(Arc::new(Heads::parse(&out.text(), &self.targets)?))
    }

    /// Whether the target branches of `remote` still end where they did
    /// when the verdicts were made, and with `all` every branch and tag.
    /// The first call asks the remote, and a later one asks again when that
    /// answer is 10 s old. The result says whether this call asked.
    pub fn recheck(&self, remote: &Remote, all: bool) -> Result<bool, String> {
        let seen = remote.heads.as_ref().map_err(String::clone)?;
        let last = {
            let asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
            asked.get(&remote.url).cloned()
        };
        let last = last.filter(|(at, _)| at.elapsed() < RECHECK);
        let asks = last.is_none();
        let now = last.map_or_else(
            || {
                let heads = self.ask(&remote.url);
                let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
                asked.insert(remote.url.clone(), (Instant::now(), heads.clone()));
                heads
            },
            |(_, heads)| heads,
        )?;
        if now.targets != seen.targets || (all && now.refs != seen.refs) {
            return Err(format!("the heads of {} moved", remote.url.shown));
        }
        Ok(asks)
    }

    /// A git command that may use the network and the caller's own
    /// credentials. The URL reaches git through its environment, after the
    /// entries the caller set there.
    fn network(&self, url: &Url, dir: &Path) -> Command {
        let mut c = Command::new(&self.bin);
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            let places = [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_COMMON_DIR",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_NAMESPACE",
                "GIT_CURL_VERBOSE",
            ];
            if places.contains(&&*name) || name.starts_with("GIT_TRACE") {
                c.env_remove(key);
            }
        }
        let mut config = git::guards();
        let more = [
            (format!("remote.{NAME}.url"), url.connect.clone()),
            (format!("remote.{NAME}.promisor"), "true".to_string()),
            (
                format!("remote.{NAME}.partialclonefilter"),
                "tree:0".to_string(),
            ),
            ("gc.autoDetach".to_string(), "false".to_string()),
            ("maintenance.autoDetach".to_string(), "false".to_string()),
            ("credential.interactive".to_string(), "false".to_string()),
        ];
        config.pairs.extend(more);
        let set = std::env::var("GIT_CONFIG_COUNT").ok();
        let first = set
            .and_then(|n| n.trim().parse::<usize>().ok())
            .unwrap_or(0);
        for (n, (key, value)) in config.pairs.iter().enumerate() {
            c.env(format!("GIT_CONFIG_KEY_{}", first + n), key);
            c.env(format!("GIT_CONFIG_VALUE_{}", first + n), value);
        }
        let allowed = if test_local(&url.connect) {
            "file"
        } else {
            "http:https:ssh:git"
        };
        let above = self
            .state
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        c.env("GIT_CONFIG_COUNT", (first + config.pairs.len()).to_string())
            .env("GIT_ALLOW_PROTOCOL", allowed)
            .env("GIT_CEILING_DIRECTORIES", above)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .arg("--no-pager")
            .arg("-C")
            .arg(dir);
        c
    }

    fn fetch(&self, remote: &Remote, specs: &[String]) -> Result<(), String> {
        let mut c = self.network(&remote.url, &remote.repo);
        c.args([
            "fetch",
            "--quiet",
            "--prune",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
            "--filter=tree:0",
            NAME,
        ])
        .args(specs);
        git::done(git::run(c, Input::None, FETCH)?, "fetch").map(|_| ())
    }

    /// The files in the commit or tree `commit` of `remote`. The history is
    /// kept without its trees, so git fetches this one on demand.
    pub fn files(&self, remote: &Remote, commit: &str) -> Result<Files, String> {
        self.index(remote)?;
        git::files_by(self.network(&remote.url, &remote.repo), FETCH, commit)
    }

    /// Those of the commits `oids` that the target branches of `remote` have.
    pub fn commits(
        &self,
        remote: &Remote,
        oids: &[String],
    ) -> Result<HashMap<String, git::Commit>, String> {
        self.index(remote)?;
        self.ours(remote).commits(oids)
    }

    pub fn has_tree(&self, remote: &Remote, tree: &str) -> Result<bool, String> {
        Ok(self.index(remote)?.trees.contains_key(tree))
    }

    /// Fetch those of `trees` that `remote` has and the state directory does
    /// not, in one go.
    pub fn fetch_trees(&self, remote: &Remote, trees: &[String]) -> Result<(), String> {
        let index = self.index(remote)?;
        let there = trees.iter().filter(|t| index.trees.contains_key(*t));
        let there: Vec<String> = there.cloned().collect();
        let have = self.ours(remote).peel(&there)?;
        let missing = there.iter().zip(have).filter(|(_, have)| have.is_none());
        let missing: String = missing.map(|(t, _)| format!("{t}\n")).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut c = self.network(&remote.url, &remote.repo);
        c.args(["-c", "fetch.negotiationAlgorithm=noop", "fetch", "--quiet"])
            .args(["--no-tags", "--no-write-fetch-head", "--refmap="])
            .args(["--no-recurse-submodules", "--filter=blob:none"])
            .args(["--stdin", NAME]);
        git::done(git::run(c, Input::Text(missing), FETCH)?, "fetch").map(|_| ())
    }

    fn ours(&self, remote: &Remote) -> git::Repo {
        git::Repo::ours(&self.bin, remote.repo.clone(), OsString::new())
    }

    fn cached(&self, remote: &Remote) -> Command {
        self.ours(remote).command()
    }

    fn index<'a>(&self, remote: &'a Remote) -> Result<&'a Index, String> {
        let made = remote.index.get_or_init(|| self.make_index(remote));
        made.as_ref().map_err(String::clone)
    }

    fn make_index(&self, remote: &Remote) -> Result<Index, String> {
        let heads = remote.heads.as_ref().map_err(String::clone)?;
        self.make_repo(&remote.repo, heads.targets[0].1.len())?;
        let mut c = self.cached(remote);
        c.args([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/live",
        ]);
        let have = git::done(git::run(c, Input::None, git::LOCAL)?, "for-each-ref")?.text();
        let have: HashMap<&str, &str> = have.lines().filter_map(|l| l.split_once(' ')).collect();
        let specs: Vec<String> = heads
            .targets
            .iter()
            .filter(|(b, oid)| have.get(&*format!("refs/live/heads/{b}")) != Some(&&**oid))
            .map(|(b, _)| format!("+refs/heads/{b}:refs/live/heads/{b}"))
            .collect();
        if !specs.is_empty() {
            self.fetch(remote, &specs)?;
        }
        let mut index = Index {
            commits: HashMap::new(),
            trees: HashMap::new(),
        };
        for (n, (_, oid)) in heads.targets.iter().enumerate() {
            let mut revs = format!("{oid}\n");
            for (_, before) in &heads.targets[..n] {
                revs.push_str(&format!("^{before}\n"));
            }
            let mut c = self.cached(remote);
            c.args(["log", "--format=%H %T", "--stdin"]);
            let log = git::done(git::run(c, Input::Text(revs), git::LOCAL)?, "log")?.text();
            for (commit, tree) in log.lines().filter_map(|l| l.split_once(' ')) {
                index.commits.insert(commit.to_string(), n);
                let first = || (n, commit.to_string());
                index.trees.entry(tree.to_string()).or_insert_with(first);
            }
        }
        Ok(index)
    }

    /// Whether a target branch of `remote` has `commit`, or a commit with
    /// the root tree `tree`.
    pub fn confirm(
        &self,
        remote: &Remote,
        commit: &str,
        tree: Option<&str>,
    ) -> Result<Option<Match>, String> {
        let heads = remote.heads.as_ref().map_err(String::clone)?;
        let index = self.index(remote)?;
        if let Some(&n) = index.commits.get(commit) {
            return Ok(Some(Match {
                exact: true,
                branch: heads.targets[n].0.clone(),
                commit: commit.to_string(),
            }));
        }
        Ok(tree
            .and_then(|t| index.trees.get(t))
            .map(|(n, live)| Match {
                exact: false,
                branch: heads.targets[*n].0.clone(),
                commit: live.clone(),
            }))
    }

    /// Whether any branch or tag of `remote` has `commit`. Their history
    /// is fetched when none of them ends there.
    pub fn reached(&self, remote: &Remote, commit: &str) -> Result<Option<Match>, String> {
        let heads = remote.heads.as_ref().map_err(String::clone)?;
        let found = |name: &str| {
            Some(Match {
                exact: true,
                branch: name.trim_start_matches("refs/heads/").to_string(),
                commit: commit.to_string(),
            })
        };
        if let Some(name) = heads.named(commit) {
            return Ok(found(name));
        }
        self.index(remote)?;
        let all = remote.all.get_or_init(|| {
            let specs = ["heads", "tags"].map(|k| format!("+refs/{k}/*:refs/live/{k}/*"));
            self.fetch(remote, &specs)?;
            let mut c = self.cached(remote);
            c.args(["log", "--format=%H %S", "--glob=refs/live/*"]);
            let log = git::done(git::run(c, Input::None, git::LOCAL)?, "log")?.text();
            Ok(log
                .lines()
                .filter_map(|l| l.split_once(' '))
                .map(|(oid, name)| (oid.to_string(), name.replacen("refs/live/", "refs/", 1)))
                .collect())
        });
        let all = all.as_ref().map_err(String::clone)?;
        Ok(all.get(commit).and_then(|name| found(name)))
    }

    /// Whether `oid` is the tip of a branch or a tag.
    pub fn is_tip(&self, remote: &Remote, oid: &str) -> Result<Option<Match>, String> {
        let heads = remote.heads.as_ref().map_err(String::clone)?;
        Ok(heads.named(oid).map(|name| Match {
            exact: true,
            branch: name.trim_start_matches("refs/heads/").to_string(),
            commit: oid.to_string(),
        }))
    }

    fn make_repo(&self, dir: &Path, width: usize) -> Result<(), String> {
        // Held through git init, so no other thread opens a repository that
        // is half made. The first use in a run always runs it, which also
        // completes one that a killed run left behind.
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if made.contains(dir) {
            return Ok(());
        }
        let format = if width == 64 { "sha256" } else { "sha1" };
        let mut c = Command::new(&self.bin);
        git::clear(&mut c);
        c.args(["init", "--quiet", "--bare", "--template="])
            .arg(format!("--object-format={format}"))
            .arg(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C");
        git::done(git::run(c, Input::None, git::LOCAL)?, "init")?;
        made.insert(dir.to_path_buf());
        Ok(())
    }

    /// Whether the pack of the bundle at `path` can be read up to its
    /// checksum. Nothing is unpacked, so a thin pack passes.
    pub fn reads_whole(
        &self,
        scratch: &Scratch,
        path: &Path,
        bundle: &git::Bundle,
    ) -> Result<bool, String> {
        let dir = self.bundle_repo(scratch, bundle)?;
        let size = std::fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .len();
        let mut c = git::Repo::ours(&self.bin, dir, OsString::new()).command();
        c.args(["unpack-objects", "-n", "-q"]);
        let pack = Input::Part(path, bundle.pack_at, size.saturating_sub(bundle.pack_at));
        match git::run(c, pack, FETCH)?.code {
            code if code < 0 => Err("git unpack-objects was killed".to_string()),
            code => Ok(code == 0),
        }
    }

    /// Unpack the bundle at `path` into `scratch` until `enough` says that
    /// what it needs is there, or all of it was read. A pack starts with its
    /// commits, then come the trees, and the content of files is last.
    pub fn unpack(
        &self,
        scratch: &Scratch,
        path: &Path,
        bundle: &git::Bundle,
        on: &[Arc<Remote>],
        enough: &mut dyn FnMut(&git::Repo) -> Result<bool, String>,
    ) -> Result<git::Repo, String> {
        let dir = self.bundle_repo(scratch, bundle)?;
        let near = on
            .iter()
            .filter(|r| r.index.get().is_some_and(|i| i.is_ok()))
            .map(|r| r.repo.join("objects"));
        let near: OsString = std::env::join_paths(near).map_err(|e| e.to_string())?;
        let repo = git::Repo::ours(&self.bin, dir, near);
        let size = std::fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .len();
        let size = size.saturating_sub(bundle.pack_at);
        let mut part = 0;
        while !enough(&repo)? && part < size {
            part = part.saturating_mul(8).max(FIRST_PART);
            let mut c = repo.command();
            c.args(["unpack-objects", "-q", "-r"]);
            let part_of = Input::Part(path, bundle.pack_at, part.min(size));
            // A cut or a thin pack ends with an error after the objects
            // that could be read were written.
            git::run(c, part_of, FETCH)?;
        }
        Ok(repo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Result<(String, String), BadUrl> {
        Url::parse(raw).map(|u| (u.connect, u.shown))
    }

    #[test]
    fn network_urls_lose_their_user_part_where_shown() {
        for (raw, connect, shown) in [
            ("https://h/a.git", "https://h/a.git", "https://h/a.git"),
            ("https://tok@h/a", "https://h/a", "https://h/a"),
            ("ssh://git@h:22/a", "ssh://git@h:22/a", "ssh://h:22/a"),
            ("git@h:a/b.git", "git@h:a/b.git", "h:a/b.git"),
            ("HTTPS://h/a", "https://h/a", "https://h/a"),
            ("https://tok%40h/a", "https://h/a", "https://h/a"),
            ("https://tok%2540h/a", "https://h/a", "https://h/a"),
            ("ssh://git%40h:22/a", "ssh://git@h:22/a", "ssh://h:22/a"),
            ("git%40h:a/b.git", "git@h:a/b.git", "h:a/b.git"),
            ("https://h/a%40b", "https://h/a%40b", "https://h/a%40b"),
            ("git@h:a%40b/c", "git@h:a%40b/c", "h:a%40b/c"),
            ("ssh://[::1]:22/a", "ssh://[::1]:22/a", "ssh://[::1]:22/a"),
        ] {
            let want = (connect.to_string(), shown.to_string());
            assert_eq!(url(raw), Ok(want), "{raw}");
        }
    }

    #[test]
    fn a_password_or_a_local_path_is_no_remote() {
        for (raw, shown) in [
            ("https://me:pw@h/a", "https://h/a"),
            ("ssh://me:pw@h/a?x", "ssh://h/a"),
            ("https://me%3Apw@h/a", "https://h/a"),
            ("me:pw@h:a/b", "h:a"),
            ("https://me:pw%40h/a%40b", "https://h/a%40b"),
            ("https://me:p%2540w%2540h/a", "https://h/a"),
            ("https://me:p@w%40h/a", "https://h/a"),
            ("https://me%253Apw%40h/a", "https://h/a"),
            ("ssh://me%3apw%40h/a", "ssh://h/a"),
            ("me:pw%40h:a/b", "h:a"),
            ("me%3Apw@h:a/b", "h:a/b"),
        ] {
            assert_eq!(url(raw), Err(BadUrl::Password(shown.to_string())), "{raw}");
        }
        for raw in [
            "",
            "/srv/a.git",
            "../a",
            "file:///srv/a",
            "a.bundle",
            "ext::sh -c x",
            "-oProxyCommand=x:y",
            "ssh://-oProxyCommand=x/a",
            "https://h/a?token=x",
            "https://h/a b",
            "https://me:p/w@h/a",
            "https://tok%40h%2Fx/a",
            "/srv/x:y",
        ] {
            assert_eq!(url(raw), Err(BadUrl::NotNetwork), "{raw}");
        }
    }

    #[test]
    fn the_targets_are_the_default_branch_then_main_and_develop() {
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let text = format!(
            "ref: refs/heads/trunk\tHEAD\n{a}\tHEAD\n{b}\trefs/heads/develop\n\
             {c}\trefs/heads/other\n{a}\trefs/heads/trunk\n{b}\trefs/tags/v1^{{}}\n"
        );
        let heads = Heads::parse(&text, &[]).unwrap();
        let names: Vec<&str> = heads.targets.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["trunk", "develop"]);
        let heads = Heads::parse(&text, &["other".to_string()]).unwrap();
        assert_eq!(heads.targets, [("other".to_string(), c)]);
        assert!(Heads::parse(&text, &["gone".to_string()]).is_err());
    }
}
