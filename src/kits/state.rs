//! The state directory: the run lock and the verdicts of the last run.

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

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

/// The verdicts of one DIR: a line for each kit, reason, ref and remote.
/// Only the kits of the last run are kept, so the file stays bounded.
pub struct Cache {
    file: PathBuf,
    head: String,
    kept: HashMap<String, (String, Verdict)>,
}

impl Cache {
    /// `options` is a hash of what else the verdicts depend on.
    pub fn load(state: &Path, key: &str, options: &str, read: bool) -> Cache {
        let mut cache = Cache {
            file: state.join(format!("verdicts-{key}")),
            head: format!("rtrash kits {} {options}", env!("CARGO_PKG_VERSION")),
            kept: HashMap::new(),
        };
        if read {
            let mut text = Vec::new();
            let file = crate::util::open_regular_nofollow(&cache.file);
            let took = file.and_then(|f| f.take(FILE_CAP as u64).read_to_end(&mut text));
            if took.is_ok() {
                cache.kept = parse(&String::from_utf8_lossy(&text), &cache.head);
            }
        }
        cache
    }

    /// The verdict on the kit at `path`, when it is of `fingerprint`.
    pub fn get(&self, path: &str, fingerprint: &str) -> Option<&Verdict> {
        let (of, verdict) = self.kept.get(path)?;
        (of == fingerprint).then_some(verdict)
    }

    /// Replace the file with the verdicts of this run.
    pub fn store<'a>(
        &self,
        kits: impl Iterator<Item = (String, &'a str, &'a Verdict)>,
    ) -> io::Result<()> {
        let mut text = format!("{}\n", self.head);
        for (path, fingerprint, verdict) in kits {
            let record = record(&path, fingerprint, verdict);
            if text.len() + record.len() < FILE_CAP {
                text.push_str(&record);
            }
        }
        crate::file_replace::write_own(&self.file, text.as_bytes())
    }
}

fn record(path: &str, fingerprint: &str, v: &Verdict) -> String {
    let mut out = String::new();
    let mut line = |fields: &[&str]| {
        let fields: Vec<String> = fields.iter().map(|f| hide(f)).collect();
        out.push_str(&fields.join("\t"));
        out.push('\n');
    };
    line(&["kit", path, fingerprint]);
    for r in &v.reasons {
        line(&["reason", &r.code, &r.detail]);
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

/// Read what [`record`] wrote under the line `head`. A kit whose lines do
/// not end is dropped.
fn parse(text: &str, head: &str) -> HashMap<String, (String, Verdict)> {
    let mut kept = HashMap::new();
    let mut lines = text.lines();
    if lines.next() != Some(head) {
        return kept;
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
                v.reasons.push(Reason::new(code, *detail));
            }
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
            (["end"], Some(_)) => {
                if let Some((path, of, v)) = now.take() {
                    kept.insert(path, (of, v));
                }
            }
            _ => now = None,
        }
    }
    kept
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
    field
        .replace("%09", "\t")
        .replace("%0a", "\n")
        .replace("%0d", "\r")
        .replace("%25", "%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_reads_back_as_written() {
        let verdict = Verdict {
            reasons: vec![Reason::new("other-file", "a\tb\n%09")],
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
        let text = format!("head\n{}", record("/d/k 1", "f", &verdict));
        let kept = parse(&text, "head");
        assert_eq!(kept["/d/k 1"], ("f".to_string(), verdict));
        assert!(parse(&text, "other").is_empty());
        let cut = text.strip_suffix("end\n").unwrap();
        assert!(parse(cut, "head").is_empty());
    }
}
