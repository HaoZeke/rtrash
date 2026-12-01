//! `rtrash scan`: list regenerable build and cache directories.
//!
//! The walk, the kinds and the sizes are [`crate::du`]'s. Nothing is
//! moved unless `--trash` is given; listing is the default.
//! On Unix, `--trash` classifies each listed directory with
//! [`crate::safe_walk::check_tree`] before `put`. The check changes no
//! mode, and a candidate whose check reports an error stays in place.
//! On Windows, `--trash` passes every listed directory to put.
//! A mount can appear between the check and put's rename.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::du_filter::Spec;
use crate::util::{
    arg_path, err_path, format_bytes, json_escape, path_line, str_from_os_ref, term_path,
};

/// Directory names the walk never enters. A project cache inside one of
/// these (a `node_modules` under `Zotero`, a file under `.git`) is left
/// where it is.
const DEFAULT_EXCLUDE: &[&str] = &["Zotero", "pCloudDrive", ".Trash", "Trash", ".git"];

const HELP: &str = "\
Usage: {prog} [OPTION]... [DIR]...
List regenerable build and cache directories under DIR (default: the
current directory) and the disk use of each. The kinds are the ones
du --artefacts reports: cargo target, node_modules, virtualenvs,
CACHEDIR.TAG directories, and the rest of that list. A name that is
ambiguous on its own (target, venv) needs the marker du uses.
Nothing is moved unless --trash is given.

Skipped directory names: Zotero, pCloudDrive, .Trash, Trash, .git,
and any --exclude name. The walk stays on one file system unless
--no-xdev.

  -n, --dry-run             list only (the default)
      --trash               move each listed directory to the trash
      --xdev                stay on the file system of each DIR (the default)
      --no-xdev             also walk other file systems
      --exclude=NAME        skip a directory of this name (repeatable)
  -0, --zero                print a NUL after each path, and no sizes
      --json                print path, kind, disk and apparent as JSON
      --trash-dir=PATH      with --trash, put into this trash root
      --home-only           with --trash, use the home trash
      --allow-cross-device  with --trash, allow a copy onto another device
      --help                display this help and exit
      --version             output version information and exit

Exit status is 0 when the list is done, and 2 on a usage error.
A DIR that exists but cannot be listed is counted as unread and
the scan still exits 0. One such entry prints
\"1 directory could not be read under DIR\". The line says
\"directories\" when the count is not 1.
A file that cannot be stat'd is counted in that line too.
Exit status is 1 only when a DIR is missing or cannot be reached
(permission denied on a parent).
The operand itself cannot be stat'd or opened as a path.
With --trash, the exit is put's status (130 after Ctrl-C), and
at least 1 when the check rejected a candidate.
";

struct Args {
    roots: Vec<PathBuf>,
    xdev: bool,
    exclude: Vec<String>,
    json: bool,
    zero: bool,
    trash: bool,
    trash_dir: Option<PathBuf>,
    home_only: bool,
    allow_cross: bool,
}

struct Hit {
    path: PathBuf,
    kind: &'static str,
    disk: u64,
    apparent: u64,
}

fn usage_err(prog: &str, msg: &str) -> i32 {
    eprintln!("{prog}: {msg}");
    eprintln!("Try '{prog} --help' for more information.");
    2
}

fn value<'a>(prog: &str, flag: &str, args: &'a [String], i: &mut usize) -> Result<&'a str, i32> {
    let Some(v) = args.get(*i + 1) else {
        return Err(usage_err(
            prog,
            &format!("option '{flag}' requires a value"),
        ));
    };
    if v.starts_with('-') && v != "-" {
        return Err(usage_err(
            prog,
            &format!("option '{flag}' requires a value"),
        ));
    }
    *i += 1;
    Ok(v)
}

fn exclude_name(prog: &str, name: &str) -> Result<String, i32> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(usage_err(prog, "--exclude wants a directory name"));
    }
    Ok(name.to_string())
}

fn parse(prog: &str, args: &[String]) -> Result<Option<Args>, i32> {
    let mut parsed = Args {
        roots: Vec::new(),
        xdev: true,
        exclude: Vec::new(),
        json: false,
        zero: false,
        trash: false,
        trash_dir: None,
        home_only: false,
        allow_cross: false,
    };
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            parsed
                .roots
                .extend(args[i + 1..].iter().map(|s| arg_path(s)));
            break;
        }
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
            "--xdev" => parsed.xdev = true,
            "--no-xdev" => parsed.xdev = false,
            "--json" => parsed.json = true,
            "-0" | "--zero" => parsed.zero = true,
            "--home-only" => parsed.home_only = true,
            "--allow-cross-device" => parsed.allow_cross = true,
            "--exclude" => {
                let name = value(prog, "--exclude", args, &mut i)?;
                parsed.exclude.push(exclude_name(prog, name)?);
            }
            "--trash-dir" => {
                let raw = value(prog, "--trash-dir", args, &mut i)?;
                parsed.trash_dir = Some(trash_dir(prog, raw)?);
            }
            other if other.starts_with("--exclude=") => {
                parsed
                    .exclude
                    .push(exclude_name(prog, &other["--exclude=".len()..])?);
            }
            other if other.starts_with("--trash-dir=") => {
                parsed.trash_dir = Some(trash_dir(prog, &other["--trash-dir=".len()..])?);
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(usage_err(prog, &format!("unrecognized option '{other}'")));
            }
            other => parsed.roots.push(arg_path(other)),
        }
        i += 1;
    }
    if dry_run && parsed.trash {
        return Err(usage_err(
            prog,
            "--trash and --dry-run cannot be used together",
        ));
    }
    if parsed.json && parsed.zero {
        return Err(usage_err(prog, "--json and --zero cannot be used together"));
    }
    if parsed.roots.is_empty() {
        match std::env::current_dir() {
            Ok(dir) => parsed.roots.push(dir),
            Err(e) => {
                eprintln!("{prog}: {e}");
                return Err(1);
            }
        }
    }
    Ok(Some(parsed))
}

fn trash_dir(prog: &str, raw: &str) -> Result<PathBuf, i32> {
    if raw.is_empty() {
        return Err(usage_err(prog, "--trash-dir requires a path"));
    }
    Ok(arg_path(raw))
}

fn exclude_names(extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = DEFAULT_EXCLUDE.iter().map(|s| (*s).to_string()).collect();
    names.extend(extra.iter().cloned());
    names
}

fn name_excluded(path: &Path, names: &[String]) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    names.iter().any(|n| name == std::ffi::OsStr::new(n))
}

fn filter_spec(names: &[String]) -> Spec {
    Spec {
        patterns: names.iter().map(|n| format!("{n}/")).collect(),
        rsync: Vec::new(),
        exclude_caches: false,
        gitignore: false,
        regex_out: Vec::new(),
        regex_in: Vec::new(),
        base: None,
    }
}

fn listed_kind(kind: Option<&'static str>) -> Option<&'static str> {
    match kind {
        Some(kind) if !matches!(kind, "trash" | "collapsed" | "symlink") => Some(kind),
        _ => None,
    }
}

fn push_hit(
    hits: &mut Vec<Hit>,
    path: PathBuf,
    kind: Option<&'static str>,
    disk: u64,
    apparent: u64,
) {
    let Some(kind) = listed_kind(kind) else {
        return;
    };
    hits.push(Hit {
        path,
        kind,
        disk,
        apparent,
    });
}

/// Drop a directory that sits inside another hit, so a cache inside a
/// cache is trashed once, with its parent.
fn outer_only(mut hits: Vec<Hit>) -> Vec<Hit> {
    hits.sort_by(|a, b| a.path.cmp(&b.path));
    hits.dedup_by(|a, b| a.path == b.path);
    let mut kept = Vec::with_capacity(hits.len());
    for hit in hits {
        let nested = kept
            .iter()
            .any(|earlier: &Hit| hit.path.starts_with(&earlier.path));
        if !nested {
            kept.push(hit);
        }
    }
    kept
}

fn collect(prog: &str, root: &PathBuf, xdev: bool, names: &[String]) -> io::Result<Vec<Hit>> {
    let opts = crate::du::ScanOpts {
        top: usize::MAX,
        one_file_system: xdev,
        artefacts_only: true,
        no_files: true,
        filter: Some(Arc::new(filter_spec(names))),
        ..crate::du::ScanOpts::default()
    };
    let report = crate::du::scan(std::slice::from_ref(root), &opts)?;
    let mut hits = Vec::new();
    for found in report.roots {
        push_hit(
            &mut hits,
            found.path,
            found.artefact,
            found.disk,
            found.apparent,
        );
    }
    for dir in report.dirs {
        push_hit(&mut hits, dir.path, dir.artefact, dir.disk, dir.apparent);
    }
    if report.unreadable > 0 {
        let noun = if report.unreadable == 1 {
            "directory"
        } else {
            "directories"
        };
        eprintln!(
            "{prog}: {} {noun} could not be read under {}",
            report.unreadable,
            err_path(root)
        );
    }
    Ok(hits)
}

fn print_json(hits: &[Hit]) {
    let mut body = String::from("[");
    for (i, hit) in hits.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        let path = json_escape(&str_from_os_ref(hit.path.as_os_str()));
        body.push_str(&format!(
            "{{\"path\":\"{path}\",\"kind\":\"{}\",\"disk\":{},\"apparent\":{}}}",
            hit.kind, hit.disk, hit.apparent
        ));
    }
    body.push(']');
    println!("{body}");
}

fn print_hits(hits: &[Hit], json: bool, zero: bool) {
    if zero {
        let tty = crate::util::stdout_is_tty();
        let mut out = io::stdout().lock();
        for hit in hits {
            let _ = out.write_all(&path_line(&hit.path, 0, tty));
        }
        return;
    }
    if json {
        print_json(hits);
        return;
    }
    for hit in hits {
        println!(
            "{}  {}  {}",
            format_bytes(hit.disk),
            hit.kind,
            term_path(&hit.path)
        );
    }
}

fn trash_hits(prog: &str, hits: &[Hit], args: &Args) -> i32 {
    let mut put_args = vec!["-r".to_string(), "--plain".to_string()];
    if args.home_only {
        put_args.push("--home-only".to_string());
    }
    if args.allow_cross {
        put_args.push("--allow-cross-device".to_string());
    }
    if let Some(dir) = &args.trash_dir {
        put_args.push(format!("--trash-dir={}", str_from_os_ref(dir.as_os_str())));
    }
    let mut failed = false;
    let mut n = 0usize;
    for hit in hits {
        if let Err(e) = look_before_trash(&hit.path) {
            failed = true;
            eprintln!("{prog}: cannot trash '{}': {e}", err_path(&hit.path));
            continue;
        }
        put_args.push(str_from_os_ref(hit.path.as_os_str()));
        n += 1;
    }
    if n == 0 {
        return i32::from(failed);
    }
    let code = crate::put::run(prog, &put_args);
    if code == 0 {
        let noun = if n == 1 { "directory" } else { "directories" };
        eprintln!("{prog}: moved {n} {noun} to the trash");
    }
    if failed {
        code.max(1)
    } else {
        code
    }
}

#[cfg(unix)]
fn look_before_trash(path: &Path) -> io::Result<()> {
    crate::safe_walk::check_tree(path)
}

#[cfg(not(unix))]
fn look_before_trash(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub fn run(prog: &str, args: &[String]) -> i32 {
    let Some(args) = (match parse(prog, args) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    }) else {
        return 0;
    };
    let names = exclude_names(&args.exclude);
    let mut hits = Vec::new();
    for root in &args.roots {
        let abs = match crate::du::absolute(root) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("{prog}: {}: {e}", err_path(root));
                return 1;
            }
        };
        if name_excluded(&abs, &names) {
            eprintln!("{prog}: skipping {}: excluded", err_path(&abs));
            continue;
        }
        match collect(prog, &abs, args.xdev, &names) {
            Ok(found) => hits.extend(found),
            Err(e) => {
                eprintln!("{prog}: {}: {e}", err_path(&abs));
                return 1;
            }
        }
    }
    let hits = outer_only(hits);
    print_hits(&hits, args.json, args.zero);
    if args.trash && !hits.is_empty() {
        return trash_hits(prog, &hits, &args);
    }
    0
}
