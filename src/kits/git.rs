//! Runs of the git binary: each with a time limit and no terminal, and for
//! an inspected repository with nothing its config could start.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::du_git::GitConfig;

/// How long a run on local files may take.
pub const LOCAL: Duration = Duration::from_secs(120);

/// What a run reads on stdin.
pub enum Input<'a> {
    None,
    Text(String),
    /// `len` bytes of a file, from an offset on.
    Part(&'a Path, u64, u64),
}

/// A run that ended with status 0, or with one the caller expects.
pub struct Out {
    pub code: i32,
    pub out: Vec<u8>,
    pub err: String,
}

impl Out {
    pub fn text(self) -> String {
        crate::util::str_from_bytes(self.out)
    }
}

/// Run `c` and collect its output. An error says why there is none: the
/// run did not start, took longer than `limit`, or Ctrl-C ended it.
pub fn run(mut c: Command, input: Input, limit: Duration) -> Result<Out, String> {
    let limit = test_limit().unwrap_or(limit);
    let start = Instant::now();
    let piped = !matches!(input, Input::None);
    c.stdin(if piped { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    own_session(&mut c);
    let mut child = c.spawn().map_err(|e| format!("git did not start: {e}"))?;
    if let Some(mut to) = child.stdin.take() {
        match input {
            Input::None => {}
            Input::Text(text) => {
                std::thread::spawn(move || to.write_all(text.as_bytes()));
            }
            Input::Part(path, from, len) => {
                let file = fs::File::open(path).and_then(|mut f| {
                    f.seek(SeekFrom::Start(from))?;
                    Ok(f)
                });
                match file {
                    Ok(f) => {
                        std::thread::spawn(move || io::copy(&mut f.take(len), &mut to));
                    }
                    Err(e) => {
                        kill(&mut child);
                        return Err(format!("{}: {e}", path.display()));
                    }
                }
            }
        }
    }
    let (tx, rx) = mpsc::channel();
    drain(child.stdout.take(), true, &tx);
    drain(child.stderr.take(), false, &tx);
    let (mut out, mut err) = (None, None);
    while out.is_none() || err.is_none() {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((true, bytes)) => out = Some(bytes),
            Ok((false, bytes)) => err = Some(bytes),
            Err(_) => check(&mut child, start, limit)?,
        }
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                check(&mut child, start, limit)?;
                std::thread::sleep(Duration::from_micros(200));
            }
            Err(e) => return Err(format!("git: {e}")),
        }
    };
    Ok(Out {
        code: status.code().unwrap_or(-1),
        out: out.unwrap_or_default(),
        err: crate::util::str_from_bytes(err.unwrap_or_default()),
    })
}

fn test_limit() -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let ms = std::env::var("RTRASH_TEST_KITS_LIMIT_MS").ok()?;
    ms.parse().ok().map(Duration::from_millis)
}

fn drain(from: Option<impl Read + Send + 'static>, out: bool, tx: &mpsc::Sender<(bool, Vec<u8>)>) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut from) = from {
            let _ = from.read_to_end(&mut bytes);
        }
        let _ = tx.send((out, bytes));
    });
}

fn check(child: &mut Child, start: Instant, limit: Duration) -> Result<(), String> {
    if start.elapsed() >= limit {
        kill(child);
        return Err(format!("git took more than {} s", limit.as_secs_f64()));
    }
    #[cfg(unix)]
    if crate::interrupt::requested() {
        kill(child);
        return Err("stopped by Ctrl-C".to_string());
    }
    Ok(())
}

/// A session of its own takes the terminal away, so ssh and credential
/// helpers cannot ask on it, and lets a kill reach every child.
#[cfg(unix)]
fn own_session(c: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid(2) is async-signal-safe and touches no memory.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn own_session(_c: &mut Command) {}

fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill(2) on the session the child leads; it is not
        // reaped yet, so its id is still its own.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Remove every `GIT_*` variable but the one that says where git keeps its
/// own programs.
pub fn clear(c: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("GIT_") && name != "GIT_EXEC_PATH" {
            c.env_remove(key);
        }
    }
}

/// Config that du_git sets for each probe, and what would let git take a
/// changed file for an unchanged one.
pub fn guards() -> GitConfig {
    let mut config = GitConfig::fixed();
    for (key, value) in [
        ("core.untrackedCache", "false"),
        ("core.checkStat", "default"),
        ("core.trustctime", "true"),
        ("log.mailmap", "false"),
    ] {
        config.pairs.push((key.to_string(), value.to_string()));
    }
    config
}

/// A git command on `git_dir` that writes nothing, takes no lock, uses no
/// network and never looks for a repository by itself.
pub fn local(bin: &Path, git_dir: &Path, config: &GitConfig) -> Command {
    let mut c = Command::new(bin);
    clear(&mut c);
    c.arg("--no-pager")
        .arg("-C")
        .arg(git_dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("LC_ALL", "C");
    config.apply(&mut c);
    c
}

/// A commit, or another object, after its tags are peeled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peeled {
    pub oid: String,
    pub kind: String,
    /// The root tree of a commit.
    pub tree: Option<String>,
}

/// What a patch file is compared with.
#[derive(Debug, Clone)]
pub struct Commit {
    pub tree: String,
    /// The first parent.
    pub parent: Option<String>,
    pub subject: String,
    pub message: String,
}

/// The object id of each path in a tree.
pub type Files = HashMap<String, String>;

/// One git directory, with the config guards for it.
pub struct Repo {
    bin: PathBuf,
    pub dir: PathBuf,
    config: GitConfig,
    /// Object directories it reads from beside its own.
    near: OsString,
    /// The keys of its own config files, in lower case but for the names
    /// inside, with their values.
    pub own: Vec<(String, String)>,
}

impl Repo {
    pub fn open(bin: &Path, dir: &Path) -> Result<Repo, String> {
        let mut c = local(bin, dir, &guards());
        c.args(["config", "--null", "--show-scope", "--list"]);
        let out = done(run(c, Input::None, LOCAL)?, "config")?;
        let mut config = guards();
        let mut own = Vec::new();
        let text = out.text();
        let mut fields = text.split('\0');
        while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            if starts_program(key) {
                config.pairs.push((key.to_string(), String::new()));
            }
            if matches!(scope, "local" | "worktree") {
                own.push((key.to_string(), value.to_string()));
            }
        }
        Ok(Repo {
            bin: bin.to_path_buf(),
            dir: dir.to_path_buf(),
            config,
            near: OsString::new(),
            own,
        })
    }

    pub fn value(&self, key: &str) -> Option<&str> {
        let mut found = self.own.iter().rev().filter(|(k, _)| k == key);
        found.next().map(|(_, v)| v.as_str())
    }

    /// A repository of our own in the state directory, which also reads the
    /// object directories `near`.
    pub fn ours(bin: &Path, dir: PathBuf, near: OsString) -> Repo {
        Repo {
            bin: bin.to_path_buf(),
            dir,
            config: guards(),
            near,
            own: Vec::new(),
        }
    }

    pub fn command(&self) -> Command {
        let mut c = local(&self.bin, &self.dir, &self.config);
        if !self.near.is_empty() {
            c.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.near);
        }
        c
    }

    pub fn git(&self, args: &[&str], input: Input) -> Result<Out, String> {
        let mut c = self.command();
        c.args(args);
        done(run(c, input, LOCAL)?, args[0])
    }

    /// Run in the work tree `work`, with its index.
    pub fn in_work_tree(&self, work: &Path, args: &[&str]) -> Result<Out, String> {
        let mut c = self.work_tree_command(work);
        c.args(args);
        done(run(c, Input::None, LOCAL)?, args[0])
    }

    fn work_tree_command(&self, work: &Path) -> Command {
        let mut c = local(&self.bin, work, &self.config);
        c.env("GIT_DIR", &self.dir).env("GIT_WORK_TREE", work);
        c
    }

    /// [`Repo::in_work_tree`] with a copy of the index, at `copy`, that is
    /// older than each file. Git then trusts no time in it and compares the
    /// content of each tracked file.
    fn in_work_tree_by_content(
        &self,
        work: &Path,
        args: &[&str],
        copy: &Path,
        limit: Duration,
    ) -> Result<Out, String> {
        let mut c = self.work_tree_command(work);
        for ending in self.line_endings(work)? {
            c.arg("-c").arg(ending);
        }
        c.args(args);
        let copied = self.copy_index(copy);
        if matches!(copied, Ok(true)) {
            c.env("GIT_INDEX_FILE", copy);
        }
        let out = copied
            .map_err(|e| format!("the index was not copied: {e}"))
            .and_then(|_| run(c, Input::None, limit));
        let _ = fs::remove_file(copy);
        done(out?, args[0])
    }

    /// The config that content is compared with, as `-c` takes it. Git for
    /// Windows sets `core.autocrlf` in the system config, which [`local`]
    /// leaves out.
    fn line_endings(&self, work: &Path) -> Result<Vec<String>, String> {
        let mut c = self.work_tree_command(work);
        c.env_remove("GIT_CONFIG_NOSYSTEM");
        c.args(["config", "--null", "--get-regexp"]);
        c.arg(r"^core\.(autocrlf|eol)$");
        let mut out = run(c, Input::None, LOCAL)?;
        // No such key.
        if out.code == 1 {
            out.code = 0;
        }
        let text = done(out, "config")?.text();
        let entries = text.split('\0').filter(|e| !e.is_empty());
        Ok(entries.map(|e| e.replacen('\n', "=", 1)).collect())
    }

    /// Copy the index to `to`, dated before every file. `false` when there is
    /// no index.
    fn copy_index(&self, to: &Path) -> io::Result<bool> {
        let mut from = match crate::util::open_regular_nofollow(&self.dir.join("index")) {
            Ok(f) => f,
            Err(e) if crate::util::is_missing(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut copy = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        io::copy(&mut from, &mut copy)?;
        // Git takes the second 0 for no date.
        let date = UNIX_EPOCH + Duration::from_secs(1);
        copy.set_modified(date)?;
        if copy.metadata()?.modified()? != date {
            return Err(io::Error::other("the copy does not keep its date"));
        }
        Ok(true)
    }

    /// The commit or object each name leads to, `None` where the
    /// repository does not have it. The tree of a commit comes from the
    /// commit alone, so the tree need not be there.
    pub fn peel(&self, names: &[String]) -> Result<Vec<Option<Peeled>>, String> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let ask: String = names.iter().map(|n| format!("{n}^{{}}\n")).collect();
        let check = ["cat-file", "--batch-check=%(objectname) %(objecttype)"];
        let out = self.git(&check, Input::Text(ask))?.text();
        let mut found: Vec<Option<Peeled>> = out
            .lines()
            .map(|l| {
                let (oid, kind) = l.rsplit_once(' ').filter(|(oid, _)| is_oid(oid))?;
                Some(Peeled {
                    oid: oid.to_string(),
                    kind: kind.to_string(),
                    tree: None,
                })
            })
            .collect();
        if found.len() != names.len() {
            return Err("git cat-file gave a short answer".to_string());
        }
        let mut commits: Vec<&mut Peeled> = found
            .iter_mut()
            .flatten()
            .filter(|p| p.kind == "commit")
            .collect();
        if commits.is_empty() {
            return Ok(found);
        }
        let ask: String = commits.iter().map(|p| format!("{}\n", p.oid)).collect();
        let log = ["log", "--no-walk", "--format=%H %T", "--stdin"];
        let out = self.git(&log, Input::Text(ask))?.text();
        let trees: HashMap<&str, &str> = out.lines().filter_map(|l| l.split_once(' ')).collect();
        for p in &mut commits {
            p.tree = trees.get(&*p.oid).map(|t| t.to_string());
            if p.tree.is_none() {
                return Err(format!("git log left out {}", p.oid));
            }
        }
        Ok(found)
    }

    /// The parents of each of the commits `names`, as the commit itself has
    /// them. `git log` leaves out those at the edge of a shallow clone.
    pub fn parents(&self, names: &[String]) -> Result<Vec<Vec<String>>, String> {
        let ask: String = names.iter().map(|n| format!("{n}^{{commit}}\n")).collect();
        let out = self.git(&["cat-file", "--batch"], Input::Text(ask))?.out;
        let mut rest = &out[..];
        let mut found = Vec::new();
        for name in names {
            let read = commit_parents(&mut rest);
            found.push(read.ok_or_else(|| format!("the parents of {name} cannot be read"))?);
        }
        Ok(found)
    }

    /// Those of the commits `oids` that the repository has.
    pub fn commits(&self, oids: &[String]) -> Result<HashMap<String, Commit>, String> {
        let there = self.peel(oids)?;
        let ask: String = there
            .iter()
            .flatten()
            .filter(|p| p.kind == "commit")
            .map(|p| format!("{}\n", p.oid))
            .collect();
        if ask.is_empty() {
            return Ok(HashMap::new());
        }
        let form = "--format=%H%n%T%n%P%n%s%n%B";
        let log = ["log", "--no-walk", "-z", form, "--stdin"];
        let out = self.git(&log, Input::Text(ask))?.text();
        let commit = |text: &str| {
            let mut fields = text.splitn(5, '\n');
            let mut next = || fields.next().map(str::to_string);
            let (oid, tree, parents) = (next()?, next()?, next()?);
            let first = parents.split(' ').next().filter(|p| is_oid(p));
            let commit = Commit {
                tree,
                parent: first.map(str::to_string),
                subject: next()?,
                message: next()?,
            };
            is_oid(&oid).then_some((oid, commit))
        };
        Ok(out.split('\0').filter_map(commit).collect())
    }
}

/// The parents in the first commit of `text`, which `git cat-file --batch`
/// wrote, and `text` moved on to the next one.
fn commit_parents(text: &mut &[u8]) -> Option<Vec<String>> {
    let end = text.iter().position(|&b| b == b'\n')?;
    let first = std::str::from_utf8(&text[..end]).ok()?;
    let size: usize = first.split_once(" commit ")?.1.parse().ok()?;
    let body = text.get(end + 1..)?.get(..size)?;
    *text = text.get(end + size + 2..)?;
    // The header ends at the first empty line, and the message follows.
    let header = body.split(|&b| b == b'\n').take_while(|l| !l.is_empty());
    let parents = header.filter_map(|l| l.strip_prefix(b"parent "));
    parents
        .map(|p| String::from_utf8(p.to_vec()).ok().filter(|p| is_oid(p)))
        .collect()
}

/// Whether config key `key` names a program that a status could run.
fn starts_program(key: &str) -> bool {
    let Some((section, last)) = key.split_once('.').zip(key.rsplit_once('.')) else {
        return false;
    };
    match section.0 {
        "filter" => matches!(last.1, "clean" | "smudge" | "process"),
        "diff" => matches!(last.1, "command" | "textconv"),
        _ => false,
    }
}

/// `out` when it ended well, else what it said, in one line.
pub fn done(out: Out, what: &str) -> Result<Out, String> {
    if out.code == 0 {
        return Ok(out);
    }
    Err(format!("git {what}: {}", said(&out.err, out.code)))
}

/// The last lines git wrote, without the user part of any URL in them.
pub fn said(err: &str, code: i32) -> String {
    let lines: Vec<&str> = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return format!("exit status {code}");
    }
    let from = lines.len().saturating_sub(3);
    without_users(&lines[from..].join("; "))
}

/// `text` with everything up to the last `@` of each word removed.
fn without_users(text: &str) -> String {
    let edge = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>' | '(' | ')');
    text.split_inclusive(edge)
        .map(|word| word.rsplit_once('@').map_or(word, |(_, rest)| rest))
        .collect()
}

pub fn is_oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The heads of a bundle file and where its pack starts.
#[derive(Debug, PartialEq, Eq)]
pub struct Bundle {
    pub heads: Vec<(String, String)>,
    pub pack_at: u64,
    pub sha256: bool,
}

/// The most the header of a bundle may take.
const HEADER_CAP: usize = 16 << 20;

impl Bundle {
    pub fn read(path: &Path) -> Result<Bundle, String> {
        let file = crate::util::open_regular_nofollow(path).map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        file.take(HEADER_CAP as u64)
            .read_to_end(&mut head)
            .map_err(|e| e.to_string())?;
        Bundle::parse(&head)
    }

    fn parse(bytes: &[u8]) -> Result<Bundle, String> {
        let end = bytes
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or("no end of the bundle header")?;
        let text = String::from_utf8_lossy(&bytes[..end]);
        let mut lines = text.split('\n');
        let v3 = match lines.next() {
            Some("# v2 git bundle") => false,
            Some("# v3 git bundle") => true,
            _ => return Err("not a v2 or v3 git bundle".to_string()),
        };
        let mut bundle = Bundle {
            heads: Vec::new(),
            pack_at: end as u64 + 2,
            sha256: false,
        };
        for line in lines {
            if let Some(cap) = line.strip_prefix('@').filter(|_| v3) {
                match cap {
                    "object-format=sha1" => {}
                    "object-format=sha256" => bundle.sha256 = true,
                    cap if cap.starts_with("filter=") => {}
                    cap => return Err(format!("unknown bundle capability '{cap}'")),
                }
                continue;
            }
            let needed = line.strip_prefix('-');
            let (oid, name) = needed
                .unwrap_or(line)
                .split_once(' ')
                .unwrap_or((needed.unwrap_or(line), ""));
            if !is_oid(oid) || (oid.len() == 64) != bundle.sha256 {
                return Err(format!(
                    "a bundle header line that names no object: '{line}'"
                ));
            }
            if needed.is_none() {
                bundle.heads.push((oid.to_string(), name.to_string()));
            }
        }
        if bundle.heads.is_empty() {
            return Err("a bundle with no heads".to_string());
        }
        if !bytes[end + 2..].starts_with(b"PACK") {
            return Err("a bundle with no pack".to_string());
        }
        Ok(bundle)
    }
}

/// One entry of `git status --porcelain=v2 -z`.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Tracked(String),
    Untracked(String),
    Ignored(String),
}

/// What git status says of `work`. With `reads`, a place for a copy of the
/// index and a time limit, it reads each tracked file and trusts no time.
pub fn status(
    repo: &Repo,
    work: &Path,
    reads: Option<(&Path, Duration)>,
) -> Result<Vec<Change>, String> {
    let args = [
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--ignored=matching",
        "--ignore-submodules=dirty",
        "--no-renames",
    ];
    let out = match reads {
        None => repo.in_work_tree(work, &args)?,
        Some((copy, limit)) => repo.in_work_tree_by_content(work, &args, copy, limit)?,
    };
    if !out.err.trim().is_empty() {
        return Err(format!("git status: {}", said(&out.err, 0)));
    }
    Ok(out
        .text()
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| match l.split_at(l.len().min(2)) {
            ("? ", path) => Change::Untracked(path.to_string()),
            ("! ", path) => Change::Ignored(path.to_string()),
            ("u ", rest) => {
                Change::Tracked(rest.splitn(10, ' ').last().unwrap_or(rest).to_string())
            }
            (_, rest) => Change::Tracked(rest.splitn(8, ' ').last().unwrap_or(rest).to_string()),
        })
        .collect())
}

/// The files in the tree of `commit`, which may be a tree itself.
pub fn files(repo: &Repo, commit: &str) -> Result<Files, String> {
    files_by(repo.command(), LOCAL, commit)
}

/// [`files`] through `c`, a git command that names a repository.
pub fn files_by(mut c: Command, limit: Duration, commit: &str) -> Result<Files, String> {
    c.args(["ls-tree", "-r", "-z", "--full-tree", commit]);
    let out = done(run(c, Input::None, limit)?, "ls-tree")?.text();
    let file = |line: &str| {
        let (what, path) = line.split_once('\t')?;
        Some((path.to_string(), what.rsplit(' ').next()?.to_string()))
    };
    Ok(out.split('\0').filter_map(file).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_loses_its_user_part() {
        for (said, want) in [
            (
                "fatal: unable to access 'https://me:tok@h.example/x/': 403",
                "fatal: unable to access 'h.example/x/': 403",
            ),
            (
                "git@github.com: Permission denied (publickey).",
                "github.com: Permission denied (publickey).",
            ),
            ("a@b@c d", "c d"),
            ("nothing here", "nothing here"),
        ] {
            assert_eq!(without_users(said), want);
        }
    }

    #[test]
    fn bundle_headers_of_both_versions_parse() {
        let (a, b) = ("a".repeat(40), "b".repeat(64));
        let v2 = format!("# v2 git bundle\n-{a} base\n{a} refs/heads/x\n\nPACK..");
        let got = Bundle::parse(v2.as_bytes()).unwrap();
        assert_eq!(got.heads, [(a.clone(), "refs/heads/x".to_string())]);
        assert_eq!(got.pack_at as usize, v2.find("PACK").unwrap());
        let v3 = format!("# v3 git bundle\n@object-format=sha256\n{b} HEAD\n\nPACK..");
        assert!(Bundle::parse(v3.as_bytes()).unwrap().sha256);
        for bad in [
            format!("# v4 git bundle\n{a} HEAD\n\nPACK"),
            format!("# v3 git bundle\n@new=1\n{a} HEAD\n\nPACK"),
            format!("# v2 git bundle\n{a} HEAD\n"),
            format!("# v2 git bundle\n-{a} base\n\nPACK"),
            format!("# v2 git bundle\n{a} HEAD\n\n"),
            format!("# v2 git bundle\n{b} HEAD\n\nPACK"),
            "# v2 git bundle\nzz HEAD\n\nPACK".to_string(),
        ] {
            assert!(Bundle::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_parents_of_a_commit_come_from_its_header() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let body = format!(
            "tree {a}\nparent {a}\nparent {b}\nauthor x\ngpgsig y\n parent {b}\n\n\
             subject\n\nparent {b}\n"
        );
        let root = format!("tree {a}\nauthor x\n\nparent {b}\n");
        let entry = |body: &str| format!("{a} commit {}\n{body}\n", body.len());
        let text = [entry(&body), entry(&root)].concat();
        let mut rest = text.as_bytes();
        assert_eq!(commit_parents(&mut rest), Some(vec![a.clone(), b]));
        assert_eq!(commit_parents(&mut rest), Some(vec![]));
        assert_eq!(commit_parents(&mut rest), None);
        for bad in [format!("{a} missing\n"), format!("{a} tag 3\nabc\n")] {
            assert_eq!(commit_parents(&mut bad.as_bytes()), None, "{bad}");
        }
        let cut = &text.as_bytes()[..body.len()];
        assert_eq!(commit_parents(&mut &cut[..]), None);
    }

    /// `core.trustctime=false` stands for Git for Windows, whose ctime is the
    /// creation time.
    #[cfg(unix)]
    #[test]
    fn status_can_read_each_file_whatever_its_times_are() {
        let git = Path::new("git");
        if !Command::new(git)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            crate::test_skip::skip("git is not on PATH; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rtrash-kits-status-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (main, linked) = (dir.join("main"), dir.join("linked"));
        fs::create_dir_all(&main).unwrap();
        let ask = |work: &Path, args: &[&str]| {
            let mut c = Command::new(git);
            clear(&mut c);
            for who in ["AUTHOR", "COMMITTER"] {
                c.env(format!("GIT_{who}_NAME"), "Kit Test")
                    .env(format!("GIT_{who}_EMAIL"), "kit@test.invalid");
            }
            c.env("GIT_CONFIG_NOSYSTEM", "1").arg("-C").arg(work);
            let out = c.args(args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{args:?}: {err}");
        };
        let date = |path: &Path, secs: u64| {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        const OLD: u64 = 1_000_000_000;
        ask(&main, &["init", "-q", "-b", "main"]);
        ask(&main, &["config", "core.autocrlf", "true"]);
        for name in ["a", "b"] {
            fs::write(main.join(name), "one\r\n").unwrap();
        }
        ask(&main, &["add", "."]);
        ask(&main, &["commit", "-q", "-m", "one"]);
        let to = linked.to_str().unwrap();
        ask(&main, &["worktree", "add", "-q", "--detach", to]);
        let copy = dir.join("own").join("index");
        let changed = |work: &Path, git_dir: &Path, reads: bool| {
            let mut repo = Repo::open(git, git_dir).unwrap();
            repo.config
                .pairs
                .push(("core.trustctime".to_string(), "false".to_string()));
            let reads = reads.then_some((&*copy, LOCAL));
            let found = status(&repo, work, reads).unwrap();
            assert!(!crate::util::is_there(&copy));
            found
        };
        let git_dirs = [main.join(".git"), main.join(".git/worktrees/linked")];
        for (work, git_dir) in [&main, &linked].into_iter().zip(&git_dirs) {
            date(&work.join("a"), OLD);
            date(&work.join("b"), 0);
            ask(work, &["update-index", "--split-index", "--refresh"]);
            let index = fs::read(git_dir.join("index")).unwrap();
            assert_eq!(changed(work, git_dir, true), []);
            for (name, secs) in [("a", OLD), ("b", 0)] {
                fs::write(work.join(name), "two\r\n").unwrap();
                date(&work.join(name), secs);
            }
            assert_eq!(changed(work, git_dir, false), []);
            // A file of the first second of 1970 is never read.
            let a = Change::Tracked("a".to_string());
            assert_eq!(changed(work, git_dir, true), [a]);
            assert_eq!(fs::read(git_dir.join("index")).unwrap(), index);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys_that_start_a_program_are_told_apart() {
        for key in ["filter.a.b.clean", "filter.lfs.process", "diff.x.textconv"] {
            assert!(starts_program(key), "{key}");
        }
        for key in ["filter.lfs.required", "core.bare", "diff.renames", "clean"] {
            assert!(!starts_program(key), "{key}");
        }
    }
}
