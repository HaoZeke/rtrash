// musl's malloc takes a global lock; mimalloc keeps the parallel walk fast.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "tui")]
use rtrash::tui_binds;
use rtrash::{
    config, du, empty, finder, list, put, reap, restore, rm, scan, setup, status, trash_stats,
    undo, who,
};

const HELP: &str = "\
Usage: rtrash <COMMAND> [ARGS]...
Fast trash tool: FreeDesktop on Linux; on macOS the Finder Trash with Put
Back (RTRASH_MACOS_TRASH=freedesktop for the FreeDesktop home trash);
Windows uses the system Recycle Bin. rm-compatible put interface.

Commands:
  put [OPTION]... FILE...     move files to the trash (accepts rm(1) flags)
  empty [OPTION]... [DAYS]    purge trashed items, optionally older than DAYS
  list [OPTION]...            list trashed items
  status [OPTION]...          item count and reclaimable size summary
  trash-stats [OPTION]...     per-trash size, inodes, oldest and largest items
  du [OPTION]... [PATH]...    find the largest directories and files to trash
  restore [OPTION]... [PATH]  restore a trashed item
  undo [OPTION]... [BATCH]    restore everything the last (or BATCH) put run trashed
  rm PATTERN...               permanently delete matching trash entries
  who [OPTION]... PATH...     list the live processes holding PATH
  reap [OPTION]... [DIR]...   trash stale temp entries no live process holds
  scan [OPTION]... [DIR]...   list build and cache directories; trash with --trash
  kits [OPTION]... DIR        report which staged git kits a live remote has
  finder put|list|restore     macOS Finder Trash with Put Back
  wsl list|restore|rm|empty   the Windows Recycle Bin from inside WSL
  config [--path|--default]   show the config file and the settings it makes
  setup [OPTION]...           install multi-call links, completions, man page
  keys [OPTION]...            show/sample TUI keybind config (customizable)
  completions SHELL           print embedded shell completion script
  man                         print embedded man(1) page to stdout

Multi-call: a symlink or hardlink named rm or trash-put runs `put`;
trash-empty runs `empty`; trash-list runs `list`; trash-restore runs
`restore`; trash-rm runs selective permanent delete. Anything else
(e.g. `rtrash -rf dir`) falls through to `put`.

Most suite commands accept --home-only (home trash only) and
--trash-dir=PATH (repeatable pin).

After cargo install, run:  rtrash setup

  -h, --help     display this help and exit
  -V, --version  output version information and exit
";

/// A reader that closes early, as `| head` or `| grep -q` do, ends rtrash
/// quietly, as it ends coreutils. print! and println! panic when stdout
/// is a closed pipe; that panic exits without a message instead, with the
/// status a shell gives a process killed by SIGPIPE (141) on Unix.
/// SIGPIPE itself stays ignored, so a write to a child that quit early
/// (git check-ignore) still fails softly.
fn quiet_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        // EPIPE on Unix; ERROR_NO_DATA and ERROR_BROKEN_PIPE on Windows.
        let broken = ["os error 32)", "os error 232)", "os error 109)"]
            .iter()
            .any(|e| msg.contains(e));
        if msg.starts_with("failed printing to std") && broken {
            finish(if cfg!(unix) { 141 } else { 1 });
        }
        default(info);
    }));
}

fn main() {
    quiet_broken_pipe();
    // args() panics on a name that is not UTF-8; carry its bytes instead.
    let args: Vec<String> = std::env::args_os().map(rtrash::util::str_from_os).collect();
    let argv0 = std::path::Path::new(args.first().map(String::as_str).unwrap_or("rtrash"))
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rtrash".to_string());
    // On Windows a copy named trash-put.exe runs as trash-put. Names
    // there ignore case, so TRASH-PUT.exe runs as trash-put too.
    #[cfg(windows)]
    let argv0 = rtrash::util::windows_argv0(&argv0);
    let mut rest = &args[1..];
    // The trash-cli names take trash-cli's command line as well.
    let joined;
    if argv0.starts_with("trash-") {
        if let Some(code) = rtrash::compat::print_completion(&argv0, rest) {
            finish(code);
        }
        joined = rtrash::compat::join_values(rest);
        rest = &joined;
    }

    // RTRASH_NO_PERMANENT stops the commands that delete for good before
    // they start; under them every removal still passes its gate.
    if let Some(code) = rtrash::permanent_guard::refuse_command(&argv0, rest) {
        finish(code);
    }

    // One name for every message of this invocation, including a hold
    // warning printed before the command's own line.
    let prog = rtrash::util::command_prog(&argv0, rest.first().map(String::as_str));
    let code = match argv0.as_str() {
        "trash-empty" => empty::run(&prog, rest),
        "trash-list" => list::run(&prog, rest),
        "trash-restore" => restore::run(&prog, rest),
        "trash-rm" => rm::run(&prog, rest),
        // trash-cli exits 74 (EX_IOERR) when a file could not be trashed.
        "trash-put" => match put::run(&prog, rest) {
            1 => 74,
            c => c,
        },
        "rm" | "trash" => put::run(&prog, rest),
        // Subcommands name themselves in usage lines and messages
        // (`rtrash du --help`), so a hint points at the right help.
        _ => match rest.first().map(String::as_str) {
            Some("put") => put::run(&prog, &rest[1..]),
            Some("empty") => empty::run(&prog, &rest[1..]),
            Some("list") => list::run(&prog, &rest[1..]),
            Some("status") => status::run(&prog, &rest[1..]),
            Some("trash-stats") => trash_stats::run(&prog, &rest[1..]),
            Some("du") => du::run(&prog, &rest[1..]),
            Some("restore") => restore::run(&prog, &rest[1..]),
            Some("rm") => rm::run(&prog, &rest[1..]),
            Some("undo") => undo::run(&prog, &rest[1..]),
            Some("who") => who::run(&prog, &rest[1..]),
            Some("reap") => reap::run(&prog, &rest[1..]),
            Some("scan") => scan::run(&prog, &rest[1..]),
            #[cfg(unix)]
            Some("kits") => rtrash::kits::run(&prog, &rest[1..]),
            #[cfg(not(unix))]
            Some("kits") => {
                eprintln!("{prog}: not available on Windows");
                1
            }
            Some("finder") => finder::run(&prog, &rest[1..]),
            #[cfg(unix)]
            Some("wsl") => rtrash::wsl_bin::run(&prog, &rest[1..]),
            #[cfg(not(unix))]
            Some("wsl") => {
                eprintln!(
                    "{}",
                    rtrash::util::wsl_unavailable(&argv0, rest.first().map(String::as_str))
                );
                1
            }
            Some("config") => config::run(&prog, &rest[1..]),
            Some("setup") => setup::run(&prog, &rest[1..]),
            #[cfg(feature = "tui")]
            Some("keys") => tui_binds::run_cli(&prog, &rest[1..]),
            #[cfg(not(feature = "tui"))]
            Some("keys") => {
                eprintln!("{prog}: keys requires the TUI feature");
                1
            }
            Some("completions") => setup::run(&prog, &rest[1..]),
            Some("man") => setup::run(&prog, &rest[1..]),
            Some("-h") | Some("--help") | Some("help") | None => {
                print!("{HELP}");
                i32::from(rest.is_empty())
            }
            Some("-V") | Some("--version") => {
                println!("rtrash {}", rtrash::version());
                0
            }
            // rm-style direct invocation: `rtrash -rf dir`, `rtrash file`.
            Some(_) => put::run(&prog, rest),
        },
    };
    finish(code);
}

/// Leave the process. On Unix the quarantine directory is dropped first:
/// `process::exit` does not run destructors, so an empty one would stay.
fn finish(code: i32) -> ! {
    #[cfg(unix)]
    rtrash::drm::release();
    std::process::exit(code);
}
