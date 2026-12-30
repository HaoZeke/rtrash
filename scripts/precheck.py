#!/usr/bin/env python3
"""Cheap pre-push checks for rtrash that need no cargo build.

Each check mirrors a mistake that cost a CI round (see the agent rule table
in AGENTS.md). Run from the repo root:

    python3 scripts/precheck.py            # whole tree
    python3 scripts/precheck.py --no-fmt   # skip the cargo fmt step
    python3 scripts/precheck.py --base origin/main   # also diff-aware checks, codespell
    python3 scripts/precheck.py --commit-msg FILE    # the commit-msg hook only

When cargo fmt works (a toolchain with rustfmt), it also runs
`cargo fmt --all --check`, which formats in memory and builds nothing.

Exit 1 on any error. Warnings print but do not fail.
"""
import fnmatch, re, shutil, subprocess, sys
from pathlib import Path
from collections import defaultdict

ROOT = Path(__file__).resolve().parent.parent
SUBS = ["put", "empty", "list", "status", "trash-stats", "du", "restore",
        "undo", "rm", "who", "reap", "scan", "kits", "finder", "wsl", "config"]
SRC = {s: f"src/{s.replace('-', '_')}.rs" for s in SUBS}
MULTI = [("trash-put", "put"), ("trash-empty", "empty"), ("trash-list", "list"),
         ("trash-restore", "restore"), ("trash-rm", "rm")]
errors, warnings = [], []


def read(rel):
    return (ROOT / rel).read_text(encoding="utf-8")


def help_text(sub):
    """The Unix HELP const of the module that runs SUB, as printed."""
    body = read(SRC[sub])
    m = re.search(r'(?m)^const HELP: &str = "\\\n(.*?)(?<!\\)";', body, re.S)
    if not m:
        if sub != "wsl":  # wsl prints a cfg-dependent help; the cargo test covers it
            warnings.append(f"no HELP const in {SRC[sub]}; completion check skipped")
        return ""
    return m.group(1).replace("\\n\\\n", "\n").replace("\\\n", "").replace('\\"', '"')


def help_long_opts(sub):
    opts = set()
    for line in help_text(sub).splitlines():
        if not line.startswith(" "):
            continue
        rest = line.lstrip()
        if len(rest) > 4 and rest.startswith("-") and rest[2] == ",":
            rest = rest[3:].lstrip()
        if rest.startswith("--"):
            name = re.match(r"[A-Za-z0-9-]*", rest[2:]).group(0)
            if name:
                opts.add(name)
    return sorted(opts)


def array_block(script, name):
    out, inside = [], False
    for line in script.splitlines():
        if not inside:
            inside = line.lstrip().startswith(f"{name}=(")
            continue
        if line.strip() == ")":
            return "\n".join(out)
        out.append(line)
    return None


def fish_lines(script, sub):
    in_loop = sub in ("list", "status")
    return "\n".join(l for l in script.splitlines()
                     if f"string match -q {sub}'" in l
                     or (sub == "put" and "$put_cond" in l)
                     or (in_loop and 'string match -q $sub"' in l))


def fish_multicall_lines(script, name):
    if name == "trash-put":
        out, inside = [], False
        for line in script.splitlines():
            if line.startswith("for cmd in trash-put"):
                inside = True
            elif inside and line.strip() == "end":
                break
            elif inside:
                out.append(line)
        return "\n".join(out)
    return "\n".join(l for l in script.splitlines() if l.startswith(f"complete -c {name} "))


def fish_has(lines, opt):
    for l in lines.split("\n"):
        w = l.split(" -d ")[0].split()
        if any(f"{a} {b}" == f"-l {opt}" for a, b in zip(w, w[1:])):
            return True
    return False


def nu_block(script, name):
    out, inside = [], False
    for line in script.splitlines():
        if not inside:
            inside = line == f'export extern "{name}" ['
            continue
        if line == "]":
            return "\n".join(out)
        out.append(line)
    return None


def check_completions():
    bash, zsh = read("completions/rtrash.bash"), read("completions/_rtrash")
    fish, nu = read("completions/rtrash.fish"), read("completions/rtrash.nu")
    pwsh, elv = read("completions/rtrash.ps1"), read("completions/rtrash.elv")
    man = read("man/rtrash.1") if (ROOT / "man/rtrash.1").exists() else ""
    opts = {s: help_long_opts(s) for s in SUBS}
    for sub in SUBS:
        u = sub.replace("-", "_")
        b, z = array_block(bash, f"_rtrash_{u}_opts"), array_block(zsh, f"{u}_opts")
        f = fish_lines(fish, sub)
        for o in opts[sub]:
            flag = f"--{o}"
            if b is not None and not any(w.rstrip("=") == flag for w in b.split()):
                errors.append(f"bash: --{o} of `rtrash {sub}` missing from _rtrash_{u}_opts in completions/rtrash.bash")
            if z is not None and flag not in z:
                errors.append(f"zsh: --{o} of `rtrash {sub}` missing from {u}_opts in completions/_rtrash")
            if o not in ("help", "version") and not fish_has(f, o):
                errors.append(f"fish: `complete ... -l {o}` missing for `rtrash {sub}` in completions/rtrash.fish")
            for name, txt in (("pwsh", pwsh), ("elvish", elv)):
                if flag not in txt:
                    errors.append(f"{name}: {flag} (rtrash {sub}) appears nowhere in completions/rtrash.{ 'ps1' if name=='pwsh' else 'elv'}")
            if man and flag not in man.replace("\\-", "-"):
                errors.append(f"man: {flag} (rtrash {sub}) not documented in man/rtrash.1")
    for name, sub in [(f"rtrash {s}", s) for s in SUBS] + MULTI:
        blk = nu_block(nu, name)
        if blk is None:
            continue
        for o in opts[sub]:
            words = {re.match(r"[A-Za-z0-9-]*", l.lstrip()).group(0) for l in blk.splitlines()}
            if f"--{o}" not in words:
                errors.append(f'nu: --{o} missing from extern "{name}" in completions/rtrash.nu')
    for name, sub in MULTI:
        lines = fish_multicall_lines(fish, name)
        for o in opts[sub]:
            if not fish_has(lines, o):
                errors.append(f"fish: `complete -c {name} -l {o}` missing (multicall of `rtrash {sub}`) in completions/rtrash.fish")


def check_test_tags():
    """Two tests that build a temp tree with the same literal tag share a dir."""
    pat = re.compile(r'\b(Tree::new|tmpdir|scratch|temp_tree|TestDir::new)\(\s*"([^"]+)"')
    for path in sorted((ROOT / "tests").glob("*.rs")):
        seen = defaultdict(list)
        for i, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for m in pat.finditer(line):
                seen[(m.group(1), m.group(2))].append(i)
        for (ctor, tag), lines in seen.items():
            if len(lines) > 1:
                errors.append(f"{path.relative_to(ROOT)}:{lines[1]}: {ctor}(\"{tag}\") also used at line {lines[0]}; "
                              "tests run in parallel and share the temp dir, pick a unique tag")


# Hand-built temp paths in tests/ (pid + name) as of the scratch_dir
# helper. New tests take tests/common::scratch_dir; this only shrinks.
PID_PATHS = {"cli.rs": 6, "completions_parity.rs": 3, "reflink_fs.rs": 1,
             "trash_hostile.rs": 1, "tui_logic.rs": 2, "windows_completions.rs": 1,
             "windows_mount.rs": 17, "windows_names.rs": 11, "windows_process.rs": 3,
             "windows_space.rs": 12, "wsl_route.rs": 1}


def check_pid_paths():
    for path in sorted((ROOT / "tests").glob("*.rs")):
        n = path.read_text(encoding="utf-8").count("process::id()")
        allowed = PID_PATHS.get(path.name, 0)
        if n > allowed:
            errors.append(f"tests/{path.name}: {n} uses of process::id() (allowed {allowed}); "
                          "build scratch paths with common::scratch_dir(prefix, tag) from tests/common/mod.rs")
        elif n < allowed:
            warnings.append(f"tests/{path.name}: process::id() count fell to {n}; lower PID_PATHS in scripts/precheck.py")


# A sleep of a second or more in tests/ is a guess at the whole-second
# trash clock; common::next_trash_second waits for the real tick.
LONG_SLEEP = re.compile(r"sleep\(\s*(?:std::time::)?Duration::from_(?:secs|millis\((\d[\d_]*)\))")


def check_long_sleeps():
    for path in sorted((ROOT / "tests").glob("*.rs")):
        for i, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for m in LONG_SLEEP.finditer(line):
                ms = m.group(1)
                if ms is None or int(ms.replace("_", "")) >= 1000:
                    errors.append(f"tests/{path.name}:{i}: a sleep of a second or more; trash times are "
                                  "whole seconds, so call common::next_trash_second() between puts")


# A loop on the system clock in tests/ waits for the wrong clock: a
# Finder item's date is its change time, stamped by the file system's
# clock, which trails the system clock (round 208). common::next_trash_second
# waits on both.
CLOCK_WAIT = re.compile(r"\bwhile\b[^{]*(?:epoch_secs\(\)|SystemTime::now\(\))")


def check_clock_waits():
    for path in sorted((ROOT / "tests").glob("*.rs")):
        for i, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if CLOCK_WAIT.search(line):
                errors.append(f"tests/{path.name}:{i}: a loop that waits on the system clock; call "
                              "common::next_trash_second(), which also waits on the file system's clock")


# An assert that a test finished within a few seconds of wall time fails
# on a loaded runner: next_trash_second_waits_for_a_later_second asserted
# under 1.5 s and a busy macOS runner went past it (round 215). Assert the
# behaviour instead (count the polls through a seam), and keep a time
# bound only as a hang guard of HANG_GUARD_MS or more.
HANG_GUARD_MS = 5000
TIGHT_ELAPSED = re.compile(
    r"\bassert!\([^;]*?\belapsed\(\)(?:\.as_(secs|millis)\(\))?\s*<=?\s*"
    r"(?:(?:std::time::)?Duration::from_(secs|millis)\(\s*(\d[\d_]*)\s*\)|(\d[\d_]*)\b)")


def check_tight_elapsed():
    for path in sorted((ROOT / "tests").glob("*.rs")):
        text = path.read_text(encoding="utf-8")
        for m in TIGHT_ELAPSED.finditer(text):
            unit = m.group(2) or m.group(1) or "secs"
            n = int((m.group(3) or m.group(4)).replace("_", ""))
            ms = n * 1000 if unit == "secs" else n
            if ms < HANG_GUARD_MS:
                line = text.count("\n", 0, text.index("elapsed()", m.start())) + 1
                errors.append(f"tests/{path.name}:{line}: asserts elapsed() under {ms} ms, which a loaded runner "
                              f"can exceed; assert the behaviour, or keep a hang guard of {HANG_GUARD_MS} ms or more")


IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
RAW_OPEN = re.compile(r'(#*)"')


def rust_code(s, strings=False):
    """Rust source with its comments gone and its char literals written
    as `' '`. String literals become `""` unless `strings` keeps them.
    Every newline stays, so line numbers hold. One pass, left to right:
    a '"' char literal, a lifetime, a raw string and a nested block
    comment each end where Rust ends them (round 221; the regexes this
    replaces lost step after a '"' and blanked code as string)."""
    out, i, n = [], 0, len(s)
    lines_in = lambda t: "\n" * t.count("\n")
    while i < n:
        c = s[i]
        if c == "/" and s.startswith("//", i):
            j = s.find("\n", i)
            i = n if j < 0 else j
        elif c == "/" and s.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if s.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif s.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(" " + lines_in(s[i:j]))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and s[j] != '"':
                j += 2 if s[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(s[i:j] if strings else '""' + lines_in(s[i:j]))
            i = j
        elif c == "'":
            if s.startswith("\\", i + 1):
                j = s.find("'", i + 3)  # past the escaped char, so '\'' ends right
                j = n if j < 0 else j + 1
            elif i + 2 < n and s[i + 2] == "'" and s[i + 1] != "\n":
                j = i + 3
            else:
                out.append(c)  # a lifetime or a loop label
                i += 1
                continue
            out.append("' '")
            i = j
        elif c == "_" or c.isalpha():
            m = IDENT.match(s, i)
            if not m:  # a non-ASCII letter: not an identifier start Rust cares about here
                out.append(c)
                i += 1
                continue
            word, j = m.group(0), m.end()
            raw = RAW_OPEN.match(s, j) if word in ("r", "br", "cr") else None
            if raw:
                close = '"' + raw.group(1)
                k = s.find(close, raw.end())
                k = n if k < 0 else k + len(close)
                out.append(s[i:k] if strings else word + '""' + lines_in(s[i:k]))
                i = k
            else:
                out.append(word)  # b"..", c"..", b'.' go on as a string or char
                i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


# Known cases the shared blanker must get right; check_rust_code runs them
# before any rule that reads its output.
RUST_CODE_CASES = [
    ("let q = '\"'; let v = \"x\"; fn after() {}",
     "let q = ' '; let v = \"\"; fn after() {}"),
    ("w.replace('\"', \"\\\\\\\"\")\nfn after() {}",  # src/reap_timer.rs hid launchd_plist
     "w.replace(' ', \"\")\nfn after() {}"),
    ("s.replace('\\'', r\"'\\''\"); fn after() {}", "s.replace(' ', r\"\"); fn after() {}"),
    ("x.push('\\\\'); fn after() {}", "x.push(' '); fn after() {}"),
    ("b'\"' => out.push(b'\"'), b\"a\\\"b\" fn after", "b' ' => out.push(b' '), b\"\" fn after"),
    ("fn f<'a>(x: &'a str) -> &'a str { 'outer: loop {} }",
     "fn f<'a>(x: &'a str) -> &'a str { 'outer: loop {} }"),
    ("r#\"a \" // b\"# fn after", "r\"\" fn after"),
    ("a /* x /* y */ z */ b // c\nfn after", "a   b \nfn after"),
    ("\"one\ntwo\" fn after", "\"\"\n fn after"),
    ("'\\u{1F600}' fn after", "' ' fn after"),
]


def check_rust_code():
    for src, want in RUST_CODE_CASES:
        got = rust_code(src)
        if got != want:
            errors.append(f"scripts/precheck.py: rust_code({src!r}) gave {got!r}, not {want!r}; "
                          "the source blanker the checks share is broken")



MUSL_DEPRECATED = re.compile(r"\blibc::(time_t|suseconds_t)\b")


def check_musl_aliases():
    """libc deprecates the `time_t` and `suseconds_t` aliases on musl,
    since musl 1.2 widened both to 64 bits, so naming either fails musl
    clippy under -D warnings (round 225: src/info.rs). Write `as _` and
    let the libc call or struct field give the width."""
    for top in ("src", "tests"):
        for path in sorted((ROOT / top).rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            text = rust_code(path.read_text(encoding="utf-8"))
            for m in MUSL_DEPRECATED.finditer(text):
                line = text.count("\n", 0, m.start()) + 1
                errors.append(f"{rel}:{line}: names libc::{m.group(1)}, which libc deprecates on musl; "
                              "cast with `as _` so the call or field gives the width")

# libc functions whose listed parameters (0-based) are `*const`: a
# `&mut x` there trips clippy::unnecessary_mut_passed, and clippy does not
# run on the box (round 228: `&mut ws` into openpty's winsize). Add a
# function here when code starts passing it a pointer; check the libc
# source for each parameter's mutability, not only that the function
# exists.
LIBC_CONST_PARAMS = {
    "openpty": {3, 4},
    "forkpty": {2, 3},
    "sigaction": {1},
    "pthread_sigmask": {1},
    "sigprocmask": {1},
    "tcsetattr": {2},
    "setrlimit": {1},
    "utimensat": {2},
    "futimens": {1},
    "nanosleep": {0},
    "openat": {1},
    "fstatat": {1},
    "renameat": {1, 3},
    "renameatx_np": {1, 3},
    "linkat": {1, 3},
    "chmod": {0},
    "unlinkat": {1},
    "readlink": {0},
    "lstat": {0},
    "mkdirat": {1},
    "fchmodat": {1},
}
LIBC_CALL = re.compile(r"\blibc::(\w+)\s*\(")


def call_args(text, start):
    """The top-level arguments of the call whose `(` ends at `start`."""
    args, depth, cur, i = [], 1, "", start
    while i < len(text) and depth:
        ch = text[i]
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
            if not depth:
                break
        if ch == "," and depth == 1:
            args.append(cur)
            cur = ""
        else:
            cur += ch
        i += 1
    args.append(cur)
    return [a.strip() for a in args]


def check_libc_const_args():
    """A `*const` libc parameter takes `&x`, not `&mut x`."""
    for top in ("src", "tests"):
        for path in sorted((ROOT / top).rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            text = rust_code(path.read_text(encoding="utf-8"))
            for m in LIBC_CALL.finditer(text):
                const = LIBC_CONST_PARAMS.get(m.group(1))
                if not const:
                    continue
                for k, arg in enumerate(call_args(text, m.end())):
                    if k in const and re.match(r"&\s*mut\b", arg):
                        line = text.count("\n", 0, m.start()) + 1
                        errors.append(f"{rel}:{line}: passes `{arg}` to libc::{m.group(1)} parameter {k}, "
                                      "which is *const; pass `&x` (clippy::unnecessary_mut_passed)")


# Calls that write file bytes in the cross-device copy (round 230).
COPY_WRITE = re.compile(r"\bio::copy\(|\.write_all_at\(|\bfs::copy\(")


def check_copy_progress():
    """Each write in the trashdir copy counts its bytes with
    `interrupt::copied` on the same line or the two after, so the
    explorer's progress line sees every copy path."""
    path = ROOT / "src" / "trashdir.rs"
    text = rust_code(path.read_text(encoding="utf-8"))
    cut = re.search(r"#\[cfg\(test\)\]\s*mod tests\b", text)
    lines = text[:cut.start() if cut else len(text)].split("\n")
    for k, line in enumerate(lines):
        if COPY_WRITE.search(line) and not any("interrupt::copied" in l for l in lines[k:k + 3]):
            errors.append(f"src/trashdir.rs:{k + 1}: a copy write without interrupt::copied after it; "
                          "count the bytes so the explorer's progress line moves")


def check_fn_params(limit=7):
    """clippy::too_many_arguments fires above 7 parameters (self excluded)."""
    sig = re.compile(r"\bfn\s+(\w+)\s*(<[^>{]*>)?\s*\(")
    for path in sorted((ROOT / "src").rglob("*.rs")) + sorted((ROOT / "tests").glob("*.rs")):
        text = rust_code(path.read_text(encoding="utf-8"))
        for m in sig.finditer(text):
            depth, i, start = 1, m.end(), m.end()
            while depth and i < len(text):
                depth += {"(": 1, ")": -1, "<": 0}.get(text[i], 0)
                i += 1
            args, d, cur = [], 0, ""
            for ch in text[start:i - 1]:
                if ch in "(<[{":
                    d += 1
                elif ch in ")>]}":
                    d -= 1
                if ch == "," and d == 0:
                    args.append(cur); cur = ""
                else:
                    cur += ch
            args.append(cur)
            args = [a.strip() for a in args if a.strip() and not re.fullmatch(r"&?('\w+\s+)?(mut\s+)?self", a.strip())]
            if len(args) > limit:
                before = text[:m.start()]
                allowed = "too_many_arguments" in before[-300:]
                if not allowed:
                    line = before.count("\n") + 1
                    errors.append(f"{path.relative_to(ROOT)}:{line}: fn {m.group(1)} takes {len(args)} parameters "
                                  f"(clippy limit {limit}); group the options in a struct (see finder::ListShape)")


def check_long_lines(base):
    """rustfmt rewraps lines over 100 columns; flag added ones so the push is fmt-clean."""
    if not base:
        return
    diff = subprocess.run(["git", "diff", "-U0", base, "--", "*.rs"], cwd=ROOT,
                          capture_output=True, text=True).stdout
    f = None
    for line in diff.splitlines():
        if line.startswith("+++ "):
            f = line[6:]
        elif line.startswith("+") and len(line) - 1 > 100:
            warnings.append(f"{f}: added line of {len(line) - 1} columns; rustfmt will rewrap it")


# A struct that gains a field breaks every literal and pattern of it that
# names its fields one by one and has no `..`. The box cannot compile, and
# round 260 sent a RowCtx field that broke two literals in tui-only tests.
STRUCT_DEF = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?struct\s+(\w+)(?:<[^{;()]*>)?\s*\{")
TYPE_BEFORE = re.compile(r"(?:\bstruct|\bimpl|\bfor|\benum|->)\s*"
                         r"(?:&(?:'\w+\s+)?(?:mut\s+)?)?(?:[\w:]*::)?$")
FIELD_DEF = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:(?!:)")
STRUCT_FIELD_CASES = [
    ("plain", "struct A {\n    x: u8,\n    pub y: Vec<u8>,\n}\n", {"A": {"x", "y"}}),
    ("generic", "pub(crate) struct B<'a> {\n    /// doc: not a field\n    z: &'a str,\n}\n",
     {"B": {"z"}}),
    ("nested", "struct C {\n    f: fn(a: u8),\n    g: Option<D>,\n}\n", {"C": {"f", "g"}}),
    ("tuple", "struct T(u8);\nstruct U;\n", {}),
    ("twice", "struct E {\n    a: u8,\n}\nmod m {\n    struct E {\n        b: u8,\n    }\n}\n",
     {"E": None}),
]
LITERAL_DRIFT_CASES = [
    ("listed", "let c = Ctx {\n    a: 1,\n    b,\n};\n", []),
    ("missing", "let c = Ctx {\n    a: 1,\n};\n", [1]),
    ("filled", "let c = Ctx {\n    a: 1,\n    ..Ctx::plain()\n};\n", []),
    ("pattern rest", "let Ctx { a, .. } = c;\n", []),
    ("pattern", "let &Ctx { a } = c;\n", [1]),
    ("path", "x(m::Ctx { a: S { b: 1 } });\n", [1]),
    ("declarations", "struct Ctx {\n    a: u8,\n}\nimpl Ctx {\n}\nimpl T for Ctx {\n}\n"
     "fn f() -> Ctx {\n    g()\n}\n", []),
    ("comment", "// Ctx { a } here\n", []),
    ("ref return", "fn f(&self) -> &Ctx {\n    &self.c\n}\nfn g(&mut self) -> &'a mut Ctx {\n"
     "    &mut self.c\n}\n", []),
    ("other name", "let c = MyCtx {\n    a: 1,\n};\n", []),
]


def brace_body(text, open_at):
    """The text between the `{` at `open_at` and its match, with nested
    braces and their contents left out."""
    depth, out = 0, []
    for c in text[open_at:]:
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                break
        elif depth == 1:
            out.append(c)
    return "".join(out)


def struct_fields(text):
    """{name: field names} of the structs with braces in `text`; a name
    defined twice maps to None, as the literals cannot be told apart."""
    out = {}
    for m in STRUCT_DEF.finditer(text):
        fields = set(FIELD_DEF.findall(brace_body(text, m.end() - 1)))
        out[m.group(1)] = None if m.group(1) in out else fields
    return out


def literal_drift_lines(text, name, fields):
    """1-based lines of `name { ... }` literals or patterns that name their
    fields one by one, with no `..`, and leave out one of `fields`."""
    hits = []
    for m in re.finditer(rf"(?<![\w])(?:\w+::)*{name}\s*\{{", text):
        head = text[text.rfind("\n", 0, m.start()) + 1:m.start()]
        if head.lstrip().startswith("//") or TYPE_BEFORE.search(head):
            continue
        body = brace_body(text, m.end() - 1)
        if ".." in body:
            continue
        if any(not re.search(rf"(?<![\w.]){f}\b", body) for f in fields):
            hits.append(text.count("\n", 0, m.start()) + 1)
    return hits


def check_struct_field_drift(base):
    """For each struct in src that gains fields in the range, every literal
    or pattern of it in src or tests names the new fields or has a `..`.
    The box cannot compile, so this catches what cargo would refuse
    (E0063, E0027). STRUCT_FIELD_CASES and LITERAL_DRIFT_CASES test it."""
    for what, text, want in STRUCT_FIELD_CASES:
        if struct_fields(text) != want:
            errors.append(f"scripts/precheck.py: struct_fields gets STRUCT_FIELD_CASES '{what}' "
                          "wrong; the field-drift check is broken")
    for what, text, want in LITERAL_DRIFT_CASES:
        if literal_drift_lines(text, "Ctx", {"a", "b"}) != want:
            errors.append(f"scripts/precheck.py: literal_drift_lines gets LITERAL_DRIFT_CASES "
                          f"'{what}' wrong; the field-drift check is broken")
    if not base:
        return
    changed = subprocess.run(["git", "diff", "--name-only", base, "--", "src"], cwd=ROOT,
                             capture_output=True, text=True).stdout.split()
    files = sorted((ROOT / "src").rglob("*.rs")) + sorted((ROOT / "tests").rglob("*.rs"))
    texts = {p.relative_to(ROOT).as_posix(): p.read_text(encoding="utf-8") for p in files}
    now = {}
    for rel, text in texts.items():
        if rel.startswith("src/"):
            for name, fields in struct_fields(text).items():
                now[name] = None if name in now else fields
    added = {}
    for rel in changed:
        if not rel.endswith(".rs") or rel not in texts:
            continue
        old = subprocess.run(["git", "show", f"{base}:{rel}"], cwd=ROOT,
                             capture_output=True, text=True)
        if old.returncode != 0:
            continue
        for name, fields in struct_fields(old.stdout).items():
            if fields is not None and now.get(name) and now[name] - fields:
                added[name] = now[name] - fields
    for name, new in sorted(added.items()):
        for rel, text in texts.items():
            for line in literal_drift_lines(text, name, new):
                errors.append(f"{rel}:{line}: {name} gained {', '.join(sorted(new))} in this range, "
                              "but this literal or pattern names neither it nor a `..`; cargo "
                              "would refuse it (E0063 or E0027)")



FN_DEF = re.compile(r"\bfn\s+(\w+)\s*(?:<[^>{]*>)?\s*\(")


def fn_arities(text):
    """{name: parameter counts} of the fns in `text` that take no self,
    read from code that rust_code has cleaned. A name defined on two cfg
    branches maps to the counts of both."""
    out = {}
    for m in FN_DEF.finditer(text):
        params = [a for a in call_args(text, m.end()) if a]
        if not (params and re.fullmatch(r"&?('\w+\s+)?(mut\s+)?self(\s*:.*)?", params[0], re.S)):
            out.setdefault(m.group(1), set()).add(len(params))
    return out


def arity_call_lines(text, name, counts):
    """(line, args) of each call of free fn `name` in cleaned `text` whose
    argument count is in none of `counts`. A method call (`.name(`) and the
    definition (`fn name(`) are not calls of it."""
    # A closure or Fn parameter of that name shadows the fn in its file.
    if re.search(rf"\blet\s+(mut\s+)?{name}\s*=\s*(move\s*)?\||\b{name}\s*:\s*&?\s*(dyn|impl)\s+Fn",
                 text):
        return []
    hits = []
    for m in re.finditer(rf"(?<![\w.]){name}\s*(?:::<[^>()]*>)?\s*\(", text):
        head = text[max(0, m.start() - 80):m.start()]
        # `fn name(` defines it; `Type::name(` may be a method with self.
        if re.search(r"\bfn\s+$", head) or re.search(r"\b[A-Z]\w*(<[^<>]*>)?::$", head):
            continue
        args = call_args(text, m.end())
        if args and not args[-1]:
            args = args[:-1]
        if len(args) not in counts:
            hits.append((text.count("\n", 0, m.start()) + 1, len(args)))
    return hits


CALL_ARITY_CASES = [
    ("same", "fn f(a: u8, b: u8) {}\nfn g() { f(1, 2); }\n", []),
    ("missed", "fn f(a: u8, b: u8) {}\nfn g() { m::f(1); }\n", [(2, 1)]),
    ("method", "fn f(a: u8, b: u8) {}\nfn g() { x.f(1); }\n", []),
    ("nested", "fn f(a: u8, b: u8) {}\nfn g() { f(h(1, 2), [3, 4],); }\n", []),
    ("type path", "fn g() { Item::f(&x, 1, 2); }\n", []),
    ("closure", "fn g() { let f = |a| a; f(1); }\n", []),
]


def check_call_arity(base):
    """For each free fn whose parameter count changes in its own file in
    the range, every call of its name in src or tests, on every cfg
    branch, passes a count that some fn of that name takes now. The box
    cannot compile; round 270 changed plat::bytes to take a path and
    missed one of its three callers (E0061 on every target). Calls are
    matched by name only, so a call is flagged only when no fn of that
    name in the tree takes its count. CALL_ARITY_CASES test it."""
    for what, text, want in CALL_ARITY_CASES:
        if arity_call_lines(text, "f", {2}) != want:
            errors.append(f"scripts/precheck.py: arity_call_lines gets CALL_ARITY_CASES '{what}' "
                          "wrong; the call-arity check is broken")
    if not base:
        return
    old = base_rust_files(base)
    if old is None:
        return
    files = sorted((ROOT / "src").rglob("*.rs")) + sorted((ROOT / "tests").rglob("*.rs"))
    texts = {p.relative_to(ROOT).as_posix(): rust_code(p.read_text(encoding="utf-8"))
             for p in files}
    now = {rel: fn_arities(text) for rel, text in texts.items()}
    # A fn whose own file gives it a new count is changed; the calls of
    # its name then need a count that some fn of that name takes now.
    changed = set()
    for rel, text in old.items():
        if rel in now:
            for name, free in fn_arities(rust_code(text)).items():
                new = now[rel].get(name, set())
                if new and free != new:
                    changed.add(name)
    takes = {}
    for arities in now.values():
        for name, counts in arities.items():
            takes.setdefault(name, set()).update(counts)
    for name in sorted(changed):
        for rel, text in texts.items():
            for line, got in arity_call_lines(text, name, takes[name]):
                want = " or ".join(str(n) for n in sorted(takes[name]))
                errors.append(f"{rel}:{line}: {name} changed its parameters in this range and "
                              f"takes {want} argument(s), but this call passes {got}; cargo "
                              "would refuse it (E0061)")


# A conventional-commit prefix: `feat(du): ...`, `fix: ...`, `ci!: ...`.
# Subjects here are plain sentences that start with a capital (round 209).
TYPED_SUBJECT = re.compile(r"^[a-z][a-z0-9-]*(?:\([^)]*\))?!?:\s")


def subject_error(subject):
    if TYPED_SUBJECT.match(subject):
        return (f"commit subject '{subject}' starts with a type prefix; write a plain "
                "sentence instead, as in 'Read zstd-compressed ncdu exports in du -f'")
    return None


def check_commit_subjects(base):
    """Every commit after BASE has a plain-sentence subject."""
    if not base:
        return
    log = subprocess.run(["git", "log", "--no-merges", "--format=%s", f"{base}..HEAD"],
                         cwd=ROOT, capture_output=True, text=True)
    if log.returncode != 0:
        warnings.append(f"git log {base}..HEAD failed; commit subjects not checked")
        return
    for subject in log.stdout.splitlines():
        e = subject_error(subject)
        if e:
            errors.append(e)


def commit_msg_hook(path):
    """`--commit-msg FILE`, the prek commit-msg hook: check the subject of
    the message git is about to commit, skipping its comment lines."""
    text = Path(path).read_text(encoding="utf-8", errors="replace")
    lines = (l for l in text.splitlines() if not l.startswith("#"))
    e = subject_error(next((l for l in lines if l.strip()), ""))
    if e:
        print("error:", e)
        return 1
    return 0


def codespell_hook():
    """The codespell version, arguments and the global exclude that
    prek.toml gives the pre-commit hook, or None when there is no hook."""
    import tomllib
    cfg = tomllib.loads((ROOT / "prek.toml").read_text(encoding="utf-8"))
    exclude = re.compile(cfg.get("exclude", r"(?!)"))
    for repo in cfg.get("repos", []):
        for hook in repo.get("hooks", []) if "codespell" in str(repo.get("repo", "")) else []:
            if hook.get("id") == "codespell":
                return str(repo.get("rev", "")).lstrip("v"), hook.get("args", []), exclude
    return None


def check_codespell(base):
    """Under `--base`, codespell on the files changed since BASE, with the
    version and arguments of the pre-commit hook in prek.toml (round 233:
    the hook flagged a word in a test after every box check had passed).
    codespell comes from PATH, or at the hook's version through uvx; with
    neither, or when it cannot start, a note says nothing was checked."""
    if not base:
        return
    hook = codespell_hook()
    if hook is None:
        errors.append("precheck codespell check found no codespell hook in prek.toml; "
                      "the rule needs updating")
        return
    rev, args, exclude = hook
    skips = [g for a in args if a.startswith("--skip=") for g in a[len("--skip="):].split(",")]
    git = lambda *a: subprocess.run(["git", *a], cwd=ROOT, capture_output=True,
                                    text=True).stdout.splitlines()
    names = set(git("diff", "--name-only", "--diff-filter=ACMR", base))
    names |= set(git("ls-files", "--others", "--exclude-standard"))
    files = sorted(n for n in names if (ROOT / n).is_file() and not exclude.search(n)
                   and not any(fnmatch.fnmatch(n, g) or fnmatch.fnmatch(Path(n).name, g)
                               for g in skips))
    if not files:
        return
    if shutil.which("codespell"):
        cmd = ["codespell"]
    elif shutil.which("uvx"):
        cmd = ["uvx", f"codespell=={rev}" if rev else "codespell"]
    else:
        print("note: codespell and uvx not found; codespell check skipped (pre-commit still runs it)")
        return
    try:
        r = subprocess.run(cmd + args + ["--", *files], cwd=ROOT, capture_output=True,
                           text=True, timeout=600)
    except (OSError, subprocess.TimeoutExpired) as e:
        print(f"note: codespell did not run ({e}); codespell check skipped")
        return
    found = [l.strip() for l in r.stdout.splitlines() if "==>" in l]
    for line in found:
        errors.append(f"codespell: {line}; fix the word, or add it to the hook's -L list "
                      "in prek.toml when it is a real name")
    if r.returncode != 0 and not found:
        print(f"note: codespell did not run (exit {r.returncode}): "
              f"{(r.stderr or r.stdout).strip()[:300]}")


# Each string literal in Rust source, comments skipped: a raw string
# (r"..", r#".."#, br"..") or a plain one (b".." keeps its b as code).
LITERAL = re.compile(r'(?<!\w)b?r(#*)"(.*?)"\1|"((?:\\.|[^"\\])*)"', re.S)
FORMAT_ARG = re.compile(r"\{[^{}]*\}")


def rust_literals(text):
    """(line, body) of each string literal in `text`."""
    code = rust_code(text, strings=True)
    for m in LITERAL.finditer(code):
        body = m.group(2) if m.group(2) is not None else m.group(3)
        yield code.count("\n", 0, m.start()) + 1, body


def literal_parts(body):
    """The fixed text of a literal: a format string splits at each `{..}`,
    so `"{n} could not be listed"` gives `" could not be listed"`."""
    return [s for s in FORMAT_ARG.split(body) if s]


def split_literals(rel, text):
    """(product, test) literals of one file, each as (where, body). All of
    tests/ is test code; in src, the `#[cfg(test)]` modules are."""
    tests = None if rel.startswith("tests/") else test_mod_lines(text.splitlines())
    product, test = [], []
    for line, body in rust_literals(text):
        side = test if tests is None or line - 1 in tests else product
        side.append((f"{rel}:{line}", body))
    return product, test


def stale_literals(base_product, head_product, test_lits):
    """The test literals that only gone product text could match: each is
    part of a string src had at the base and part of none it has now. A
    string that moved, or that lives on inside another, is not gone."""
    head = {p for _, b in head_product for p in literal_parts(b)}
    gone = {p for _, b in base_product for p in literal_parts(b)} - head
    if not gone:
        return []
    gone_text, head_text = "\0".join(sorted(gone)), "\0".join(sorted(head))
    return [(where, part) for where, body in test_lits for part in literal_parts(body)
            if len(part) >= 6 and re.search(r"[A-Za-z]{3}", part)
            and part in gone_text and part not in head_text]


# Known cases for stale_literals: (src at the base, src now, test strings,
# the parts it must report). Round 237 moved a writer and got 73 warnings
# for "rtrash" and "snapshot", which other src strings still held.
STALE_CASES = [
    # A message moved to another file: the same string is still in src.
    (["could not be listed"], ["could not be listed"], ["could not be listed"], []),
    # A dropped fallback name lives on inside a longer message.
    (["snapshot", "an older snapshot or a gdu export"], ["an older snapshot or a gdu export"],
     ["snapshot"], []),
    # A test string longer than the gone one asserts something else.
    (["rtrash"], [], ["rtrash du"], []),
    # A reworded message the test still asserts, matched through formats.
    (["{n} records could not be listed"], ["{n} records were skipped"],
     ["could not be listed", "{} records were skipped"], ["could not be listed"]),
    # Only fixed text counts: a test that names the argument alone is fine.
    (["cannot scan {path}: {e}"], ["cannot read {path}: {e}"], ["{path}"], []),
]


def check_stale_cases():
    for base, head, tests, want in STALE_CASES:
        lit = lambda xs: [("case", x) for x in xs]
        got = [part for _, part in stale_literals(lit(base), lit(head), lit(tests))]
        if got != want:
            errors.append(f"scripts/precheck.py: stale_literals({base!r}, {head!r}, {tests!r}) "
                          f"gave {got!r}, not {want!r}; the stale-string check is broken")


# A diff hunk can add lines between an unchanged outer attribute and the
# item it was on. The new lines then take the attribute, and that item
# loses it. Round 240 put a new test under an existing
# `#[cfg(all(unix, feature = "tui"))]`, and the old test, now built
# everywhere, failed to find pick_rows on Windows and without features.
HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")


def attr_depth(text):
    """How many `[` stay open at the end of `text` (strings and comments
    are not told apart, which attributes rarely need)."""
    return text.count("[") - text.count("]")


def harmless_run(run):
    """Added lines that leave the item below with its attributes: only
    attributes, comments and blank lines."""
    depth = 0
    for text in run:
        t = text.strip()
        if depth > 0:
            depth += attr_depth(t)
            continue
        if not t or t.startswith("//"):
            continue
        if t.startswith("#[") and not t.startswith("#!["):
            depth = attr_depth(t)
            continue
        return False
    return True


def split_attribute_hits(diff, mutant=None):
    """(file, line, attribute) for each run of added lines that a diff
    puts between an unchanged outer attribute and its item. A run of
    attributes or comments alone is fine, and so is a run that ends with
    the very attributes above it: git drew a correct insertion one item
    early. `mutant` breaks one rule on purpose, for the self-test."""
    opens = ("#[", "#![") if mutant == "inner" else ("#[",)
    hits = []
    path, line = None, 0
    stack, opened, depth = [], [], 0
    run, run_stack = [], []

    def flush():
        nonlocal run, run_stack
        if run and run_stack:
            attrs = [t.strip() for _, t in run_stack if t.strip()]
            tail = [t.strip() for t in run if t.strip()][-len(attrs):]
            shifted = mutant != "no-shift" and tail == attrs
            harmless = mutant != "any-run" and harmless_run(run)
            if not shifted and not harmless:
                at, text = next((n, t) for n, t in reversed(run_stack)
                                if t.strip().startswith(opens))
                hits.append((path, at, text.strip()))
        run, run_stack = [], []

    for raw in diff.splitlines():
        if raw.startswith("+++ "):
            flush()
            path = raw[6:] if raw.startswith("+++ b/") else raw[4:]
            stack, opened, depth = [], [], 0
            continue
        if raw.startswith("--- ") or raw.startswith("diff ") or raw.startswith("index "):
            continue
        m = HUNK.match(raw)
        if m:
            flush()
            line, stack, opened, depth = int(m.group(1)), [], [], 0
            continue
        if raw.startswith("\\"):
            continue
        kind, text = raw[:1], raw[1:]
        if kind == "+":
            if not run:
                run_stack = list(stack) if not opened and any(
                    t.strip().startswith(opens) for _, t in stack) else []
            run.append(text)
            line += 1
            continue
        flush()
        if kind == "-":
            stack, opened, depth = [], [], 0
            continue
        if kind != " ":
            continue
        t = text.strip()
        if opened:
            opened.append((line, text))
            depth += attr_depth(t)
            if depth <= 0:
                stack += opened
                opened = []
        elif t.startswith(opens):
            d = attr_depth(t)
            if d > 0 and mutant != "single-line":
                opened, depth = [(line, text)], d
            elif t.endswith("]"):
                stack.append((line, text))
            else:
                stack = []
        elif stack and (not t or t.startswith("//")):
            stack.append((line, text))
        else:
            stack = []
        line += 1
    flush()
    return hits


def hunk(*lines, at=10):
    """A one-file diff of `lines`, each with its ' ', '+' or '-' mark."""
    return "\n".join(["+++ b/src/x.rs", f"@@ -{at},9 +{at},9 @@", *lines]) + "\n"


# Known cases for split_attribute_hits: (what, diff, the lines it flags).
SPLIT_CASES = [
    ("round 240: a test added under an existing cfg",
     hunk("     #[cfg(all(unix, feature = \"tui\"))]", "+    #[test]", "+    fn new() {}",
          "+", "     #[test]", "     fn old() {}"), [10]),
    ("a test added above the attribute",
     hunk("     }", "+    #[test]", "+    fn new() {}", "+", "     #[cfg(unix)]",
          "     #[test]"), []),
    ("git draws a correct insertion one item early",
     hunk("     #[cfg(unix)]", "+    #[test]", "+    fn new() {}", "+    ",
          "+    #[cfg(unix)]", "     #[test]", "     fn old() {}"), []),
    ("an attribute added to the item",
     hunk("     #[cfg(unix)]", "+    #[allow(dead_code)]", "     fn old() {}"), []),
    ("a cfg over several lines",
     hunk(" #[cfg(any(", "     unix,", "     windows", " ))]", "+fn new() {}", " fn old() {}"),
     [10]),
    ("the item itself replaced",
     hunk(" #[cfg(unix)]", "-fn old() {}", "+fn new() {}"), []),
    ("an inner attribute covers the whole module",
     hunk(" #![cfg(unix)]", "+use std::fs;", " use std::io;"), []),
    ("an attribute and its item on one line",
     hunk(" #[cfg(unix)] use std::fs;", "+use std::io;"), []),
    ("a doc comment between the cfg and the item",
     hunk(" #[cfg(unix)]", " /// Old.", "+fn new() {}", " fn old() {}"), [10]),
    ("cfg_attr",
     hunk(" #[cfg_attr(test, allow(dead_code))]", "+fn new() {}", " fn old() {}"), [10]),
]
SPLIT_MUTANTS = ["no-shift", "any-run", "single-line", "inner"]


def check_split_cases():
    """The rule meets every case, and each broken matcher misses one."""
    def failures(mutant):
        return [what for what, diff, want in SPLIT_CASES
                if [n for _, n, _ in split_attribute_hits(diff, mutant)] != want]
    for what in failures(None):
        errors.append(f"scripts/precheck.py: split_attribute_hits gets SPLIT_CASES '{what}' "
                      "wrong; the attribute check is broken")
    for mutant in SPLIT_MUTANTS:
        if not failures(mutant):
            errors.append(f"scripts/precheck.py: SPLIT_CASES no longer catch the '{mutant}' "
                          "mutant of split_attribute_hits; add a case that does")


def check_split_attributes(base):
    """Under `--base`, lines a diff adds between an unchanged attribute
    and the item it was on (round 240)."""
    if not base:
        return
    diff = subprocess.run(["git", "diff", base, "--", "*.rs"], cwd=ROOT,
                          capture_output=True, text=True).stdout
    for path, line, attr in split_attribute_hits(diff):
        errors.append(f"{path}:{line}: lines added between the unchanged `{attr}` and the "
                      "item it was on; they take the attribute and that item loses it. "
                      "Put the new lines above the attribute.")


def base_rust_files(base):
    """{path: text} of every .rs file under src and tests at `base`, or
    None when git cannot read it."""
    ls = subprocess.run(["git", "ls-tree", "-r", "--name-only", base, "--", "src", "tests"],
                        cwd=ROOT, capture_output=True, text=True)
    if ls.returncode:
        return None
    names = [n for n in ls.stdout.splitlines() if n.endswith(".rs")]
    cat = subprocess.run(["git", "cat-file", "--batch"], cwd=ROOT, capture_output=True,
                         input="".join(f"{base}:{n}\n" for n in names).encode())
    out, at, files = cat.stdout, 0, {}
    for n in names:
        end = out.index(b"\n", at)
        size = int(out[at:end].split()[2])
        files[n] = out[end + 1:end + 1 + size].decode("utf-8", "replace")
        at = end + 2 + size
    return files


def check_removed_literals(base):
    """A test that asserts a message src no longer prints is a stale assert.
    It compares whole string literals at the base with the tree now, so a
    message that moved or that another string still holds does not count;
    only test strings that match nothing src prints now are reported."""
    if not base:
        return
    files = base_rust_files(base)
    if files is None:
        return
    base_product = [lit for rel, t in files.items() if rel.startswith("src/")
                    for lit in split_literals(rel, t)[0]]
    head_product, test_lits = [], []
    for p in sorted(list((ROOT / "src").rglob("*.rs")) + list((ROOT / "tests").rglob("*.rs"))):
        rel = p.relative_to(ROOT).as_posix()
        product, test = split_literals(rel, p.read_text(encoding="utf-8"))
        head_product += product if rel.startswith("src/") else []
        test_lits += test
    for where, part in stale_literals(base_product, head_product, test_lits):
        warnings.append(f"{where}: asserts \"{part}\", which src printed at {base} and no "
                        "longer does; update the assert or the example "
                        "(tests/windows_mount.rs runs only in CI)")


REMOVAL = re.compile(r"(?<!permanent_guard::)\b(remove_any_path|remove_path|remove_any|remove_forcing|"
                     r"wipe_two_parallel|wipe_children_parallel|wipe_children_except|purge_all|"
                     r"remove_dir_all|remove_dir|remove_file|remove_record|unlink_tree|"
                     r"unlink_in)\s*\(")
ANY_FN = re.compile(r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
                    r"(?:extern\s+\"[^\"]*\"\s+)?fn\s+(\w+)")

# Every call to a removal primitive outside permanent_guard, by (file under
# src, enclosing fn): how many calls the fn makes and why it may skip
# permanent_guard::{remove, remove_record}. A new call, in a new fn or in
# a listed one, fails until it goes through the guard or the entry is
# updated with its reason (round 194: two Windows restores hand-rolled
# gate() plus remove_forcing).
PRIMITIVE = "the removal primitive itself, which permanent_guard calls"
RECORD = ("the record of an item whose payload permanent_guard::remove just took: "
          "the item counts once against the cap")
OWN = "a file rtrash wrote itself (cache, temp or link), not user data"
MOVE = "a move: the source goes only after the whole copy is in place"
BATCH = "a batch the caller counted up front with permanent_guard::gate_many"
PERMANENT_ALLOW = {
    ("catalog_cache.rs", "invalidate_root"): (1, OWN + ": the sealed catalog of a trash that changed"),
    ("catalog_cache.rs", "store_if_unchanged"): (
        1,
        OWN + ": the catalog blob when it is not a private file, or when a "
        "source mtime still shares the blob's coarse tick",
    ),
    ("du_dupes.rs", "clone_file"): (2, OWN + ": the clone target it just created"),
    ("du_dupes.rs", "link_one"): (2, OWN + ": the .rtrash-link temp beside the duplicate"),
    ("drm.rs", "drop_record"): (1, RECORD),
    ("drm.rs", "unlink_pinned_children"): (
        1,
        "children of a drm payload, unlinked from a second descriptor "
        "opened on the pin; the payload name is unlinked only when it "
        "still matches the pin",
    ),
    ("empty.rs", "full_empty_wipe"): (1, BATCH),
    ("fastdelete.rs", "unlink_with"): (1, PRIMITIVE),
    ("fastdelete.rs", "remove_entry"): (1, PRIMITIVE),
    ("file_replace.rs", "replace_with"): (2, OWN + ": the .NAME.PID.tmp it writes beside the file it replaces"),
    ("fastdelete.rs", "wipe_children_parallel"): (1, PRIMITIVE),
    ("fastdelete.rs", "wipe_pair"): (1, PRIMITIVE),
    ("finder_total.rs", "prune_stale"): (1, OWN),
    ("kits/git.rs", "in_work_tree_by_content"): (1, OWN + ": the copy of an index in the state directory of kits"),
    ("kits/remote.rs", "clear"): (
        1,
        OWN + ": the unpacked bundle objects in the state directory of kits",
    ),
    ("reap_timer.rs", "remove"): (1, OWN + ": the timer unit files it installed"),
    ("restore.rs", "restore_one_to"): (1, "the record of the restored item"),
    ("setup.rs", "link_multicall"): (1, OWN),
    ("setup.rs", "run_setup"): (2, OWN),
    ("trash_total.rs", "forget"): (1, OWN),
    ("trashdir.rs", "directorysizes_rewrite"): (1, OWN),
    ("trashdir.rs", "remove_any"): (2, PRIMITIVE + ", and the move's source removal"),
    ("trashdir.rs", "remove_any_path"): (1, PRIMITIVE),
    ("trashdir.rs", "remove_record"): (1, PRIMITIVE),
    ("trashdir.rs", "move_by_copy"): (1, MOVE),
    ("trashdir.rs", "reserve_in_place"): (1, "a put taking back the record it could not write"),
    ("trashdir.rs", "reserve_record"): (2, OWN + ": the .rtrash-put temporary it wrote the record into"),
    ("trashdir.rs", "trash_move_locked"): (1, "a put undoing its own record when the move fails"),
    ("tui_term.rs", "tempfile_unlinked"): (1, OWN),
    ("win_recycle.rs", "copy_tree"): (2, OWN + ": the part copy it just made, when the copy fails"),
    ("win_recycle.rs", "empty_run"): (1, BATCH),
    ("win_recycle.rs", "prune_after_put"): (1, BATCH),
    ("win_recycle.rs", "make_junction"): (1, OWN + ": the empty folder it just made, when the "
                                          "reparse data does not take"),
    ("win_recycle.rs", "purge_oldest_on"): (1, BATCH),
    ("win_recycle.rs", "remove_retry"): (3, PRIMITIVE + " (under remove_forcing)"),
    ("win_recycle.rs", "restore_overwrite"): (1, "the staged old destination after one "
                                              "permanent_guard::gate"),
    ("win_recycle.rs", "test_bin_put"): (1, OWN + ": the $I record it just wrote, when the move fails"),
    ("win_recycle.rs", "move_payload"): (2, MOVE),
    ("win_recycle.rs", "remove_index"): (1, "the record of the restored Recycle Bin item"),
    ("win_recycle.rs", "rm_run"): (1, BATCH),
    ("wsl_bin.rs", "remove_entry"): (1, RECORD),
    ("put.rs", "retarget_seam"): (1, "a debug seam replacing a symlink the test created, "
                                     "not a trash item"),
    ("util.rs", "nofollow_swap_seam"): (1, "a debug seam replacing a fixture file with a symlink "
                                           "after the lstat, not a trash item"),
    ("win_recycle.rs", "retarget_seam"): (1, "a debug seam replacing a symlink the test created, "
                                             "not a trash item"),
    ("safe_walk.rs", "unlink_tree"): (
        4,
        PRIMITIVE + ": the unix walk calls unlink_in, and Windows calls remove_forcing",
    ),
    ("safe_walk.rs", "unlink_in"): (
        1,
        PRIMITIVE + ": unix unlinks with unlinkat on the held parent descriptor",
    ),
    ("safe_walk.rs", "unlink_in_if"): (
        1,
        PRIMITIVE + ": the same walk, and only when the inode is still the one pinned",
    ),
}


def test_mod_lines(lines):
    """Line numbers inside `#[cfg(test)] mod x { ... }` blocks."""
    test_lines, k = set(), 0
    while k < len(lines):
        m = re.match(r"(\s*)(pub )?mod \w+ \{", lines[k + 1]) if k + 1 < len(lines) else None
        if lines[k].strip() == "#[cfg(test)]" and m:
            close = m.group(1) + "}"
            j = k + 1
            while j < len(lines) and lines[j].rstrip() != close:
                j += 1
            test_lines.update(range(k, j + 1))
            k = j
        k += 1
    return test_lines


def check_permanent_gate():
    """Outside permanent_guard, a removal primitive is called only through
    permanent_guard::{remove, remove_record} or from a fn PERMANENT_ALLOW
    names, with its count and reason."""
    seen, first = {}, {}
    for path in sorted((ROOT / "src").rglob("*.rs")):
        if path.name == "permanent_guard.rs":
            continue
        rel = path.relative_to(ROOT / "src").as_posix()
        text = path.read_text(encoding="utf-8")
        lines, codes = text.splitlines(), rust_code(text).splitlines()
        test_lines, stack = test_mod_lines(lines), []
        for k, line in enumerate(lines):
            if stack and line.rstrip() == stack[-1][0] + "}":
                stack.pop()
            code = codes[k] if k < len(codes) else ""
            m = ANY_FN.match(code)
            fn = m.group(2) if m else (stack[-1][1] if stack else "<top>")
            if m:
                code = code[m.end():]  # the name defined is not a call; a one-line body is
                if not code.rstrip().endswith((";", "}")):
                    stack.append((m.group(1), fn))
            if k in test_lines:
                continue
            n = len(REMOVAL.findall(code))
            if n:
                key = (rel, fn)
                seen[key] = seen.get(key, 0) + n
                first.setdefault(key, k + 1)
    for key in sorted(set(seen) | set(PERMANENT_ALLOW)):
        got, (want, _) = seen.get(key, 0), PERMANENT_ALLOW.get(key, (0, ""))
        if got == want:
            continue
        rel, fn = key
        where = f"src/{rel}:{first[key]}" if key in first else f"src/{rel}"
        if want == 0:
            errors.append(f"{where}: {fn} calls a removal primitive that skips permanent_guard; "
                          "call permanent_guard::remove or remove_record, or list it in "
                          "PERMANENT_ALLOW with a reason")
        else:
            errors.append(f"{where}: {fn} makes {got} removal primitive call(s), PERMANENT_ALLOW "
                          f"lists {want}; route a new one through permanent_guard::remove or "
                          "remove_record, or update the entry and its reason")


SEAM_READ = re.compile(r'\b(?:var|var_os)\s*\(\s*"(RTRASH_TEST_\w*)"')
SEAM_CONST = re.compile(r'\b(?:const|static)\s+\w+\s*:[^=;]*=\s*"(RTRASH_TEST_\w*)"')
SCOPE = re.compile(r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:mod\s+\w+\s*\{|impl\b[^;]*\{\s*$)")
DEBUG_CFG = re.compile(r"#\[cfg\((?:all\()?(?:[^\]]*,\s*)?debug_assertions\b")


def item_attrs(lines, k):
    """The `#[...]` attributes right above line k, past doc comments."""
    attrs, j = [], k - 1
    while j >= 0 and lines[j].strip().startswith(("#[", "///", "//")):
        if lines[j].strip().startswith("#["):
            attrs.append(lines[j].strip())
        j -= 1
    return attrs


def check_test_seams():
    """Every read of an RTRASH_TEST_* variable outside the tests is debug-only:
    its fn (or a mod or impl around it) has #[cfg(debug_assertions)], or
    cfg!(debug_assertions) appears in the fn at or before the read (round
    195; RTRASH_TEST_BIN_DIR points status --fix at any folder)."""
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT)
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        code = rust_code(text, strings=True).splitlines()
        code += [""] * (len(lines) - len(code))
        test_lines, stack, scope_at = test_mod_lines(lines), [], []
        for k, line in enumerate(code):
            if stack and line.rstrip() == stack[-1][0] + "}":
                stack.pop()
            gated = any(DEBUG_CFG.search(a) for a in item_attrs(lines, k))
            here = list(stack)
            m, sc = ANY_FN.match(line), SCOPE.match(line)
            if m or sc:
                item = ((m or sc).group(1), "fn" if m else "scope", k, gated)
                here.append(item)
                if not (m and line.rstrip().endswith((";", "}"))):
                    stack.append(item)
            scope_at.append(here)
        text = "\n".join(code)
        found = [(m.start(), m.group(1), "read") for m in SEAM_READ.finditer(text)]
        found += [(m.start(), m.group(1), "const") for m in SEAM_CONST.finditer(text)]
        for at, name, kind in sorted(found):
            k = text.count("\n", 0, at)
            if k in test_lines:
                continue
            if kind == "const":
                errors.append(f"{rel}:{k + 1}: {name} is named through a const; read a test seam "
                              "by its literal name so precheck can see its debug gate")
                continue
            scopes = scope_at[k]
            if any(g for _, _, _, g in scopes):
                continue
            fns = [start for _, kind_, start, _ in scopes if kind_ == "fn"]
            if fns and any("cfg!(debug_assertions)" in l for l in code[fns[-1]:k + 1]):
                continue
            errors.append(f"{rel}:{k + 1}: {name} is read without a debug gate; put "
                          "`cfg!(debug_assertions)` before it in the fn or `#[cfg(debug_assertions)]` "
                          "on the fn, so a release build never honours it")


OS_TRASH = re.compile(r"\btrash::(\{[^}]*\b)?delete(_all)?\b")


BIN_ASKED_CASES = [
    ("asked", "pub fn send(p: &Path) {\n    if bin_cannot_take(p).is_some() {}\n"
     "    trash::delete(p);\n}\n", []),
    ("not asked", "pub fn send(p: &Path) {\n    check(p)?;\n    trash::delete(p);\n}\n", [3]),
    ("asked after", "fn send(p: &Path) {\n    trash::delete(p);\n    bin_cannot_take(p);\n}\n",
     [2]),
    ("other fn", "fn ask(p: &Path) {\n    bin_cannot_take(p);\n}\n"
     "fn send(p: &Path) {\n    trash::delete(p);\n}\n", [5]),
]


def unasked_bin_lines(text):
    """1-based lines of trash::delete calls in a top-level fn that has not
    called bin_cannot_take before them."""
    hits, start, asked = [], 0, False
    for n, line in enumerate(text.split("\n")):
        if re.match(r"(?:pub(?:\([^)]*\))?\s+)?fn\s", line):
            start, asked = n, False
        if "bin_cannot_take(" in line:
            asked = True
        if OS_TRASH.search(line) and not (n >= start and asked):
            hits.append(n + 1)
    return hits


def check_os_trash_scoped():
    """Every hand-off to the OS trash goes through allow_roots::trash_delete,
    which checks RTRASH_ALLOW_ROOTS first (round 182: the Windows du browser
    called trash::delete directly and skipped the scope). There it asks
    win_recycle::bin_cannot_take first (round 261): the shell deletes for
    good, without a word, an item the Recycle Bin cannot take, so put, the
    du browser and reap --trash would lose it. BIN_ASKED_CASES tests the
    matcher."""
    for what, text, want in BIN_ASKED_CASES:
        if unasked_bin_lines(text) != want:
            errors.append(f"scripts/precheck.py: unasked_bin_lines gets BIN_ASKED_CASES '{what}' "
                          "wrong; the Recycle Bin check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        if path.name == "allow_roots.rs":
            code = rust_code(path.read_text(encoding="utf-8"))
            for line in unasked_bin_lines(code):
                errors.append(f"{path.relative_to(ROOT)}:{line}: trash::delete before "
                              "win_recycle::bin_cannot_take in its fn; the shell would delete "
                              "an item the Recycle Bin cannot take for good")
            continue
        for k, line in enumerate(rust_code(path.read_text(encoding="utf-8")).splitlines()):
            if OS_TRASH.search(line):
                errors.append(f"{path.relative_to(ROOT)}:{k + 1}: trash::delete outside allow_roots; "
                              "call crate::allow_roots::trash_delete so the scope is checked")

ITEM_FN = re.compile(r"^(\s{0,4})(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")


def test_fns(text, raw):
    """Top-level fns and impl methods of a test file: name, own cfgs, test
    flag and line range. A body ends at the first `}` line at its indent."""
    lines, fns, attrs = text.splitlines(), [], []
    raw_lines = raw.splitlines()
    impl_cfgs, impl_trait, impl_close = frozenset(), False, None
    k = 0
    while k < len(lines):
        line = lines[k]
        if impl_close is not None and line.rstrip() == impl_close:
            impl_cfgs, impl_trait, impl_close = frozenset(), False, None
            k += 1
            continue
        a = re.match(r"^\s{0,4}#\[(.*)\]\s*$", raw_lines[k] if k < len(raw_lines) else line)
        if a:
            attrs.append(a.group(1).strip())
            k += 1
            continue
        im = re.match(r"^impl\b(.*)\{\s*$", line)
        if im:
            impl_cfgs = frozenset(re.sub(r"\s+", "", x) for x in attrs if x.startswith("cfg("))
            impl_trait = " for " in im.group(1)
            impl_close, attrs = "}", []
            k += 1
            continue
        m = ITEM_FN.match(line)
        if m and impl_close is not None and impl_trait:
            m = None  # a trait method is called through the trait, not by name
        if m:
            close = m.group(1) + "}"
            end = k
            while end < len(lines) and lines[end].rstrip() != close and not lines[end].rstrip().endswith("{}"):
                end += 1
            cfgs = frozenset(re.sub(r"\s+", "", x) for x in attrs if x.startswith("cfg("))
            if impl_close is not None:
                cfgs = cfgs | impl_cfgs
            fns.append({"name": m.group(2), "cfgs": cfgs, "test": "test" in attrs,
                        "start": k, "end": end})
            attrs = []
            k = end + 1
            continue
        if line.strip() and not line.lstrip().startswith("//"):
            attrs = []
        k += 1
    return lines, fns


def check_cfg_helpers():
    """A test helper used only under a cfg it lacks is dead code on the other
    targets, and cross-clippy -D warnings fails there (181b: outside_lines)."""
    for path in sorted((ROOT / "tests").glob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        lines, fns = test_fns(rust_code(raw), raw)
        owner = {}
        for i, f in enumerate(fns):
            for n in range(f["start"], f["end"] + 1):
                owner[n] = i
        callers = defaultdict(list)  # helper index -> caller indexes (None: outside any fn)
        index = {}
        for i, f in enumerate(fns):
            index.setdefault(f["name"], []).append(i)
        for name, ids in index.items():
            if len(ids) != 1:
                continue  # a name defined twice (per-cfg variants) is not judged
            i = ids[0]
            pat = re.compile(rf"\b{re.escape(name)}\b")
            for n, line in enumerate(lines):
                if n == fns[i]["start"] or not pat.search(line):
                    continue
                callers[i].append(owner.get(n))
        eff = [f["cfgs"] if (f["cfgs"] or f["test"]) else None for f in fns]
        for _ in range(len(fns)):
            changed = False
            for i, f in enumerate(fns):
                if f["cfgs"] or f["test"] or not callers[i]:
                    continue
                known = []
                for c in callers[i]:
                    if c is None or c == i:
                        known.append(frozenset() if c is None else None)
                    else:
                        known.append(eff[c])
                known = [k for k in known if k is not None]
                if not known:
                    continue
                new = frozenset.intersection(*known)
                if eff[i] != new:
                    eff[i], changed = new, True
            if not changed:
                break
        # A file-level #![cfg(...)] already gates every fn in the file.
        file_cfgs = frozenset(re.sub(r"\s+", "", m) for m in re.findall(r"(?m)^#!\[(cfg\(.*\))\]\s*$", raw))
        for i, f in enumerate(fns):
            if f["cfgs"] or f["test"] or not eff[i] or not (eff[i] - file_cfgs):
                continue
            gate = " ".join(f"#[{c}]" for c in sorted(eff[i] - file_cfgs))
            errors.append(f"{path.relative_to(ROOT)}:{f['start'] + 1}: fn {f['name']} is used only under {gate} "
                          "and is dead code elsewhere (cross-clippy fails); give it the same cfg")


# Round 280: tests/cli.rs stale_file and json_path had no cfg beyond the
# file's cfg(unix), and every caller was cfg(target_os = "linux") or
# cfg(any(target_os = "linux", target_os = "macos")), so FreeBSD clippy
# found them dead. check_cfg_helpers compares cfg text and missed that.
# This check evaluates each cfg on every target cross-clippy lints, in
# both feature sets. It marks what is live as rustc does. Roots are
# tests, main, pub items, trait methods and items allowed to be dead;
# liveness flows from them along references, so a helper called only by
# a dead helper is dead too. An unknown cfg is true on a caller and false
# on the item, so the check stays quiet about what it cannot read. Names
# match by text, so a same-named local or method can hide a dead item,
# never invent one. Fields and enum variants are not judged.
CFG_TARGETS = {
    "x86_64-unknown-linux-gnu": ("linux", "unix", "gnu", "unknown"),
    "x86_64-unknown-linux-musl": ("linux", "unix", "musl", "unknown"),
    "aarch64-apple-darwin": ("macos", "unix", "", "apple"),
    "x86_64-pc-windows-gnu": ("windows", "windows", "gnu", "pc"),
    "x86_64-unknown-freebsd": ("freebsd", "unix", "", "unknown"),
}
CFG_FEATURES = {"default features": {"tui"}, "no default features": set()}
CFG_TOKEN = re.compile(r'(?P<str>(?:br|r|cr)(?P<h>#*)".*?"(?P=h)|b?"(?:[^"\\]|\\.)*")'
                       r"|(?P<id>[A-Za-z_][A-Za-z0-9_]*)|(?P<ws>\s+)|(?P<p>.)", re.S)
CFG_FMT_ARG = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)[}:]")
CFG_ITEMS = {"fn", "struct", "enum", "impl", "mod", "trait", "const", "static", "type", "use",
             "union", "macro_rules", "extern"}


def cfg_tokens(code):
    out, line = [], 1
    for m in CFG_TOKEN.finditer(code):
        kind = "str" if m.group("str") else m.lastgroup
        if kind != "ws":
            out.append((kind, m.group(0), line))
        line += m.group(0).count("\n")
    return out


def cfg_close(tk, i):
    """The index of the bracket that closes the one at `i`."""
    depth = 0
    for j in range(i, len(tk)):
        if tk[j][0] == "p" and tk[j][1] in "([{":
            depth += 1
        elif tk[j][0] == "p" and tk[j][1] in ")]}":
            depth -= 1
            if depth == 0:
                return j
    return len(tk) - 1


def cfg_pred(words, i):
    """Parse one cfg predicate from attribute words at `i`."""
    w = words[i]
    if w in ("all", "any", "not") and i + 1 < len(words) and words[i + 1] == "(":
        i, args = i + 2, []
        while i < len(words) and words[i] != ")":
            a, i = cfg_pred(words, i)
            args.append(a)
            if i < len(words) and words[i] == ",":
                i += 1
        return (w, args), i + 1
    if i + 2 < len(words) and words[i + 1] == "=":
        return ("kv", w, words[i + 2].strip('"')), i + 3
    return ("flag", w), i + 1


def cfg_eval(p, env):
    """True, False, or None for a cfg this check cannot read."""
    if p[0] in ("all", "any"):
        vs = [cfg_eval(a, env) for a in p[1]]
        stop = p[0] == "any"
        return stop if stop in vs else (None if None in vs else not stop)
    if p[0] == "not":
        v = cfg_eval(p[1][0], env)
        return None if v is None else not v
    if p[0] == "flag":
        return env.get(p[1])
    if p[1] == "feature":
        return p[2] in env["features"]
    return env[p[1]] == p[2] if p[1] in env else None


def cfg_all(preds, env):
    vs = [cfg_eval(p, env) for p in preds]
    return False if False in vs else (None if None in vs else True)


def cfg_text(p):
    if p[0] in ("all", "any", "not"):
        return f"{p[0]}({', '.join(cfg_text(a) for a in p[1])})"
    return f'{p[1]} = "{p[2]}"' if p[0] == "kv" else p[1]


def cfg_header(tk, i):
    """(item keyword, its index, visibility) for an item that starts at `i`."""
    vis, j, n = None, i, len(tk)
    while j < n:
        w = tk[j][1]
        if w == "pub":
            vis = "pub"
            if j + 1 < n and tk[j + 1][1] == "(":
                vis, j = "pub(..)", cfg_close(tk, j + 1) + 1
            else:
                j += 1
        elif w in ("unsafe", "async", "default") or (
                w == "const" and j + 1 < n and tk[j + 1][1] in ("fn", "unsafe", "async")):
            j += 1
        elif (w == "extern" and j + 2 < n and tk[j + 1][0] == "str"
              and tk[j + 2][1] in ("fn", "unsafe")):
            j += 2
        elif w in CFG_ITEMS:
            return w, j, vis
        else:
            return None, i, vis
    return None, i, vis


def cfg_end(tk, i, kind):
    """The last token of the item or statement that starts at `i`."""
    depth, j, n = 0, i, len(tk)
    semi_only = kind in ("const", "static", "type", "use")
    while j < n:
        k, w, _ = tk[j]
        if k == "p" and w in "([{":
            if w == "{" and depth == 0 and not semi_only:
                e = cfg_close(tk, j)
                nxt = tk[e + 1][1] if e + 1 < n else ""
                if kind is not None:
                    return e
                if nxt in (";", ","):
                    return e + 1
                if nxt in ("else", ".", "?", ")", "]", "as") or (nxt and nxt in "+-*/%&|^=<>!"):
                    j = e + 1
                    continue
                return e
            depth += 1
        elif k == "p" and w in ")]}":
            depth -= 1
            if depth < 0:
                return j - 1
        elif k == "p" and (w == ";" or (w == "," and kind is None)) and depth == 0:
            return j
        j += 1
    return n - 1


def cfg_scan(code):
    """Tokens, cfg ranges, dead_code allow ranges and judged items of one file."""
    tk = cfg_tokens(code)
    n, ranges, allows, items = len(tk), [], [], []
    braces, ctx, pending, i, fresh = [], [], [], 0, True

    def attr(words, s, e):
        if words[:2] == ["cfg", "("]:
            ranges.append((s, e, cfg_pred(words, 2)[0]))
        elif words[:2] == ["cfg_attr", "("]:
            p, j = cfg_pred(words, 2)
            if "dead_code" in words[j:] and {"allow", "expect"} & set(words[j:]):
                allows.append((s, e, p))
        elif words[:1] in (["allow"], ["expect"]) and "dead_code" in words:
            allows.append((s, e, None))

    while i < n:
        k, w, _ = tk[i]
        while ctx and i > ctx[-1][0]:
            ctx.pop()
        if w == "#" and i + 1 < n and tk[i + 1][1] in ("[", "!"):
            inner = tk[i + 1][1] == "!"
            o = i + 2 if inner else i + 1
            if o < n and tk[o][1] == "[":
                e = cfg_close(tk, o)
                words = [t[1] for t in tk[o + 1:e]]
                if inner:
                    attr(words, i, cfg_close(tk, braces[-1]) if braces else n - 1)
                    fresh = True
                else:
                    pending.append(words)
                i = e + 1
                continue
        start = fresh or tk[i - 1][1] in (";", "{", "}") or bool(pending)
        fresh = False
        kind, kw, vis = cfg_header(tk, i) if start else (None, i, None)
        if pending:
            e = cfg_end(tk, kw if kind else i, kind)
            for words in pending:
                attr(words, i, e)
        attrs, pending = pending, []
        if kind:
            e = cfg_end(tk, kw, kind)
            outer = ctx[-1][1] if ctx else None
            if (kind in ("fn", "const", "static") and kw + 1 < n and tk[kw + 1][0] == "id"
                    and tk[kw + 1][1] != "_"):
                flat = [" ".join(a) for a in attrs]
                root = (vis is not None or outer in ("trait", "trait impl", "extern", "macro_rules")
                        or (kind == "fn" and tk[kw + 1][1] == "main")
                        or any(f == "test" or f.startswith(("test ", "py")) or "no_mangle" in f
                               or f == "global_allocator" for f in flat))
                items.append({"name": tk[kw + 1][1], "kind": kind, "at": kw + 1, "start": i,
                              "end": e, "vis": vis, "root": root, "line": tk[kw + 1][2]})
            body = next((j for j in range(kw, e + 1) if tk[j][1] == "{"), e)
            if kind == "impl" and any(tk[j][1] == "for" for j in range(kw, body)):
                kind = "trait impl"
            ctx.append((e, kind))
            i = kw + 1
            continue
        if w == "{":
            braces.append(i)
        elif w == "}" and braces:
            braces.pop()
        i += 1
    return tk, ranges, allows, items


def cfg_dead_items(files, file_cfgs, test_modes):
    """(file, line, kind, name, targets, caller cfgs) for each item that is
    compiled on some target where nothing live refers to it. `files` maps a
    path to rust_code(text, strings=True); one call covers one crate."""
    scans = {rel: cfg_scan(code) for rel, code in files.items()}
    within = lambda at, rs: [r[2] for r in rs if r[0] <= at <= r[1]]
    items = []
    for rel, (tk, ranges, allows, found) in scans.items():
        for it in found:
            items.append(dict(it, rel=rel, cfg=file_cfgs.get(rel, []) + within(it["at"], ranges),
                              allow=[a for a in allows if a[0] <= it["at"] <= a[1]]))
    by_name = defaultdict(list)
    for x, it in enumerate(items):
        by_name[it["name"]].append(x)
    refs = defaultdict(list)  # item index -> (cfgs, enclosing item index or None)
    for rel, (tk, ranges, _, _) in scans.items():
        local = [x for x, it in enumerate(items) if it["rel"] == rel]
        for t, (k, w, _) in enumerate(tk):
            if k == "str":
                names = [m for m in CFG_FMT_ARG.findall(w) if m in by_name]
            elif (k == "id" and w in by_name and not (t + 2 < len(tk) and tk[t + 1][1] == ":"
                  and tk[t + 2][1] == ":" and not (t + 3 < len(tk) and tk[t + 3][1] == "<"))):
                names = [w]
            else:
                continue
            if k == "id" and any(items[x]["at"] == t and items[x]["rel"] == rel
                                 for x in by_name[w]):
                continue
            owner = None
            for x in local:
                if items[x]["start"] <= t <= items[x]["end"] and (
                        owner is None or items[x]["start"] >= items[owner]["start"]):
                    owner = x
            cfgs = file_cfgs.get(rel, []) + within(t, ranges)
            for name in names:
                for x in by_name[name]:
                    if x != owner and (items[x]["rel"] == rel or items[x]["vis"] is not None):
                        refs[x].append((cfgs, owner))
    dead = defaultdict(list)
    for tname, (os_, fam, env_, vendor) in CFG_TARGETS.items():
        for fname, feats in CFG_FEATURES.items():
            for test in test_modes:
                env = {"target_os": os_, "target_family": fam, "target_env": env_,
                       "target_vendor": vendor, "unix": fam == "unix", "windows": fam == "windows",
                       "debug_assertions": True, "features": feats, "test": test}
                on = [cfg_all(it["cfg"], env) for it in items]
                live = [on[x] is not False and (it["root"] or any(
                    a[2] is None or cfg_eval(a[2], env) is not False for a in it["allow"]))
                    for x, it in enumerate(items)]
                changed = True
                while changed:
                    changed = False
                    for x in range(len(items)):
                        if not live[x] and on[x] is not False and any(
                                cfg_all(c, env) is not False and (o is None or live[o])
                                for c, o in refs[x]):
                            live[x] = changed = True
                for x in range(len(items)):
                    if on[x] is True and not live[x]:
                        dead[x].append(f"{tname} ({fname})")
    out = []
    for x, where in dead.items():
        it = items[x]
        callers = sorted({" and ".join(cfg_text(p) for p in c[len(file_cfgs.get(it["rel"], [])):])
                          or "no cfg" for c, o in refs[x]})
        out.append((it["rel"], it["line"], it["kind"], it["name"], sorted(set(where)), callers))
    return sorted(out)


CFG_DEAD_CASES = [
    ("narrower callers", '#![cfg(unix)]\nfn helper() {}\n#[cfg(target_os = "linux")]\n#[test]\n'
     'fn a() { helper(); }\n#[cfg(any(target_os = "linux", target_os = "macos"))]\n#[test]\n'
     'fn b() { helper(); }\n', ["helper"]),
    ("gated like its callers", '#[cfg(any(target_os = "linux", target_os = "macos"))]\n'
     'fn helper() {}\n#[cfg(target_os = "linux")]\n#[test]\nfn a() { helper(); }\n'
     '#[cfg(target_os = "macos")]\n#[test]\nfn b() { helper(); }\n', []),
    ("called by a dead helper", 'fn inner() {}\nfn outer() { inner(); }\n'
     '#[cfg(windows)]\n#[test]\nfn a() { outer(); }\n', ["inner", "outer"]),
    ("allowed elsewhere", '#[cfg_attr(not(target_os = "linux"), allow(dead_code))]\n'
     'fn helper() {}\n#[cfg(target_os = "linux")]\n#[test]\nfn a() { helper(); }\n', []),
    ("cfg on a statement", 'fn helper() {}\n#[test]\nfn a() {\n'
     '    #[cfg(target_os = "linux")]\n    helper();\n    let x = 1;\n}\n', ["helper"]),
    ("cfg block in a match arm", 'fn helper() -> u8 { 1 }\n#[test]\nfn a() {\n    match 1 {\n'
     '        #[cfg(unix)]\n        1 => {}\n        _ => { helper(); }\n    }\n}\n', []),
    ("format capture", 'const NOTE: &str = "x";\n#[test]\nfn a() { println!("{NOTE}"); }\n', []),
    ("a module path is not a call", 'fn space() {}\n#[test]\nfn a() { crate::space::f(); }\n',
     ["space"]),
    ("one variant per cfg", '#[cfg(unix)]\nfn which() {}\n#[cfg(windows)]\nfn which() {}\n'
     '#[test]\nfn a() { which(); }\n', []),
    ("trait method", 'struct S;\nimpl Drop for S {\n    fn drop(&mut self) {}\n}\n'
     '#[test]\nfn a() { let _s = S; }\n', []),
    ("a cfg it cannot read", '#[cfg(target_arch = "x86_64")]\nfn helper() {}\n'
     '#[cfg(miri)]\n#[test]\nfn a() { helper(); }\n', []),
    ("inner allow", 'mod m {\n    #![allow(dead_code)]\n    fn helper() {}\n}\n', []),
]


def cfg_crate_files(entries):
    """rust_code of every file a crate root reaches through `mod name;`,
    with the cfgs on each declaration."""
    files, cfgs, todo = {}, {}, [(e, []) for e in entries]
    while todo:
        rel, cf = todo.pop()
        p = ROOT / rel
        if rel in files or not p.exists():
            continue
        files[rel], cfgs[rel] = rust_code(p.read_text(encoding="utf-8"), strings=True), cf
        tk, ranges, _, _ = cfg_scan(files[rel])
        base = p.parent if p.name in ("lib.rs", "main.rs", "mod.rs") else p.with_suffix("")
        for i in range(len(tk) - 2):
            if tk[i][1] == "mod" and tk[i + 1][0] == "id" and tk[i + 2][1] == ";":
                for cand in (base / f"{tk[i + 1][1]}.rs", base / tk[i + 1][1] / "mod.rs"):
                    if cand.exists():
                        todo.append((cand.relative_to(ROOT).as_posix(),
                                     cf + [r[2] for r in ranges if r[0] <= i <= r[1]]))
                        break
    return files, cfgs


def check_cfg_dead():
    """No fn, const or static is compiled on a cross-clippy target where
    nothing calls it, and the checker meets every CFG_DEAD_CASES case."""
    for what, text, want in CFG_DEAD_CASES:
        got = [r[3] for r in cfg_dead_items({"case.rs": rust_code(text, strings=True)}, {}, [True])]
        if got != want:
            errors.append(f"scripts/precheck.py: cfg_dead_items gets CFG_DEAD_CASES '{what}' "
                          f"wrong ({got}); the cfg dead-code check is broken")
    crates = [cfg_crate_files(["src/lib.rs"]) + ([False, True],),
              cfg_crate_files(["src/main.rs"]) + ([False, True],)]
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        crates.append(({rel: rust_code(path.read_text(encoding="utf-8"), strings=True)},
                       {rel: []}, [True]))
    seen = {e.split(": ")[0] for e in errors}
    for files, cfgs, modes in crates:
        for rel, line, kind, name, where, callers in cfg_dead_items(files, cfgs, modes):
            if f"{rel}:{line}" in seen:
                continue
            seen.add(f"{rel}:{line}")
            uses = "; ".join(callers) or "nothing"
            errors.append(f"{rel}:{line}: {kind} {name} is compiled but never used on "
                          f"{', '.join(where)}; its uses are under {uses}. "
                          "Give it the cfg of its uses (any(...) of them), not an allow")


def check_refusal_helpers():
    """A test that expects a refusal to change nothing goes through
    common::assert_refused_unchanged, which snapshots just before the call
    (181c compared against a stale listing). Flag a hand-rolled copy: a fn
    or closure named *unchanged* that does not call it, or the scope
    refusal text spelled out instead of common::OUTSIDE."""
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT)
        raw = path.read_text(encoding="utf-8")
        text = rust_code(raw)
        for m in re.finditer(r"(?m)^[ \t]*(?:let\s+(\w*unchanged\w*)\s*=\s*(?:move\s*)?\||fn\s+(\w*unchanged\w*)\b)", text):
            name = m.group(1) or m.group(2)
            line = text.count("\n", 0, m.start()) + 1
            open_at = text.find("{", m.end())
            depth, k = 0, open_at
            while 0 <= k < len(text):
                depth += {"{": 1, "}": -1}.get(text[k], 0)
                if depth == 0:
                    break
                k += 1
            if "common::assert_refused_unchanged(" not in text[open_at:k]:
                errors.append(f"{rel}:{line}: {name} compares before and after by hand; "
                              "call common::assert_refused_unchanged, which takes the snapshot itself")
        for n, l in enumerate(raw.splitlines(), 1):
            if '"is outside RTRASH_ALLOW_ROOTS"' in l and not l.lstrip().startswith("//"):
                errors.append(f"{rel}:{n}: spells out the scope refusal text; "
                              "use common::OUTSIDE or common::outside_lines")


def method_chain(text, at):
    """The `.name(...)` calls that follow position `at`, as one string."""
    i, n = at, len(text)
    while True:
        m = re.compile(r"\s*\.\s*\w+(?:::<[^()]*>)?\s*\(").match(text, i)
        if not m:
            return text[at:i]
        depth, i = 1, m.end()
        while depth and i < n:
            depth += {"(": 1, ")": -1}.get(text[i], 0)
            i += 1


def check_du_rows():
    """A test compares du table rows through common::du_row, which writes
    the AGE cell as `AGE`: a second can tick between two runs, and round
    218 failed when `0s` became `1s`. Flag a row put together by hand from
    split_whitespace() and join, and a row taken with .lines().find() that
    an assert_eq!/assert_ne! compares whole."""
    bound = re.compile(r"\blet\s+(\w+)\s*=\s*[^;|]*?\.lines\(\)\s*\.find\(")
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        line_of = lambda k: text.count("\n", 0, k) + 1
        for m in re.finditer(r"\.split_whitespace\(\)", text):
            if ".join(" in method_chain(text, m.end()):
                errors.append(f"{rel}:{line_of(m.start())}: joins a row's cells by hand; "
                              "compare du rows through common::du_row, which masks the AGE cell")
        for m in bound.finditer(text):
            name = m.group(1)
            end = re.compile(r"\n(?:#\[|fn |pub fn )").search(text, m.end())
            scope = text[m.end():end.start() if end else len(text)]
            whole = re.compile(rf"assert_(?:eq|ne)!\(\s*(?:{name}\s*,|[^;]*?,\s*{name}\s*[,)])")
            hit = whole.search(scope)
            if hit:
                errors.append(f"{rel}:{line_of(m.end() + hit.start())}: compares the row `{name}` whole; "
                              "take it with common::du_row, which masks the AGE cell")


PAYLOAD_GONE = re.compile(r"\bpermanent_guard::remove\(")
RECORD_GONE = re.compile(r"\bremove_file\(|\bremove_record\(|\bdrop_record\(")


def check_record_sections():
    """A fn that reserves a .trashinfo (create_new on a join_info path)
    opens interrupt::critical() too, so a Ctrl-C between the record and
    the payload waits until both are whole (round 220). So does a fn that
    removes a payload and then its record (round 222), so a Ctrl-C never
    leaves a record whose payload is gone."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+\w+")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        cuts = [m.start() for m in starts.finditer(text)] + [len(text)]
        for a, b in zip(cuts, cuts[1:]):
            body = text[a:b]
            if "interrupt::critical()" in body:
                continue
            line = text.count("\n", 0, a) + 1
            if "create_new(true)" in body and "join_info(" in body:
                errors.append(f"{rel}:{line}: reserves a trash record outside interrupt::critical(); "
                              "open the section first so Ctrl-C cannot split the record from its payload")
            elif PAYLOAD_GONE.search(body) and RECORD_GONE.search(body):
                errors.append(f"{rel}:{line}: removes a payload and its record outside interrupt::critical(); "
                              "open the section once the payload is gone so Ctrl-C waits for the record")



# Each fn outside the tests that takes a trash lock, with what it reads
# again under it: a look taken before the lock is stale by the time the
# lock is held (round 244). A new site needs an entry saying so.
LOCK_SITES = {
    ("src/empty.rs", "empty_dangling"): "reads the dangling records again; only counted ones go",
    ("src/empty.rs", "run_inner"): "empty_one scans under the lock and takes only what "
                                   "trashdir::Seen counted before it (round 245)",
    ("src/kits/state.rs", "take"): "locks one DIR of rtrash kits; the verdicts are read after it",
    ("src/list.rs", "relock"): "reads the record again; only a Locked entry is acted on",
    ("src/retention.rs", "prune"): "locks every root before it lists and sizes the items; "
                                   "Prune.only spares what an empty did not count",
    ("src/trash_check.rs", "run"): "scans again and keeps what changed (tests::AFTER_SCAN)",
    ("src/trashdir.rs", "trash_move"): "takes the name and writes the record under the lock",
    ("src/trashdir.rs", "record_dir_size"): "writes only for the record it sized "
                                            "(tests::AFTER_WALK)",
    ("src/trashdir.rs", "write_back_with"): "directorysizes_rewrite reads the cache again",
}
# A fn that removes a payload and its record acts on a listed item. It
# takes the item through list::Entry::relock, unless it is listed here.
LOCKED_REMOVERS = {
    ("src/empty.rs", "empty_one"): "runs with the lock held, scans under it and checks "
                                   "each item against trashdir::Seen",
    ("src/retention.rs", "remove_entry"): "prune holds the locks, so this re-reads through "
                                           "list::confirmed_named instead of Entry::relock and "
                                           "removes a record only when it still matches",
    ("src/wsl_bin.rs", "remove_entry"): "the Windows Recycle Bin has no trash lock; "
                                        "BinEntry::recheck reads the record again first",
}
TAKES_LOCK = re.compile(r"\bTrashLock::(?:try_)?acquire\(")

# The Finder Trash and the Recycle Bin have no trash lock. A fn that
# removes or restores one of their items checks it again just before:
# finder_shared::Entry::checked, win_recycle::recheck_item (rechecked) or
# recheck_bin_item (BinEntry::recheck). Else it is listed here with why.
SCAN_ACTORS = {
    ("src/finder.rs", "move_back_inner"): "removes the restore destination under --force; "
                                          "the item itself comes from a checked caller",
    ("src/finder_shared.rs", "undo"): "acts on the put log, not on a scan: it restores what "
                                      "sits under each logged name when it runs",
    ("src/win_recycle.rs", "check_bins"): "status --check --fix removes the $I records it "
                                          "just found dangling or bad, with no wait between",
    ("src/win_recycle.rs", "prune_after_put"): "the budget trim of a put purges right after "
                                               "its own listing, with no question between",
    ("src/win_recycle.rs", "purge_oldest_on"): "reap --purge-trash purges right after its own "
                                               "listing, with no question between",
}
# Removal or restore primitives of those trashes, wherever they are
# called, and permanent removal inside their modules.
SCAN_ACT = re.compile(r"(?<!fn )\b(?:move_back|purge_all|restore_payload)\s*\(")
SCAN_FILES = {"src/finder.rs", "src/finder_shared.rs", "src/win_recycle.rs", "src/wsl_bin.rs"}
SCAN_REMOVE = re.compile(r"\bpermanent_guard::remove\s*\(")
SCAN_RECHECK = re.compile(r"\.checked\(\)|\brecheck\w*\s*\(")


def check_lock_rechecks():
    """A fn that takes a trash lock is listed in LOCK_SITES with what it
    reads again under it, and a fn that removes a payload and its record
    calls list::Entry::relock or is listed in LOCKED_REMOVERS (round 244:
    rm, restore and the empty browser acted on a scan taken before the
    lock, so an item whose name a put gave to another was hit instead)."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    sites, removers = set(), set()
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            body, key = text[a:b], (rel, m.group(1))
            if line - 1 in skip:
                continue
            if TAKES_LOCK.search(body):
                sites.add(key)
                if key not in LOCK_SITES:
                    errors.append(f"{rel}:{line}: {key[1]} takes the trash lock; read again under "
                                  "it what it acts on, and list it in LOCK_SITES saying what")
            if PAYLOAD_GONE.search(body) and RECORD_GONE.search(body) and ".relock(" not in body:
                removers.add(key)
                if key not in LOCKED_REMOVERS:
                    errors.append(f"{rel}:{line}: {key[1]} removes a payload and its record "
                                  "without list::Entry::relock; check the item again under the "
                                  "trash lock, or list it in LOCKED_REMOVERS with a reason")
    for rel, fn in sorted(set(LOCK_SITES) - sites):
        errors.append(f"LOCK_SITES lists {fn} in {rel}, which takes no trash lock; drop the entry")
    for rel, fn in sorted(set(LOCKED_REMOVERS) - removers):
        errors.append(f"LOCKED_REMOVERS lists {fn} in {rel}, which removes no listed item "
                      "without relock; drop the entry")


# The browsers hold stderr while they own the terminal, so what an action
# there says must reach the screen. A fn in these files may print only when
# it runs before the browser starts or after it has closed.
BROWSER_FILES = ("src/du_tui.rs", "src/empty_tui.rs", "src/put_tui.rs", "src/restore_tui.rs")
BROWSER_PRINTERS = {
    ("src/du_tui.rs", "explorer_roots"): "checks the roots before the explorer starts",
    ("src/du_tui.rs", "run"): "before enter and after leave",
    ("src/du_tui.rs", "run_snapshot"): "an unbrowsable snapshot, before enter",
    ("src/du_tui.rs", "drive"): "before enter and after leave",
    ("src/empty_tui.rs", "run"): "before enter, and the held reasons after leave",
    ("src/put_tui.rs", "run"): "before enter and after leave",
    ("src/put_tui.rs", "run_rows"): "before enter and after leave",
    ("src/restore_tui.rs", "run"): "before enter, and the held log after leave",
    ("src/restore_tui.rs", "restore_single"): "one match restores without a browser",
}
BROWSER_PRINT = re.compile(r"\be?print(?:ln)?!")


def check_browser_prints():
    """A browser action shows what it says in the browser (round 248: the
    empty browser printed why an entry stayed onto held stderr). Only the
    fns in BROWSER_PRINTERS print; stale entries are errors."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    printers = set()
    for rel in BROWSER_FILES:
        text = rust_code((ROOT / rel).read_text(encoding="utf-8"))
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            if line - 1 in skip or not BROWSER_PRINT.search(text[a:b]):
                continue
            key = (rel, m.group(1))
            printers.add(key)
            if key not in BROWSER_PRINTERS:
                errors.append(f"{rel}:{line}: {key[1]} prints while a browser may own the "
                              "terminal; put the text in the status line or a held log, or "
                              "list it in BROWSER_PRINTERS with a reason")
    for rel, fn in sorted(set(BROWSER_PRINTERS) - printers):
        errors.append(f"BROWSER_PRINTERS lists {fn} in {rel}, which prints nothing; drop "
                      "the entry")


def check_put_says():
    """put_one writes its messages through `say!`, never `eprintln!`, so the
    du explorer's delete, which listens with put::heard, shows why a row
    stayed (round 247: stderr is held while the explorer owns the
    terminal, and a failed row only counted)."""
    rel = "src/put.rs"
    text = rust_code((ROOT / rel).read_text(encoding="utf-8"))
    m = re.search(r"(?m)^pub\(crate\) fn put_one\(", text)
    if not m:
        errors.append(f"{rel}: put_one not found; update check_put_says")
        return
    end = re.search(r"(?m)^}", text[m.start():])
    body = text[m.start():m.start() + (end.end() if end else len(text))]
    for k in re.finditer(r"\beprintln!", body):
        line = text.count("\n", 0, m.start() + k.start()) + 1
        errors.append(f"{rel}:{line}: put_one writes with eprintln!; use say! so the du "
                      "explorer can show the message (put::heard)")


def check_scan_rechecks():
    """A fn that removes or restores a Finder Trash or Recycle Bin item
    checks it again just before, or is listed in SCAN_ACTORS with a reason
    (round 246: rm, restore and empty there acted on a scan made before a
    question, and Finder gives a freed name to the next item)."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    actors = set()
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            body, key = text[a:b], (rel, m.group(1))
            if line - 1 in skip:
                continue
            acts = SCAN_ACT.search(body) or (rel in SCAN_FILES and SCAN_REMOVE.search(body))
            if not acts or SCAN_RECHECK.search(body):
                continue
            actors.add(key)
            if key not in SCAN_ACTORS:
                errors.append(f"{rel}:{line}: {key[1]} removes or restores a Finder Trash or "
                              "Recycle Bin item without checking it again; use "
                              "finder_shared::Entry::checked or win_recycle::recheck_item, or "
                              "list it in SCAN_ACTORS with a reason")
    for rel, fn in sorted(set(SCAN_ACTORS) - actors):
        errors.append(f"SCAN_ACTORS lists {fn} in {rel}, which acts on no Finder Trash or "
                      "Recycle Bin item without a check; drop the entry")


DOT_BY_NAME = re.compile(r'Some\(\s*"\.\.?"\s*\)|OsStr::new\(\s*"\.\.?"\s*\)')


def check_dot_operands():
    """`Path::file_name()` never gives "." or "..": it reads `d/.` as `d`
    and gives None for `./` and `d/..`. put compared it with "." and so
    trashed d for `d/.` (round 224). A `.`/`..` test goes through
    safety::is_dot_operand, which reads the operand as typed."""
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"), strings=True)
        for line in sorted({text.count("\n", 0, m.start()) + 1 for m in DOT_BY_NAME.finditer(text)}):
            errors.append(f"{rel}:{line}: compares a path name with '.' or '..', which file_name() never "
                          "gives; use safety::is_dot_operand on the operand as typed")


def check_copy_then_remove():
    """A move across devices copies the tree and then removes the
    original. Only trashdir::move_by_copy does both (copy_recursive, then
    remove_any): it takes back a partial copy, and it keeps a whole copy
    when the removal fails partway (trash-cli #429, round 234). Every fn
    that calls it asks tree_removable first, so a tree this user cannot
    wholly remove is refused before the copy starts, not left half removed
    after it (trash-cli #427, round 225)."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    callers = 0
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            if line - 1 in skip or m.group(1) == "move_by_copy":
                continue
            body = text[a:b]
            if "copy_recursive(" in body and "remove_any(" in body:
                errors.append(f"{rel}:{line}: {m.group(1)} copies with copy_recursive and removes the "
                              "original with remove_any; call trashdir::move_by_copy instead, which "
                              "takes back a partial copy and keeps a whole one")
            move = body.find("move_by_copy(")
            if move < 0:
                continue
            callers += 1
            check = body.find("tree_removable(")
            if check < 0 or check > move:
                errors.append(f"{rel}:{line}: {m.group(1)} calls move_by_copy without tree_removable "
                              "before it; check that the whole tree can go first")
    if not callers:
        errors.append("precheck copy-then-remove check found no caller of move_by_copy; "
                      "the rule no longer matches src and needs updating")


WHOLE_WRITE = re.compile(r"\bfs::write\s*\(|\bFile::create\s*\(|\.truncate\s*\(\s*true\s*\)")


def check_whole_file_writes():
    """A file rtrash writes whole goes through src/file_replace.rs, which
    writes a temporary beside it, syncs it and renames it over the file,
    so a failed write never leaves a cut-off file in place (dua 2.46 kept
    a flame graph when its export failed; round 237). Outside that module
    and outside tests, fs::write, File::create and .truncate(true) are
    refused. Appends and create_new reservations are not whole writes."""
    hits = 0
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"))
        found = list(WHOLE_WRITE.finditer(text))
        hits += len(found)
        if rel == "src/file_replace.rs" or not found:
            continue
        skip = test_mod_lines(text.splitlines())
        for m in found:
            line = text.count("\n", 0, m.start()) + 1
            if line - 1 in skip:
                continue
            errors.append(f"{rel}:{line}: writes a file whole in place; use file_replace::write_whole "
                          "(a file the user asked for) or write_own (a file rtrash keeps), which "
                          "write a temporary and rename it, so a failed write leaves the old file")
    if not hits:
        errors.append("precheck whole-file-write check matched nothing in src; "
                      "the rule no longer matches src and needs updating")


def check_volume_trash_owner():
    """A fn outside the test modules that names this user's volume trash,
    `.Trash-{uid}`, asks `user_trash_problem` (or `ensure_user_trash`,
    which does) before it uses the directory, so a symlink, a directory
    another user planted, or one other users can write to is never put
    into, listed or emptied (trash-cli #433, round 226)."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    named = 0
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"), strings=True)
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            body = text[a:b]
            if line - 1 in skip or '".Trash-{' not in body:
                continue
            named += 1
            if "user_trash_problem(" not in body and "ensure_user_trash(" not in body:
                errors.append(f"{rel}:{line}: {m.group(1)} names a `.Trash-{{uid}}` volume trash without "
                              "user_trash_problem or ensure_user_trash; refuse a symlink, another "
                              "user's directory and one others can write to before using it")
    if not named:
        errors.append("precheck volume-trash owner check found no fn naming `.Trash-{uid}`; "
                      "the rule no longer matches src and needs updating")



SIZES_FNS = {("src/trashdir.rs", "load"), ("src/trashdir.rs", "directorysizes_rewrite")}


def check_directorysizes_paths():
    """Outside the test modules, only DirSizes::load and
    directorysizes_rewrite name the `directorysizes` file. Every read then
    shares one parser, which matches names by their decoded bytes, and
    every update shares one writer (round 233: three hand-rolled updates
    matched a line by its last space-separated word as written, and missed
    lines other tools encoded another way)."""
    starts = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)")
    seen = set()
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"), strings=True)
        skip = test_mod_lines(text.splitlines())
        found = list(starts.finditer(text))
        cuts = [m.start() for m in found] + [len(text)]
        for m, a, b in zip(found, cuts, cuts[1:]):
            line = text.count("\n", 0, a) + 1
            if line - 1 in skip or '"directorysizes"' not in text[a:b]:
                continue
            key = (rel, m.group(1))
            seen.add(key)
            if key not in SIZES_FNS:
                errors.append(f"{rel}:{line}: {m.group(1)} names the directorysizes file; read it "
                              "through trashdir::read_size_lines in DirSizes::load and change it "
                              "through trashdir::directorysizes_rewrite")
    for rel, fn in sorted(SIZES_FNS - seen):
        errors.append(f"precheck directorysizes check found no {fn} in {rel} naming the file; "
                      "the rule no longer matches src and needs updating")


KEY_READ = re.compile(r"\bevent::(read|poll)\s*\(")


def check_key_reads():
    """A browser reads keys through `tui_term::next_key` only, so a key
    every browser shares (Ctrl-L redraw, Ctrl-Z suspend) is handled in
    one place and none of the four event loops can miss it (round 228).
    `event::read` and `event::poll` appear in src/tui_term.rs alone."""
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel == "src/tui_term.rs":
            continue
        text = rust_code(path.read_text(encoding="utf-8"))
        for m in KEY_READ.finditer(text):
            line = text.count("\n", 0, m.start()) + 1
            errors.append(f"{rel}:{line}: calls event::{m.group(1)} directly; read keys with "
                          "tui_term::next_key so the keys every browser shares are handled")


# A prompt reads its answer through src/answer.rs (round 251): stdin read
# line by line, or a yes matched by hand, anywhere else is an error.
PROMPT_READ = re.compile(r"stdin\(\)\s*(?:\.lock\(\)\s*)?\.(?:read_line|lines)\b")
YES_MATCH = re.compile(r'"(?:y|Y|yes|Yes|YES)"\s*\|\s*"(?:y|Y|yes|Yes|YES)"'
                       r"|Some\(b'[yY]'\)")


def check_prompt_answers():
    """Every prompt (empty, rm, restore, put -i, the wsl and budget guards)
    reads its answer with answer::ask or answer::read_reply, so a yes means
    the same everywhere: y or yes in any case, and anything else, a piped n
    or the end of input included, is a no (trash-cli #333). src/answer.rs
    alone reads stdin by the line or spells out what a yes is."""
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel == "src/answer.rs":
            continue
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.splitlines())
        for pat, keep, what in ((PROMPT_READ, False, "reads stdin by the line"),
                                (YES_MATCH, True, "matches a yes by hand")):
            text = rust_code(raw, strings=keep)
            for m in pat.finditer(text):
                line = text.count("\n", 0, m.start()) + 1
                if line - 1 in skip:
                    continue
                errors.append(f"{rel}:{line}: {what}; read prompt answers with answer::ask "
                              "or answer::read_reply so every prompt parses them alike")


# Clippy's empty_line_after_doc_comments fails CI on a `///` comment
# that a blank line parts from its item, and only a build shows it
# (round 251: rm_ask kept the doc of a removed fn above a blank line).
DOC_GAP_CASES = [
    ("gap", "/// a\n\nfn f() {}\n", [1]),
    ("no gap", "/// a\nfn f() {}\n", []),
    ("indented gap", "    /// a\n    /// b\n    \n    fn f() {}\n", [2]),
    ("inner doc", "//! m\n\nuse x;\n", []),
    ("plain comment", "// a\n\nfn f() {}\n", []),
    ("four slashes", "//// banner\n\nfn f() {}\n", []),
    ("in a string", 'let s = "\n/// a\n\n";\n', []),
    ("last line", "fn f() {}\n/// a\n", []),
]


def doc_gap_lines(text):
    """Lines of `text` holding a `///` doc comment with a blank line right
    after it and code further down. A `///` inside a string literal is not a comment: the code
    with comments gone (strings kept) still has it."""
    raw = text.split("\n")
    code = rust_code(text, strings=True).split("\n")
    last = max((k for k, line in enumerate(raw) if line.strip()), default=0)
    hits = []
    for n, line in enumerate(raw[:last]):
        t = line.strip()
        doc = t.startswith("///") and not t.startswith("////")
        if doc and not code[n].strip() and not raw[n + 1].strip():
            hits.append(n + 1)
    return hits


def check_doc_gaps():
    """No `///` doc comment in src/ or tests/ sits above a blank line, and
    the matcher meets every DOC_GAP_CASES case."""
    for what, text, want in DOC_GAP_CASES:
        if doc_gap_lines(text) != want:
            errors.append(f"scripts/precheck.py: doc_gap_lines gets DOC_GAP_CASES '{what}' "
                          "wrong; the doc-gap check is broken")
    for top in ("src", "tests"):
        for path in sorted((ROOT / top).rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            for line in doc_gap_lines(path.read_text(encoding="utf-8")):
                errors.append(f"{rel}:{line}: a blank line follows this doc comment "
                              "(clippy::empty_line_after_doc_comments); remove the gap, or "
                              "make it a // comment if it documents nothing")


# A size sum in the du code saturates (round 252, ncdu #278): a plain
# `+`, `+=` or `.sum()` wraps in release and panics in debug when an
# export or a corrupt stat brings a size near u64::MAX.
SIZE_NAME = (r"(?:disk|apparent|unique|reclaim|length|bytes|dsize|asize|disk_all|base|freed"
             r"|size|loaded_bytes|referenced|left|raw|own|total|cum_dsize)")
SIZE_ADD = re.compile(rf"\b{SIZE_NAME}\s*\+=|\b{SIZE_NAME}\s*\+\s*[\w(]"
                      rf"|[\w)]\s*\+\s*(?:\w+\.)*{SIZE_NAME}\b(?!\s*\()")
SIZE_MUL = re.compile(r"\*\s*512\b")
# `.sum` of anything but lengths in memory (`.len()`), which a usize holds.
BARE_SUM = re.compile(r"(?<!\.len\(\)\))(?<!\s)\s*\.sum\b(?:::<\w+>)?\(\)")
SIZE_SUM_CASES = [
    ("plus-equals", "t.bytes += n;\n", [1]),
    ("plain plus", "let d = a.disk + b.disk;\n", [1]),
    ("plus a size", "let d = 4096 + f.dsize;\n", [1]),
    ("saturating", "t.bytes = t.bytes.saturating_add(n);\n", []),
    ("count", "n.items += 1;\n", []),
    ("index", "let at = off + len;\n", []),
    ("sum", "let d: u64 = rows.iter().map(|r| r.disk).sum();\n", [1]),
    ("turbofish sum", "let d = v.iter().copied().sum::<u64>();\n", [1]),
    ("chained sum", "let d = v\n    .iter()\n    .map(|r| r.disk)\n    .sum();\n", [4]),
    ("len sum", "let n: usize = g.iter().map(|g| g.extras.len()).sum();\n", []),
    ("chained len sum",
     "let n: usize = g\n    .iter()\n    .map(|g| g.extras.len())\n    .sum();\n", []),
    ("size_sum", "let d = du::size_sum(rows.iter().map(|r| r.disk));\n", []),
    ("blocks", "let d = m.blocks() * 512;\n", [1]),
    ("blocks saturating", "let d = m.blocks().saturating_mul(512);\n", []),
    ("comment", "// t.bytes += n;\n", []),
]


def size_sum_lines(text):
    """Lines of `text` that add, sum or scale a size without saturating."""
    code = rust_code(text)
    hits = set()
    for pat in (SIZE_ADD, SIZE_MUL, BARE_SUM):
        for m in pat.finditer(code):
            hits.add(code.count("\n", 0, m.end()) + 1)
    return sorted(hits)


def check_size_sums():
    """Outside tests, src/du*.rs and src/du_fs/ add sizes with
    du::size_sum or saturating_add, and scale blocks with saturating_mul,
    as coreutils du stops at the top; SIZE_SUM_CASES tests the matcher."""
    for what, text, want in SIZE_SUM_CASES:
        if size_sum_lines(text) != want:
            errors.append(f"scripts/precheck.py: size_sum_lines gets SIZE_SUM_CASES '{what}' "
                          "wrong; the size-sum check is broken")
    paths = sorted((ROOT / "src").glob("du*.rs")) + sorted((ROOT / "src" / "du_fs").glob("*.rs"))
    for path in paths:
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.splitlines())
        for line in size_sum_lines(raw):
            if line - 1 not in skip:
                errors.append(f"{rel}:{line}: adds, sums or scales a size without saturating; "
                              "use du::size_sum, saturating_add or saturating_mul (ncdu #278)")


# Every SIZE option reads its value with filters::parse_size (round 255,
# dust #629), so 5mb, 5MB and 5MiB mean one size everywhere. A unit letter
# matched by hand, a B or iB suffix stripped or compared, or a lookup
# string of unit letters anywhere else is an error. util::parse_block_size
# is the one exception: block sizes follow coreutils, where KB is 1000.
SIZE_UNIT = r"(?:[KMGTP](?:i?[Bb])?|[kmgtp]i?[Bb]|[Ii]?[Bb])"
SIZE_ARG_PATS = [
    re.compile(r"(?<![A-Za-z(])b?'[KMGTP]'\s*(?:\|\s*b?'[A-Za-z]'\s*)*=>"),
    re.compile(r'"' + SIZE_UNIT + r'"\s*(?:\|\s*"[A-Za-z]{1,3}"\s*)*=>'),
    re.compile(r"(?:strip_suffix|ends_with|eq_ignore_ascii_case|trim_end_matches)\(\s*"
               r'(?:"(?:[KMGTPkmgtp]?i?[Bb]|[KMGTPkmgtp])"|b?\'[KMGTPkmgtpBb]\')'),
    re.compile(r'"(?:KMG|kmg)'),
]
SIZE_ARG_CASES = [
    ("unit arm", "        'M' => 1 << 20,\n", [1]),
    ("unit arms joined", "        'K' | 'k' => 1024,\n", [1]),
    ("byte unit arm", "        b'G' => 1 << 30,\n", [1]),
    ("suffix arm", '        "MiB" | "MB" => 1 << 20,\n', [1]),
    ("suffix stripped", '    let t = t.strip_suffix("iB").unwrap_or(t);\n', [1]),
    ("byte suffix", "    if v.ends_with('B') {\n", [1]),
    ("letter lookup", '    let p = "KMGTPE".find(c)?;\n', [1]),
    ("key char", "        KeyCode::Char('G') => self.last(),\n", []),
    ("minutes", '        "m" | "min" => 60,\n', []),
    ("escape", "        't' => out.push('\\t'),\n", []),
    ("parse_size call", "    let n = crate::filters::parse_size(v)?;\n", []),
    ("comment", "    // 'M' => 1 << 20,\n", []),
]


def size_arg_lines(text, skip=()):
    """Lines of `text` (0-based numbers in `skip` left out) that parse a
    size unit by hand. Comment lines are left out."""
    hits = []
    for n, line in enumerate(text.split("\n")):
        if n in skip or line.lstrip().startswith("//"):
            continue
        if any(p.search(line) for p in SIZE_ARG_PATS):
            hits.append(n + 1)
    return hits


def fn_lines(lines, name):
    """0-based line numbers of the top-level fn `name`, through its
    closing brace at the start of a line."""
    for k, line in enumerate(lines):
        if re.match(r"pub(?:\([a-z]+\))? fn " + name + r"\b|fn " + name + r"\b", line):
            j = k
            while j < len(lines) and lines[j] != "}":
                j += 1
            return set(range(k, j + 1))
    return set()


def check_size_args():
    """Outside tests, only src/filters.rs reads a size unit (parse_size,
    for every SIZE option and variable), and util::parse_block_size reads
    the coreutils block sizes; SIZE_ARG_CASES tests the matcher."""
    for what, text, want in SIZE_ARG_CASES:
        if size_arg_lines(text) != want:
            errors.append(f"scripts/precheck.py: size_arg_lines gets SIZE_ARG_CASES '{what}' "
                          "wrong; the size-argument check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel == "src/filters.rs":
            continue
        raw = path.read_text(encoding="utf-8")
        lines = raw.split("\n")
        skip = test_mod_lines(lines)
        if rel == "src/util.rs":
            skip |= fn_lines(lines, "parse_block_size")
        for line in size_arg_lines(raw, skip):
            errors.append(f"{rel}:{line}: reads a size unit by hand; parse SIZE values with "
                          "filters::parse_size so every option takes the same units (dust #629)")


REPORT_LIT = re.compile(r"(?<!\w)Report \{")
REPORT_DECL = re.compile(r"(?:\bstruct|\bimpl|\bfor|->)\s*(?:[\w:]*::)?$")
REPORT_FILL_CASES = [
    ("named", "let r = Report {\n    roots,\n    partial: false,\n};\n", []),
    ("filled", "let r = du::Report {\n    roots,\n    ..old.clone()\n};\n", [3]),
    ("nested fill", "let r = Report {\n    opts: ScanOpts {\n        ..o\n    },\n};\n", []),
    ("struct", "pub struct Report {\n    ..\n}\n", []),
    ("return type", "fn f() -> du::Report {\n    ..x\n}\n", []),
    ("crate path", "Ok(crate::du::Report {\n    ..r\n})\n", [2]),
]


def report_fill_lines(text):
    """Lines of `..` fills directly inside a `Report { .. }` literal."""
    hits = []
    for m in REPORT_LIT.finditer(text):
        if REPORT_DECL.search(text[text.rfind("\n", 0, m.start()) + 1:m.start()]):
            continue
        depth, i = 0, m.end() - 1
        while i < len(text):
            c = text[i]
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth == 0:
                    break
            elif c == "\n" and depth == 1 and text[i + 1:].lstrip(" ").startswith(".."):
                hits.append(text.count("\n", 0, i) + 2)
            i += 1
    return hits


def check_report_literals():
    """A du::Report built by hand names every field: a `..other` fill would
    copy a field such as partial or unread from one part into a joined or
    converted report, and a field added later would pass unnoticed.
    REPORT_FILL_CASES tests the matcher."""
    for what, text, want in REPORT_FILL_CASES:
        if report_fill_lines(text) != want:
            errors.append(f"scripts/precheck.py: report_fill_lines gets REPORT_FILL_CASES '{what}' "
                          "wrong; the report-literal check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        for line in report_fill_lines(path.read_text(encoding="utf-8")):
            errors.append(f"{rel}:{line}: fills a du::Report from another with `..`; name every "
                          "field so a new one must be set here too")


# Which functions of src/du_tui.rs may call each walk. Every walk the
# explorer starts goes through App::walk, App::quick or App::spawn_with,
# which refuse while it browses a snapshot (du -f FILE -i).
EXPLORER_WALKS = {
    "scan_any": {"walk", "spawn_with", "new_in"},
    "quick_any": {"quick", "start"},
    "scan_roots": {"scan_any"},
    "scan_view": {"scan_any", "scan_roots"},
    "quick_roots": {"quick_any"},
    "quick_view": {"quick_any"},
    "du::scan": {"scan_view"},
}
WALK_CALL = re.compile(r"(?<![\w:])(du::scan|scan_any|quick_any|scan_roots|scan_view|"
                       r"quick_roots|quick_view)\(")
EXPLORER_WALK_CASES = [
    ("gated", "    fn walk(&self) {\n        scan_any(d, r)\n    }\n", []),
    ("ungated", "    fn go(&mut self) {\n        let v = scan_any(d, r);\n    }\n", [2]),
    ("quick", "    fn back(&mut self) {\n        quick_view(d)\n    }\n", [2]),
    ("definition", "fn scan_view(dir: &Path) -> V {\n    du::scan(&[d], &o)\n}\n", []),
    ("comment", "    fn go(&mut self) {\n        // scan_any(d) is not called\n    }\n", []),
]


def explorer_walk_lines(text, skip=()):
    """Lines that call a walk from a function EXPLORER_WALKS does not
    allow it in. Comment lines and 0-based numbers in `skip` are left out."""
    hits, owner, end = [], None, None
    lines = text.split("\n")
    for n, line in enumerate(lines):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?fn (\w+)", line)
        if m and (owner is None or len(m.group(1)) <= len(end) - 1):
            owner, end = m.group(2), m.group(1) + "}"
            continue
        if owner is not None and line == end:
            owner = None
            continue
        if n in skip or line.lstrip().startswith("//"):
            continue
        for call in WALK_CALL.findall(line):
            if owner not in EXPLORER_WALKS[call]:
                hits.append(n + 1)
    return hits


def check_explorer_walks():
    """The explorer walks only through App::walk, App::quick and
    App::spawn_with (and the scanners those call), so browsing a snapshot
    walks nothing; EXPLORER_WALK_CASES tests the matcher."""
    for what, text, want in EXPLORER_WALK_CASES:
        if explorer_walk_lines(text) != want:
            errors.append(f"scripts/precheck.py: explorer_walk_lines gets EXPLORER_WALK_CASES '{what}' "
                          "wrong; the explorer-walk check is broken")
    path = ROOT / "src" / "du_tui.rs"
    raw = path.read_text(encoding="utf-8")
    for line in explorer_walk_lines(raw, test_mod_lines(raw.split("\n"))):
        errors.append(f"src/du_tui.rs:{line}: walks outside App::walk, App::quick and "
                      "App::spawn_with; go through them so du -f FILE -i never scans (ncdu #247)")


# The explorer moves the totals of views and rows only in these fns, so a
# change carries every total up the chain at once (struct Totals).
CHAIN_TOTAL_FNS = {"carry", "put_row"}
CHAIN_TOTAL = re.compile(r"\.(?:disk|apparent|items)\s*(?:[-+*]=|=(?!=))|"
                         r"&mut\s+[\w.()\[\]&]+\.(?:disk|apparent|items)\b")
CHAIN_TOTAL_CASES = [
    ("carry", "fn carry(v: &mut View) {\n    v.disk = shift(v.disk, a, b);\n}\n", []),
    ("by hand", "    fn drop_row(&mut self) {\n        v.disk -= it.disk;\n    }\n", [2]),
    ("set", "    fn apply_fresh(&mut self) {\n        row.items = n;\n    }\n", [2]),
    ("closure", "fn adjust(v: &mut View) {\n    apply(&mut v.apparent, d);\n}\n", [2]),
    ("compare", "    fn f(&self) {\n        if row.disk == 0 {}\n    }\n", []),
    ("literal", "    fn f() -> Item {\n        Item { disk: 0, items: 1 }\n    }\n", []),
]


def chain_total_lines(text, skip=()):
    """Lines that change a view's or row's disk, apparent or items field
    outside CHAIN_TOTAL_FNS. Comment lines and 0-based `skip` are left out."""
    hits, owner, end = [], None, None
    for n, line in enumerate(text.split("\n")):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?fn (\w+)", line)
        if m and (owner is None or len(m.group(1)) <= len(end) - 1):
            owner, end = m.group(2), m.group(1) + "}"
            continue
        if owner is not None and line == end:
            owner = None
            continue
        if n in skip or line.lstrip().startswith("//"):
            continue
        if owner not in CHAIN_TOTAL_FNS and CHAIN_TOTAL.search(line):
            hits.append(n + 1)
    return hits


def check_chain_totals():
    """In src/du_tui.rs the sizes and item counts of views and rows change
    only in carry and put_row, which move every total of struct Totals at
    once (round 255: deletes moved sizes but not item counts; round 257: a
    rescan moved the apparent size only the way disk use went).
    CHAIN_TOTAL_CASES tests the matcher."""
    for what, text, want in CHAIN_TOTAL_CASES:
        if chain_total_lines(text) != want:
            errors.append(f"scripts/precheck.py: chain_total_lines gets CHAIN_TOTAL_CASES '{what}' "
                          "wrong; the chain-total check is broken")
    raw = (ROOT / "src" / "du_tui.rs").read_text(encoding="utf-8")
    for line in chain_total_lines(raw, test_mod_lines(raw.split("\n"))):
        errors.append(f"src/du_tui.rs:{line}: changes a view or row total by hand; go through "
                      "carry or put_row so every field of Totals moves together")


# Functions that hand out every mount point, or every user's home, which
# may sit on a network share whose server is gone (glib #605). A fn that
# calls one looks at what it gets through mount_probe::probe or
# probe_typed, which give up after RTRASH_MOUNT_WAIT, or is listed here with
# the reason it needs no probe.
MOUNT_LISTERS = re.compile(r"(?<![\w])(mount_points|mounts_from_table|user_homes)\(")
MOUNT_PROBE = re.compile(r"(?<![\w])probe(?:_typed)?\(")
MOUNT_NAMES_ONLY = {
    ("src/list.rs", "run"): "list --volumes prints the mount points and looks at none",
    ("src/kits.rs", "fence"): "the walk of DIR stops at these names and looks at none",
    ("src/du_dev.rs", "devices"): "it hands the mounts to measure, which probes each",
}
MOUNT_PROBE_CASES = [
    ("probed", "fn all() {\n    for mp in mount_points() {\n        probe(&mp, f);\n    }\n}\n",
     []),
    ("bare", "fn all() {\n    for mp in mount_points() {\n        mp.is_dir();\n    }\n}\n",
     [("all", 2)]),
    ("homes", "fn h() {\n    for h in user_homes() {\n        h.exists();\n    }\n}\n",
     [("h", 2)]),
    ("definition", "fn mount_points() -> Vec<PathBuf> {\n    Vec::new()\n}\n", []),
    ("comment", "fn f() {\n    // mount_points() is not called\n}\n", []),
]


def unprobed_mount_lines(text, skip=()):
    """(fn, line) pairs that call a mount lister in a fn that never calls
    probe or probe_typed. Comment lines and 0-based `skip` are left out."""
    calls, probed, owner, end = [], set(), None, None
    for n, line in enumerate(text.split("\n")):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?fn (\w+)", line)
        if m and (owner is None or len(m.group(1)) <= len(end) - 1):
            owner, end = m.group(2), m.group(1) + "}"
            continue
        if owner is not None and line == end:
            owner = None
            continue
        if n in skip or line.lstrip().startswith("//"):
            continue
        if MOUNT_PROBE.search(line):
            probed.add(owner)
        if MOUNT_LISTERS.search(line):
            calls.append((owner, n + 1))
    return [(fn, n) for fn, n in calls if fn not in probed]


def check_mount_probes():
    """Every look at the mounts, or at every user's home, goes through
    mount_probe::probe or probe_typed, so a dead network share cannot hang
    list, empty, status or du --devices (glib #605). MOUNT_PROBE_CASES tests
    the matcher."""
    for what, text, want in MOUNT_PROBE_CASES:
        if unprobed_mount_lines(text) != want:
            errors.append(f"scripts/precheck.py: unprobed_mount_lines gets MOUNT_PROBE_CASES "
                          f"'{what}' wrong; the mount-probe check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        for fn, line in unprobed_mount_lines(raw, test_mod_lines(raw.split("\n"))):
            if (rel, fn) not in MOUNT_NAMES_ONLY:
                errors.append(f"{rel}:{line}: {fn} lists the mounts or homes without "
                              "mount_probe::probe; a dead network share would hang it (glib "
                              "#605), so probe each or add it to MOUNT_NAMES_ONLY with a reason")


# A fn that reads a directory and calls itself grows the stack once per
# level, so a deep tree can overflow it: du --dupes walked that way on
# rayon's 2 MiB stacks (round 260; pdu #243, diskus #27). Each one left has
# a bound on its depth, named here.
BOUNDED_WALKS = {
    ("src/fastdelete.rs", "usage_in"): "USAGE_PATH_DEPTH levels, then deep_usage by descriptor",
    ("src/list.rs", "walk"): "the --depth the user asked for",
    ("src/win_recycle.rs", "write_tree_below"): "the --depth the user asked for",
    ("src/reap_profiles.rs", "walk"): "one level per component of the profile's pattern",
    ("src/reap_profiles.rs", "star"): "max levels for each ** of the pattern",
}
DIR_READ = re.compile(r"(?<![\w])(?:read_dir|readdir|read_dirfd_entries|Dir::open|openat_dir)\(")
RECURSIVE_WALK_CASES = [
    ("recursive", "fn w(d: &Path) {\n    for e in fs::read_dir(d) {\n        w(&e);\n    }\n}\n",
     [("w", 1)]),
    ("by method", "    fn w(&self) {\n        let r = read_dir(p);\n        self.w();\n    }\n",
     [("w", 1)]),
    ("looped", "fn w(d: &Path) {\n    let mut todo = vec![d];\n"
     "    while let Some(d) = todo.pop() {\n        fs::read_dir(d);\n    }\n}\n", []),
    ("no read", "fn f(n: u32) -> u32 {\n    f(n - 1)\n}\n", []),
    ("other fn", "fn walk_dir(d: &Path) {\n    read_dir(d);\n    my_walk_dir(d);\n}\n", []),
    ("comment", "fn w(d: &Path) {\n    read_dir(d);\n    // w(d) once did this\n}\n", []),
]


def recursive_walk_lines(text, skip=()):
    """(fn, line) of each fn that both reads a directory and calls itself,
    by name or through self or Self, nested fns apart. Comment lines and
    0-based `skip` are left out."""
    stack, seen = [], {}
    for n, line in enumerate(text.split("\n")):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?(?:unsafe )?fn (\w+)", line)
        if m and not line.rstrip().endswith(";"):
            stack.append((m.group(2), m.group(1) + "}", n + 1))
            seen[stack[-1]] = [False, False]
            continue
        if stack and line == stack[-1][1]:
            stack.pop()
            continue
        if not stack or n in skip or line.lstrip().startswith("//"):
            continue
        key = stack[-1]
        if re.search(rf"(?<![\w])(?:Self::|self\.)?{key[0]}\(", line):
            seen[key][0] = True
        if DIR_READ.search(line):
            seen[key][1] = True
    return [(k[0], k[2]) for k, (calls, reads) in seen.items() if calls and reads]


def check_bounded_walks():
    """No directory walk recurses without a bound on its depth: one that
    reads a directory and calls itself is in BOUNDED_WALKS with its bound,
    or keeps a list of what is left instead. RECURSIVE_WALK_CASES tests the
    matcher."""
    for what, text, want in RECURSIVE_WALK_CASES:
        if recursive_walk_lines(text) != want:
            errors.append(f"scripts/precheck.py: recursive_walk_lines gets RECURSIVE_WALK_CASES "
                          f"'{what}' wrong; the bounded-walk check is broken")
    found = set()
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        for fn, line in recursive_walk_lines(raw, test_mod_lines(raw.split("\n"))):
            found.add((rel, fn))
            if (rel, fn) not in BOUNDED_WALKS:
                errors.append(f"{rel}:{line}: {fn} reads a directory and calls itself, so a deep "
                              "tree can overflow the stack; walk with a list of what is left, or "
                              "add it to BOUNDED_WALKS with the bound on its depth")
    for rel, fn in sorted(set(BOUNDED_WALKS) - found):
        errors.append(f"scripts/precheck.py: BOUNDED_WALKS names {rel} {fn}, which no longer "
                      "recurses through directories; remove it")


# `metadata(..).is_err()` takes a path that cannot be reached (EACCES on a
# parent) for a missing one: put said "No such file or directory" for a
# denied file on Windows (trash-cli #377), and empty --dangling took every
# record under a denied files/ for dangling (round 261). The same stat
# used as `.is_ok()` treated that failure as "no payload", and
# `status --check --fix` then deleted the records. A nested call such as
# `at(&format!(...))` hid the `$R` check. util::look, util::is_gone and
# util::is_there tell presence from a path that cannot be reached.
_META_ARG = r"(?:[^()]|\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\))*"
METADATA_IS_ERR = re.compile(
    rf"\b(?:symlink_)?metadata\({_META_ARG}\)\s*\.is_(?:err|ok)\(\)"
)
METADATA_IS_ERR_CASES = [
    ("method", "if p.symlink_metadata().is_err() {", True),
    ("fn", "if std::fs::symlink_metadata(&p.join(x)).is_err() {", True),
    ("follows", "let gone = fs::metadata(p).is_err();", True),
    ("is_ok", "if p.symlink_metadata().is_ok() {", True),
    ("is_ok_and", "if p.symlink_metadata().is_ok_and(|m| m.is_file()) {", False),
    ("nested", 'if std::fs::symlink_metadata(at(&format!("$R{rest}"))).is_err() {', True),
    ("helper", "if crate::util::is_gone(&p) {", False),
    ("there", "if crate::util::is_there(&p) {", False),
    ("match", "match fs::symlink_metadata(p) {", False),
]


def check_missing_looks():
    """No code outside the tests decides that a path is missing from a
    failed metadata call: it goes through util::look or util::is_gone,
    which take only ENOENT and ENOTDIR for missing. METADATA_IS_ERR_CASES
    tests the matcher."""
    for what, line, want in METADATA_IS_ERR_CASES:
        if bool(METADATA_IS_ERR.search(line)) != want:
            errors.append(f"scripts/precheck.py: METADATA_IS_ERR gets METADATA_IS_ERR_CASES "
                          f"'{what}' wrong; the missing-path check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        for k, line in enumerate(rust_code(raw).split("\n")):
            if k not in skip and METADATA_IS_ERR.search(line):
                errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: metadata(..).is_err() "
                              "or .is_ok() takes a path that cannot be reached for a missing or "
                              "present one; use crate::util::is_gone, crate::util::is_there or "
                              "crate::util::look")


# A du walk decides on an entry before it opens it: an excluded folder is
# never opened or looked into, since opening one is what brings up the
# macOS privacy prompts (dust #546, pdu #134). The cold-cache probe and
# the --dupes walk opened excluded folders until round 262. Each fn in
# src/du*.rs that opens a directory asks the filters in the same fn
# (FILTER_ASKS), or is in UNFILTERED_OPENS with the reason it may open.
DIR_OPEN = re.compile(r"(?<![\w])(?:read_dir|open_child|Dir::open|Dir::open_follow)\(")
FILTER_ASKS = re.compile(r"(?<![\w])(?:excluded|probe_opens)\(")
UNFILTERED_OPENS = {
    ("src/du.rs", "enter"): "opens a child that stat_entries let through, or a PATH as named",
    ("src/du_dupes.rs", "enters"): "read_level asks the filters first; this opens only a "
                                   "directory on another file system, to tell a kernfs",
    ("src/du_tui.rs", "quick_view"): "lists the directory on screen, which the scan entered",
    ("src/du_git.rs", "find_repos"): "the trash git check of a directory the user asked to trash, "
                                     "not a du scan, so an excluded folder is still the operand",
}
UNFILTERED_OPEN_CASES = [
    ("opens unasked", "fn w(d: &Dir) {\n    let c = d.open_child(n);\n}\n", [("w", 2)]),
    ("asks first", "fn w(d: &Dir) {\n    if f.excluded(c, p, n, true) {\n        return;\n    }\n"
                   "    let c = d.open_child(n);\n}\n", []),
    ("by path", "fn w(d: &Path) {\n    for e in fs::read_dir(d) {}\n}\n", [("w", 2)]),
    ("nested apart", "fn w() {\n    fn v() {\n        excluded(x);\n    }\n"
                     "    let d = Dir::open(p);\n}\n", [("w", 5)]),
    ("comment", "fn w() {\n    // read_dir(d) here\n}\n", []),
]


def unfiltered_open_lines(text, skip=()):
    """(fn, line) of each fn that opens a directory and asks no filter, by
    the first open; nested fns apart. Comment lines and 0-based `skip` are
    left out."""
    stack, seen = [], {}
    for n, line in enumerate(text.split("\n")):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?(?:unsafe )?fn (\w+)", line)
        if m and not line.rstrip().endswith(";"):
            stack.append((m.group(2), m.group(1) + "}", n + 1))
            seen[stack[-1]] = [None, False]
            continue
        if stack and line == stack[-1][1]:
            stack.pop()
            continue
        if not stack or n in skip or line.lstrip().startswith("//"):
            continue
        key = stack[-1]
        if DIR_OPEN.search(line) and seen[key][0] is None:
            seen[key][0] = n + 1
        if FILTER_ASKS.search(line):
            seen[key][1] = True
    return [(k[0], first) for k, (first, asks) in seen.items() if first and not asks]


def check_filtered_opens():
    """No du walk opens a directory before the filters decide on it: each
    fn in src/du*.rs that opens one asks the filters, or is in
    UNFILTERED_OPENS. UNFILTERED_OPEN_CASES tests the matcher."""
    for what, text, want in UNFILTERED_OPEN_CASES:
        if unfiltered_open_lines(text) != want:
            errors.append(f"scripts/precheck.py: unfiltered_open_lines gets UNFILTERED_OPEN_CASES "
                          f"'{what}' wrong; the filtered-open check is broken")
    found = set()
    for path in sorted((ROOT / "src").glob("du*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        for fn, line in unfiltered_open_lines(rust_code(raw), skip):
            found.add((rel, fn))
            if (rel, fn) not in UNFILTERED_OPENS:
                errors.append(f"{rel}:{line}: {fn} opens a directory without asking the filters, "
                              "so an excluded folder gets opened (macOS privacy prompts); ask "
                              "Filter::excluded first, or add it to UNFILTERED_OPENS with why")
    for rel, fn in sorted(set(UNFILTERED_OPENS) - found):
        errors.append(f"scripts/precheck.py: UNFILTERED_OPENS names {rel} {fn}, which no longer "
                      "opens a directory unasked; remove it")


# Termux and other Android sandboxes may deny the mount table (trash-cli
# #348). Each read of it had its own fallback until round 262, and one
# sent every volume to `/`. trashdir::read_mount_table is the one reader
# (with the debug seam RTRASH_TEST_NO_MOUNTS), so a test reaches every
# fallback; no other fn names a mount table path.
MOUNT_TABLE_PATH = re.compile(
    r'"/(?:proc/(?:self/)?(?:mounts|mountinfo)|etc/mtab|proc/filesystems)"')
MOUNT_TABLE_READER = ("src/trashdir.rs", "read_mount_table")
MOUNT_TABLE_CASES = [
    ("reader", 'fn read_mount_table() {\n    const T: &str = "/proc/self/mounts";\n}\n', []),
    ("other fn", 'fn f() {\n    fs::read_to_string("/proc/mounts")\n}\n', [("f", 2)]),
    ("mtab", 'fn g() {\n    let t = "/etc/mtab";\n}\n', [("g", 2)]),
    ("filesystems", 'fn h() {\n    open("/proc/filesystems");\n}\n', [("h", 2)]),
    ("not a table", 'fn k() {\n    let p = "/proc/self/fd";\n}\n', []),
]


def mount_table_lines(text, reader="read_mount_table", skip=()):
    """(fn, line) of each mount table path named outside `reader`.

    `reader` is one function name, or a tuple of names that may read the
    table. 0-based `skip` lines are left out.
    """
    allowed = {reader} if isinstance(reader, str) else set(reader)
    stack, out = [], []
    for n, line in enumerate(text.split("\n")):
        m = re.match(r"(\s*)(?:pub(?:\([a-z]+\))? )?(?:const )?(?:unsafe )?fn (\w+)", line)
        if m and not line.rstrip().endswith(";"):
            stack.append((m.group(2), m.group(1) + "}"))
        elif stack and line == stack[-1][1]:
            stack.pop()
        if n in skip or not MOUNT_TABLE_PATH.search(line):
            continue
        fn = stack[-1][0] if stack else "(top level)"
        if fn not in allowed:
            out.append((fn, n + 1))
    return out


def check_mount_table_reads():
    """Only trashdir::read_mount_table and trashdir::read_mountinfo name a
    mount table path, so every reader goes through their error and the
    debug seam. MOUNT_TABLE_CASES tests the matcher."""
    for what, text, want in MOUNT_TABLE_CASES:
        if mount_table_lines(text) != want:
            errors.append(f"scripts/precheck.py: mount_table_lines gets MOUNT_TABLE_CASES "
                          f"'{what}' wrong; the mount-table check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        reader = (
            ("read_mount_table", "read_mountinfo") if rel == MOUNT_TABLE_READER[0] else ""
        )
        for fn, line in mount_table_lines(rust_code(raw, strings=True), reader, skip):
            errors.append(f"{rel}:{line}: {fn} names a mount table path; read it through "
                          "crate::trashdir::read_mount_table or "
                          "crate::trashdir::read_mountinfo, which Termux may deny "
                          "(trash-cli #348) and tests can fail with RTRASH_TEST_NO_MOUNTS")


# A list of reparse tags misses the rest: du took only symlinks and
# junctions for links, while std and the --dupes walk took every name
# surrogate for a link (round 263; diskus #42, gdu #441). Code outside the
# tests tells a link by du_fs::fileid::is_link, the name-surrogate bit,
# and names no IO_REPARSE_TAG_* constant but where one is declared. One fn
# names a tag that holds data, not a link: fileid::needs_real_size, which
# tells a Compact file by IO_REPARSE_TAG_WOF (gdu #407; REPARSE_TAG_DATA).
REPARSE_TAG_USE = re.compile(r"\bIO_REPARSE_TAG_\w+")
REPARSE_TAG_DECL = re.compile(r"^\s*(?:pub(?:\([a-z]+\))? )?const IO_REPARSE_TAG_\w+\s*:")
REPARSE_TAG_CASES = [
    ("compare", "    tag == IO_REPARSE_TAG_SYMLINK", True),
    ("match", "    IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK => true,", True),
    ("declared", "    pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;", False),
    ("surrogate", "    tag & NAME_SURROGATE != 0", False),
]


REPARSE_TAG_DATA = {"needs_real_size"}
# A restore to another volume makes each link again (34(i)): std's
# is_symlink, the name-surrogate bit, says that it is a link, and the tag
# says which kind to make. These fns read or write that tag.
REPARSE_TAG_REMAKE = {"link_kind", "junction_data"}


def reparse_tag_line(line):
    """Whether `line` uses an IO_REPARSE_TAG_* constant, not declares it."""
    return bool(REPARSE_TAG_USE.search(line)) and not REPARSE_TAG_DECL.match(line)


def check_reparse_links():
    """Code outside the tests tells a link from its reparse tag only through
    du_fs::fileid::is_link. REPARSE_TAG_CASES tests the matcher."""
    for what, line, want in REPARSE_TAG_CASES:
        if reparse_tag_line(line) != want:
            errors.append(f"scripts/precheck.py: reparse_tag_line gets REPARSE_TAG_CASES "
                          f"'{what}' wrong; the reparse-link check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not reparse_tag_line(line):
                continue
            if enclosing_fn(lines, k) not in REPARSE_TAG_DATA | REPARSE_TAG_REMAKE:
                errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: a reparse tag decides "
                              "here; a list of tags misses the rest, so tell a link by "
                              "du_fs::fileid::is_link (the name-surrogate bit)")


# A trash seen through a bind mount has two paths and one device and inode;
# a set of paths listed it twice (trash-cli #301 and #341, gtrash #20). A fn
# that returns a list of trash roots drops repeats through
# trashdir::RootSet::first, never a set or dedup of its own.
# ROOT_SET_CASES tests the matcher.
ROOT_LIST_FN = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)[^{]*->\s*Vec<(?:trashdir::)?TrashDir>")
OWN_DEDUP = re.compile(r"\b(?:HashSet|BTreeSet)\b|\.dedup(?:_by\w*)?\(")
ROOT_SET_CASES = [
    ("paths", "pub fn all() -> Vec<TrashDir> {\n    let mut seen = HashSet::new();\n}", 1),
    ("dedup", "fn roots() -> Vec<trashdir::TrashDir> {\n    v.dedup();\n}", 1),
    ("rootset", "pub fn all() -> Vec<TrashDir> {\n    let mut seen = RootSet::default();\n}", 0),
    ("other", "fn names() -> Vec<String> {\n    let mut seen = HashSet::new();\n}", 0),
]


def own_dedup_lines(code):
    """0-based lines where a fn returning trash roots dedups on its own."""
    lines = code.split("\n")
    hits = []
    for line in lines:
        m = ROOT_LIST_FN.match(line)
        if m:
            body = sorted(fn_lines(lines, m.group(1)))
            hits.extend(j for j in body if OWN_DEDUP.search(lines[j]))
    return hits


def check_trash_root_sets():
    """Lists of trash roots drop repeats by device and inode (RootSet)."""
    for what, text, want in ROOT_SET_CASES:
        if len(own_dedup_lines(text)) != want:
            errors.append(f"scripts/precheck.py: own_dedup_lines gets ROOT_SET_CASES '{what}' "
                          "wrong; the trash-root set check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        for k in own_dedup_lines(rust_code(path.read_text(encoding="utf-8"))):
            errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: a list of trash roots "
                          "drops repeats on its own; a bind mount shows one trash at two paths, "
                          "so use trashdir::RootSet::first (device and inode)")


# gdu #439: the du walk threads meet the links of a file in any order, so
# the first sighting gave a different folder the file's size from run to
# run, and an ncdu export read back gave it to whichever link it wrote
# first. du::credits_first is the one rule: Ctx::counts_here applies it in
# a scan, counts_metered is that same early return on a second walk, and
# du::LinkCredit applies it to a saved tree (du_ncdu::Builder). A link
# dedupe anywhere else in src/du*.rs (first_link, an inode set insert)
# decides by order again. LINK_CREDIT_OK names the deciders and the inode
# sets that credit no folder size. LINK_CREDIT_CASES tests the matcher.
LINK_CREDIT = re.compile(r"\.first_link\s*\(|\bseen\.insert\s*\([^)]*\bino\b"
                         r"|\.(?:insert|entry)\s*\(\s*\([^)]*\bino\b"
                         r"|\.(?:insert|entry)\s*\(\s*[^(),\n]*\bino\b\s*\)")
LINK_CREDIT_OK = {
    ("src/du.rs", "counts_here"), ("src/du.rs", "counts_metered"),
    ("src/du.rs", "first_link"),
    ("src/du.rs", "counts_at_path"),  # Ctx::counts_at_path, behind counts_here
    ("src/du.rs", "insert"),  # LinkSet::insert, behind first_link
    ("src/du.rs", "first_links"),  # LinkSet::first_links, behind counts_here_all
    ("src/du.rs", "see_in"),  # inode key of a file on the root device
    # (dev, ino) entry of a file on another device, behind see_in.
    ("src/du.rs", "see_foreign"),
    ("src/du_dupes.rs", "one_per_inode"),  # groups names; no sizes
    ("src/du_ncdu_bin.rs", "leaf"),  # ncdu's own per-directory sizes
}
LINK_CREDIT_CASES = [
    ("ctx", "        let first = ctx.first_link(&m);", True),
    ("set", "        self.seen.first_link(st)", True),
    ("pair", "        if linked && !self.seen.insert((dev, f.ino)) {", True),
    ("follow", "            m.ino == 0 || ctx.seen.insert(m.dev, m.ino)", True),
    ("entry", "        let l = links.entry((st.dev, st.ino)).or_insert(0);", True),
    ("inode", "        match here.entry(st.ino) {", True),
    ("pair call", "        dirs.insert(st.dev, st.ino);", False),
    ("routed", "            ctx.counts_here(&m, || path.join(du_fs::os(name)))", False),
    ("device", "        if size == 0 || !seen.insert(dev) {", False),
]


def check_link_credit():
    """In src/du*.rs, only du::credits_first decides which link counts."""
    for what, line, want in LINK_CREDIT_CASES:
        if bool(LINK_CREDIT.search(line)) != want:
            errors.append(f"scripts/precheck.py: LINK_CREDIT gets LINK_CREDIT_CASES '{what}' "
                          "wrong; the link-credit check is broken")
    for path in sorted((ROOT / "src").glob("du*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not LINK_CREDIT.search(line):
                continue
            if (rel, enclosing_fn(lines, k)) in LINK_CREDIT_OK:
                continue
            errors.append(f"{rel}:{k + 1}: a hard link counted where it is met first goes to "
                          "whichever path came first; use Ctx::counts_here in a scan or "
                          "du::LinkCredit for a saved tree (du::credits_first)")


# Round 312: on Unix the claims compare paths as bytes (plain_joined_first),
# with the separator below every other byte. That is the order by component
# only for paths built one listed name at a time below the root, with no `.`
# and no doubled or trailing separator, and in a release build nothing
# checks it. Those paths come from Ctx::below_root. plain_joined_first is
# called only from retarget, retarget from see_in and from see_foreign,
# see_foreign only from see_in, see_in only from claim and claim_all, and
# those only from a fn that takes its dir from below_root.
# CLAIM_PATH finds the common forms: a method call, a path call such as
# `LinkClaims::claim(`, several on one line, and plain_joined_first named
# without a call (a fn pointer). CLAIM_PATH_CASES tests it.
CLAIM_PATH = re.compile(
    r"\b(plain_joined_first)\b|\b(see_in|retarget|see_foreign)\s*\("
    r"|(?:\.|::)\s*(claim)(?:_all)?\s*\(")
CLAIM_PATH_CALLERS = {
    "plain_joined_first": {"retarget"},
    "see_in": {"claim", "claim_all"},
    "retarget": {"see_foreign", "see_in"},
    "see_foreign": {"see_in"},
    "claim": {"counts_at_path", "counts_here_all"},
}
CLAIM_PATH_CASES = [
    ("plain", "                let first = plain_joined_first(dir, name, &claim.smallest);",
     ["plain_joined_first"]),
    ("see", "                first[k] = Self::see_in(&mut map, &sts[k], dir, name(k));", ["see_in"]),
    ("retarget", "            Entry::Occupied(o) => Self::retarget(o.into_mut(), dir, name),",
     ["retarget"]),
    ("claim", "        self.claims.claim(st, dir, name)", ["claim"]),
    ("all", "            self.claims.claim_all(sts, self.below_root(dir), name)", ["claim"]),
    ("ufcs", "        LinkClaims::claim(&mut self.claims, st, dir, name)", ["claim"]),
    ("ufcs all", "        LinkClaims::claim_all(&mut c, sts, dir, name)", ["claim"]),
    ("two", "        let (a, b) = (c.claim(st, d, n), c.claim(st, e, n));", ["claim", "claim"]),
    ("mixed", "        let f = see_in(m, st, d, n) && plain_joined_first(d, n, o);",
     ["see_in", "plain_joined_first"]),
    ("pointer", "        let f: fn(&Path, &CStr, &Path) -> bool = plain_joined_first;",
     ["plain_joined_first"]),
    ("decl", "fn plain_joined_first(dir: &Path, name: &CStr, other: &Path) -> bool {", []),
    ("const decl", "pub(crate) const fn plain_joined_first(dir: &Path) -> bool {", []),
    ("unsafe decl", "    unsafe fn see_in(map: &mut InoMap<Claim>, st: &du_fs::Stat) -> bool {", []),
    ("name", "    let n = claim_name(&dir, stem);", []),
]


def claim_path_callees(line):
    """The claim-path fns that `line` calls or names, in order. A fn's own
    declaration (`fn NAME`, with any qualifiers before `fn`) is neither."""
    found = []
    for m in CLAIM_PATH.finditer(line):
        if re.search(r"\bfn\s+$", line[:m.start()]):
            continue
        found.append(m.group(1) or m.group(2) or m.group(3))
    return found


def check_claim_paths():
    """The byte compare of claim paths sees only paths from below_root."""
    for what, line, want in CLAIM_PATH_CASES:
        if claim_path_callees(line) != want:
            errors.append(f"scripts/precheck.py: claim_path_callees gets CLAIM_PATH_CASES '{what}' "
                          "wrong; the claim-path check is broken")
    for path in sorted((ROOT / "src").glob("du*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip:
                continue
            for callee in claim_path_callees(line):
                caller = enclosing_fn(lines, k)
                if caller in CLAIM_PATH_CALLERS[callee] and (
                        callee != "claim" or "below_root(" in enclosing_fn_text(lines, k)):
                    continue
                errors.append(f"{rel}:{k + 1}: {callee} in {caller or 'no fn'} may see a path not "
                              "from Ctx::below_root; the claims compare paths as bytes, which is Path "
                              "order only for below-root paths built a name at a time, so reach them "
                              "through Ctx::counts_here")


# dua #410 and #406: a Win32 call refuses a path of 260 characters or more
# unless it carries the verbatim prefix. util::win_path adds it from
# util::WIN_LONG units on; util::win_text converts a name that is not a
# path. An encode_wide anywhere else in src/ builds a wide path by hand and
# fails on a deep folder. WIN_PATH_OK names the converters and os_bytes,
# which writes WTF-8 for a key, not for Win32. WIN_PATH_CASES tests it.
WIN_WIDE = re.compile(r"\.encode_wide\s*\(")
WIN_PATH_OK = {("src/util.rs", "win_path"), ("src/util.rs", "win_text"),
               ("src/util.rs", "os_bytes")}
WIN_PATH_CASES = [
    ("chain", "    let w: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();", True),
    ("split", "                    .encode_wide()", True),
    ("helper", "    let w = crate::util::win_path(path);", False),
]


def check_win_paths():
    """Outside util's converters, nothing in src/ builds a wide string."""
    for what, line, want in WIN_PATH_CASES:
        if bool(WIN_WIDE.search(line)) != want:
            errors.append(f"scripts/precheck.py: WIN_WIDE gets WIN_PATH_CASES '{what}' wrong; "
                          "the Windows path check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not WIN_WIDE.search(line):
                continue
            if (rel, enclosing_fn(lines, k)) in WIN_PATH_OK:
                continue
            errors.append(f"{rel}:{k + 1}: a wide string built by hand has no verbatim prefix, "
                          "so a path of 260 characters or more fails; use util::win_path (or "
                          "util::win_text for a name that is not a path)")


# gdu #407: on Windows the allocation size of a file that NTFS compression
# or Compact (WOF) packed is not its disk use. du_fs::fileid::needs_real_size
# says which files those are; GetCompressedFileSizeW gives their real size.
# A function that reads an allocation size and never asks it counts such a
# file at its full size. ALLOC_CASES tests the matcher. ALLOC_REPORT names
# the fns that only report sizes and count nothing: the 34(j) size report
# (du_fs windows size_probe) and the listing entry it prints (fileid
# listed).
ALLOC_REPORT = {("src/du_fs/windows.rs", "size_probe"), ("src/du_fs.rs", "listed")}
ALLOC_READ = re.compile(r"\bAllocationSize\b|\ballocation_size\s*\)")
ALLOC_CASES = [
    ("std", "    let mut allocated = std_info.AllocationSize.max(0) as u64;", True),
    ("listing", "    let a = i64_at(rec, offset_of!(I, allocation_size));", True),
    ("field", "        pub allocation_size: i64,", False),
]


def enclosing_fn_text(lines, k):
    """Lines from the fn declared at or above 0-based `k` to the next fn."""
    decl = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?fn\s+\w+")
    start = k
    while start > 0 and not decl.match(lines[start]):
        start -= 1
    end = k + 1
    while end < len(lines) and not decl.match(lines[end]):
        end += 1
    return "\n".join(lines[start:end])


def check_compressed_sizes():
    """Each fn in src/ that reads an allocation size asks needs_real_size."""
    for what, line, want in ALLOC_CASES:
        if bool(ALLOC_READ.search(line)) != want:
            errors.append(f"scripts/precheck.py: ALLOC_READ gets ALLOC_CASES '{what}' wrong; "
                          "the compressed-size check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not ALLOC_READ.search(line):
                continue
            if "needs_real_size(" in enclosing_fn_text(lines, k):
                continue
            if (rel, enclosing_fn(lines, k)) in ALLOC_REPORT:
                continue
            errors.append(f"{rel}:{k + 1}: an allocation size read without needs_real_size counts "
                          "a compressed or Compact file at its full size; check "
                          "du_fs::fileid::needs_real_size and use GetCompressedFileSizeW")

# trash-cli #354: a blocking flock hangs without a word behind a long empty
# or a process stuck on a dead mount. The trash lock waits in
# trashdir::wait_for_lock, which names the trash after a second and gives up
# after RTRASH_LOCK_WAIT. A flock, lockf or F_SETLKW call anywhere else in
# src/ may block for good. LOCK_CALL_CASES tests the matcher.
LOCK_CALL = re.compile(r"\blibc::(?:flock|lockf)\s*\(|\bF_SETLKW\b")
LOCK_CALLERS = {"acquire_flags", "wait_for_lock"}
LOCK_CALL_CASES = [
    ("flock", "    let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };", True),
    ("lockf", "    libc::lockf(fd, libc::F_LOCK, 0);", True),
    ("setlkw", "    libc::fcntl(fd, libc::F_SETLKW, &fl);", True),
    ("flag", "    Self::acquire_flags(root, libc::LOCK_EX, at)", False),
]


# 34(i): win_recycle::copy_tree walked a folder and handed a junction to
# fs::copy, which copies through a link or fails on one half way. A fn in
# src/ that walks folders (read_dir) and copies files (fs::copy) checks
# is_symlink() and makes a link again instead. LINK_COPY_CASES tests it.
LINK_COPY_CASES = [
    ("through", "fn c(s: &Path) {\n    for e in fs::read_dir(s)? {}\n    fs::copy(&a, &b)?;\n}", 1),
    ("remade", "fn c(s: &Path) {\n    if m.is_symlink() {}\n    fs::read_dir(s)?;\n"
               "    std::fs::copy(&a, &b)?;\n}", 0),
    ("one file", "fn c() {\n    fs::copy(&a, &b)?;\n}", 0),
]


def link_copy_errors(text):
    """The 1-based lines of fns in `text` that walk, copy and skip links."""
    lines = text.split("\n")
    decl = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?fn\s+\w+")
    starts = [k for k, line in enumerate(lines) if decl.match(line)] + [len(lines)]
    bad = []
    for a, b in zip(starts, starts[1:]):
        body = "\n".join(lines[a:b])
        if "read_dir(" in body and re.search(r"\bfs::copy\(", body) \
                and "is_symlink()" not in body:
            bad.append(a + 1)
    return bad


def check_link_copies():
    """A fn that walks folders and copies files makes each link again."""
    for what, text, want in LINK_COPY_CASES:
        if len(link_copy_errors(text)) != want:
            errors.append(f"scripts/precheck.py: link_copy_errors gets LINK_COPY_CASES '{what}' "
                          "wrong; the link copy check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        for line in link_copy_errors(rust_code(raw)):
            if line - 1 in skip:
                continue
            errors.append(f"{path.relative_to(ROOT).as_posix()}:{line}: this fn walks folders and "
                          "copies files but never checks is_symlink(); fs::copy goes through a "
                          "link, so make the link again (win_recycle::copy_link)")


# gdu #289 and 34(h): the table, the tree and the explorer each sorted
# largest first with their own comparator, and a copy can drift from the
# others. Every du ranking goes through du::rank. In src/du*.rs and
# src/du_fs/, test code aside, a `.cmp(` whose receiver names the second
# value of a pair (b or y) and whose argument names the first (a or x)
# puts the larger first; only the fns in RANK_FNS may do that.
# RANK_CASES tests the matcher.
RANK_FNS = {("src/du.rs", "rank")}
RANK_CASES = [
    ("inline", "v.sort_by(|a, b| b.key(s).cmp(&a.key(s)).then_with(|| a.path.cmp(&b.path)));", 1),
    ("split", "let f = |x: &C, y: &C| {\n    key(y)\n        .cmp(&key(x))\n};", 1),
    ("field", "g.sort_by(|a, b| {\n    b.reclaim\n        .cmp(&a.reclaim)\n});", 1),
    ("by name", "v.sort_by(|a, b| a.path.cmp(&b.path));", 0),
    ("ranked", "v.sort_by(|a, b| rank_items(a, b, sort));", 0),
    ("tuple", "g.sort_by(|a, b| (a.mtime, &a.path).cmp(&(b.mtime, &b.path)));", 0),
]
RANK_IDENT = re.compile(r"(?<![\w.])([A-Za-z_]\w*)")


def cmp_receiver(text, i):
    """The receiver of the `.cmp(` whose dot is at `i`: a chain of names,
    calls and fields, across line breaks before a dot."""
    j = i
    while j > 0:
        c = text[j - 1]
        if c.isspace():
            k = j - 1
            while k > 0 and text[k - 1].isspace():
                k -= 1
            if k > 0 and (text[k - 1] == "." or text[j:j + 1] == "."):
                j = k
                continue
            break
        if c == ")":
            depth, k = 0, j - 1
            while k >= 0:
                depth += {")": 1, "(": -1}.get(text[k], 0)
                if depth == 0:
                    break
                k -= 1
            j = k
            continue
        if c.isalnum() or c in "_.:&*":
            j -= 1
            continue
        break
    return text[j:i]


def cmp_argument(text, i):
    """The argument of the `.cmp(` whose dot is at `i`."""
    k = text.index("(", i)
    depth = 0
    for e in range(k, len(text)):
        depth += {"(": 1, ")": -1}.get(text[e], 0)
        if depth == 0:
            return text[k + 1:e]
    return text[k + 1:]


def rank_errors(text):
    """The 0-based lines of `text` with a comparison that ranks larger
    first."""
    bad = []
    for m in re.finditer(r"\.\s*cmp\(", text):
        recv = set(RANK_IDENT.findall(cmp_receiver(text, m.start())))
        arg = set(RANK_IDENT.findall(cmp_argument(text, m.start())))
        if ("b" in recv and "a" in arg) or ("y" in recv and "x" in arg):
            bad.append(text.count("\n", 0, m.start()))
    return bad


def check_rank_order():
    """Every du ranking orders through du::rank."""
    for what, text, want in RANK_CASES:
        if len(rank_errors(text)) != want:
            errors.append(f"scripts/precheck.py: rank_errors gets RANK_CASES '{what}' wrong; "
                          "the rank order check is broken")
    src = ROOT / "src"
    paths = sorted(src.glob("du*.rs")) + sorted((src / "du_fs").rglob("*.rs"))
    for path in paths:
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        code = rust_code(raw)
        lines = code.split("\n")
        for k in rank_errors(code):
            if k in skip or (rel, enclosing_fn(lines, k)) in RANK_FNS:
                continue
            errors.append(f"{rel}:{k + 1}: a comparator that puts the larger first; rank "
                          "through du::rank or du::rank_items, so every du list breaks ties "
                          "the same way (gdu #289)")


# 34(j): the Compact test asserted only `disk < 1 << 19`, so a du that
# gave a Compact file a disk use of 0 passed it. In tests/, an assert that
# puts a disk size below a bound also puts it above 0 (`0 < disk && ..`).
# DISK_CEILING_CASES tests the matcher.
DISK_CEILING = re.compile(r"\bassert!\(\s*\w*disk\w*\s*<")
DISK_CEILING_CASES = [
    ("ceiling", "        assert!(disk < 1 << 19, \"{name}: disk {disk}: {j}\");", True),
    ("both", "        assert!(0 < disk && disk < apparent, \"{name}\");", False),
    ("floor", "        assert!(disk > 0, \"{j}\");", False),
]


def check_disk_floors():
    """A test assert that caps a disk size also wants it above 0."""
    for what, line, want in DISK_CEILING_CASES:
        if bool(DISK_CEILING.search(line)) != want:
            errors.append(f"scripts/precheck.py: DISK_CEILING gets DISK_CEILING_CASES '{what}' "
                          "wrong; the disk floor check is broken")
    for path in sorted((ROOT / "tests").rglob("*.rs")):
        lines = rust_code(path.read_text(encoding="utf-8")).split("\n")
        for k, line in enumerate(lines):
            if DISK_CEILING.search(line):
                errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: a disk size checked "
                              "only against a ceiling passes when du gives 0; assert "
                              "0 < disk && disk < N")


# 35(a): reap on Windows counted each file at its length, so a cache of
# packed or online-only files counted in full while du gave what it takes
# (gdu #407 and #688). Each size count outside the du walk reads
# du_fs::disk_bytes, which agrees with the walk on every system. In src/
# outside du*.rs, du_fs/ and test modules, a read of `.blocks()` or of
# `st_blocks` is refused unless its fn is in DISK_READ_FNS, with a reason.
# DISK_READ_CASES tests the matcher.
DISK_READ = re.compile(r"\.blocks\(\)|\bst_blocks\b")
DISK_READ_FNS = {
    # Copy hints: the blocks of the source tell a sparse copy apart.
    ("src/trashdir.rs", "copy_file_at"),
    ("src/trashdir.rs", "copy_file_data"),
    # The descriptor walk past PATH_MAX holds a raw fstatat result, whose
    # blocks are what disk_bytes gives on Unix.
    ("src/fastdelete.rs", "deep_usage"),
    # The RTRASH_TEST_FS seam (debug builds) keeps the count its tests set.
    ("src/space.rs", "disk_bytes"),
}
DISK_READ_CASES = [
    ("method", "    let own = meta.blocks().saturating_mul(512);", True),
    ("raw", "        let own = (st.st_blocks as u64).saturating_mul(512);", True),
    ("helper", "    let own = crate::du_fs::disk_bytes(path, &meta);", False),
    ("field", "    let n = st.blocks;", False),
]


def check_disk_reads():
    """Size counts outside the du walk read du_fs::disk_bytes."""
    for what, line, want in DISK_READ_CASES:
        if bool(DISK_READ.search(line)) != want:
            errors.append(f"scripts/precheck.py: DISK_READ gets DISK_READ_CASES '{what}' wrong; "
                          "the disk read check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel.startswith("src/du"):
            continue
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not DISK_READ.search(line):
                continue
            if (rel, enclosing_fn(lines, k)) in DISK_READ_FNS:
                continue
            errors.append(f"{rel}:{k + 1}: a size count that reads blocks itself; use "
                          "du_fs::disk_bytes, which counts packed and online-only Windows files "
                          "as du does (35(a))")


# 35(c): the listing stats differed from a stat by path four times (the
# macOS bulk layout, Windows file id 0, the hidden Compact reparse point
# and the hollow file), each found by a user. A fn in src/du_fs* outside
# tests that hands the walk a listing stat (push_with_stat or restat) is
# listed in LISTING_PARSERS by (file, module, fn), and du_fs.rs keeps
# PARITY_TEST, which compares each such stat with lstat on every system.
# LISTING_STAT_CASES tests the matcher.
LISTING_STAT = re.compile(r"\.(?:push_with_stat|restat)\(")
LISTING_PARSERS = {
    ("src/du_fs.rs", "bulk", "parse"),
    ("src/du_fs.rs", "fileid", "parse"),
    ("src/du_fs/windows.rs", "", "entries_upto"),
}
PARITY_TEST = "fn the_walk_stat_of_each_entry_matches_a_stat_by_path()"
LISTING_STAT_CASES = [
    ("push", "            out.push_with_stat(name, kind, stat);", True),
    ("restat", "        out.restat(|name| lstat(&self.path.join(os(name))).ok());", True),
    ("define", "    fn push_with_stat(&mut self, name: &[u8], kind: Kind) {", False),
    ("plain", "            out.push(name, kind);", False),
]


def enclosing_mod(lines, k):
    """The name of the last top-level `mod x {` at or above line `k`."""
    for j in range(k, -1, -1):
        m = re.match(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{", lines[j])
        if m:
            return m.group(1)
    return ""


def check_listing_parsers():
    """Every listing parser that returns stats is named and tested."""
    for what, line, want in LISTING_STAT_CASES:
        if bool(LISTING_STAT.search(line)) != want:
            errors.append(f"scripts/precheck.py: LISTING_STAT gets LISTING_STAT_CASES '{what}' "
                          "wrong; the listing parser check is broken")
    paths = [ROOT / "src/du_fs.rs", *sorted((ROOT / "src/du_fs").glob("*.rs"))]
    for path in paths:
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not LISTING_STAT.search(line):
                continue
            key = (rel, enclosing_mod(lines, k), enclosing_fn(lines, k))
            if key not in LISTING_PARSERS:
                errors.append(f"{rel}:{k + 1}: a listing that hands du a stat; add {key} to "
                              "LISTING_PARSERS in scripts/precheck.py and make sure "
                              "du_fs::tests::the_walk_stat_of_each_entry_matches_a_stat_by_path "
                              "runs where it builds (35(c))")
    lines = (ROOT / "src/du_fs.rs").read_text(encoding="utf-8").split("\n")
    at = [k for k, line in enumerate(lines) if PARITY_TEST in line]
    if not at or lines[at[0] - 1].strip() != "#[test]" or "#[cfg" in lines[at[0] - 2]:
        errors.append("src/du_fs.rs: no test the_walk_stat_of_each_entry_matches_a_stat_by_path "
                      "for every system; it compares each listing stat with lstat (35(c))")


# 35(e): du refused its flag pairs in sixteen hand-written checks, and a
# new mode had to be added to each one, with a test per pair. Now each pair
# is a row of du::MODE_CONFLICTS, which du::mode_conflict reads, and one
# test runs every row. In src/du.rs outside comments and tests, a refusal
# phrase (PAIR_REFUSAL) outside mode_conflict is refused.
# PAIR_REFUSAL_CASES tests the matcher.
PAIR_REFUSAL = re.compile(r"it takes no|mutually exclusive|does not combine with|, not both")
PAIR_REFUSAL_CASES = [
    ("takes", '    "{prog}: --stacks prints folded stacks; it takes no -o"', True),
    ("exclusive", '    eprintln!("{prog}: --json and --pick are mutually exclusive");', True),
    ("both", '    eprintln!("{prog}: give -s or --skip-total, not both");', True),
    ("path", '    eprintln!("{prog}: --devices lists file systems and reads no PATH");', False),
]


def check_pair_refusals():
    """du refuses a pair of flags only through its conflict table."""
    for what, line, want in PAIR_REFUSAL_CASES:
        if bool(PAIR_REFUSAL.search(line)) != want:
            errors.append(f"scripts/precheck.py: PAIR_REFUSAL gets PAIR_REFUSAL_CASES '{what}' "
                          "wrong; the pair refusal check is broken")
    raw = (ROOT / "src/du.rs").read_text(encoding="utf-8").split("\n")
    skip = test_mod_lines(raw)
    for k, line in enumerate(raw):
        if k in skip or line.lstrip().startswith("//") or not PAIR_REFUSAL.search(line):
            continue
        if enclosing_fn(raw, k) != "mode_conflict":
            errors.append(f"src/du.rs:{k + 1}: a refusal of two flags written by hand; add a row "
                          "to du::MODE_CONFLICTS, which the every-pair test runs (35(e))")


def enclosing_fn(lines, k):
    """The name of the last fn declared at or above 0-based line `k`."""
    for j in range(k, -1, -1):
        m = re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?fn\s+(\w+)", lines[j])
        if m:
            return m.group(1)
    return ""


def check_lock_waits():
    """Outside the tests, only the trash lock code calls flock."""
    for what, line, want in LOCK_CALL_CASES:
        if bool(LOCK_CALL.search(line)) != want:
            errors.append(f"scripts/precheck.py: LOCK_CALL gets LOCK_CALL_CASES '{what}' wrong; "
                          "the lock-wait check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        lines = rust_code(raw).split("\n")
        for k, line in enumerate(lines):
            if k in skip or not LOCK_CALL.search(line) or enclosing_fn(lines, k) in LOCK_CALLERS:
                continue
            errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: a file lock taken outside "
                          "TrashLock may wait for good; take it through trashdir::TrashLock")


# A path in a message goes through util::err_path (stderr) or
# util::term_path (stdout), which turn control characters into `?` on a
# terminal. A bare `.display()` or `.to_string_lossy()` in a print macro
# let a file name write escape sequences to the terminal (dua #365; 147
# such calls before round 265). PRINT_PATH_CASES tests the matcher.
PRINT_MACRO = re.compile(r"\b(?:e?println|e?print|say)!\s*\(")
RAW_PATH = re.compile(r"\.(?:display|to_string_lossy)\(\)")
PRINT_PATH_CASES = [
    ("display", 'eprintln!("{prog}: cannot read \'{}\': {e}", p.display());', 1),
    ("lossy", 'say!("{prog}: {}", name.to_string_lossy());', 1),
    ("split", 'println!(\n    "{}",\n    root.display()\n);', 1),
    ("routed", 'eprintln!("{prog}: \'{}\'", crate::util::err_path(&p));', 0),
    ("format", 'let s = format!("{}", p.display());', 0),
]


def raw_print_paths(code):
    """0-based lines of print macros whose arguments show a path raw."""
    hits = []
    for m in PRINT_MACRO.finditer(code):
        depth, j = 1, m.end()
        while j < len(code) and depth:
            depth += {"(": 1, ")": -1}.get(code[j], 0)
            j += 1
        if RAW_PATH.search(code[m.start():j]):
            hits.append(code.count("\n", 0, m.start()))
    return hits


def check_message_paths():
    """No print macro outside the tests shows a path raw."""
    for what, text, want in PRINT_PATH_CASES:
        if len(raw_print_paths(rust_code(text))) != want:
            errors.append(f"scripts/precheck.py: raw_print_paths gets PRINT_PATH_CASES '{what}' "
                          "wrong; the message-path check is broken")
    for path in sorted((ROOT / "src").rglob("*.rs")):
        raw = path.read_text(encoding="utf-8")
        skip = test_mod_lines(raw.split("\n"))
        for k in raw_print_paths(rust_code(raw)):
            if k not in skip:
                errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: a print macro shows a "
                              "path raw; use crate::util::err_path (stderr) or term_path (stdout)")


# Btrfs decides at writeback which blocks it compresses (a range of one
# block goes out plain), so a test that asserts the exact count of encoded
# bytes fails at random: main CI 39154329766 got 16769024 for 2 * 8 MiB.
# ENCODED_EXACT_CASES tests the matcher.
ENCODED_EXACT_CASES = [
    ("exact", 'assert_eq!(\n    num(&j, "\\"shared\\":{", "encoded"),\n    2 * mib8,\n);', 1),
    ("bounded", 'let encoded = num(&j, "x", "encoded");\nassert!(encoded > 14 << 20);', 0),
    ("other", 'assert_eq!(num(&j, "x", "distinct"), mib8);', 0),
]


def exact_encoded_lines(code):
    """0-based lines where an assert_eq! or assert_ne! names "encoded"."""
    hits = []
    for m in re.finditer(r"\bassert_(?:eq|ne)!\(", code):
        depth, j = 1, m.end()
        while j < len(code) and depth:
            depth += {"(": 1, ")": -1}.get(code[j], 0)
            j += 1
        if '"encoded"' in code[m.start():j]:
            hits.append(code.count("\n", 0, m.start()))
    return hits


def check_exact_encoded():
    """No test pins the exact encoded byte count of a scan."""
    for what, text, want in ENCODED_EXACT_CASES:
        if len(exact_encoded_lines(text)) != want:
            errors.append(f"scripts/precheck.py: exact_encoded_lines gets ENCODED_EXACT_CASES "
                          f"'{what}' wrong; the encoded-bytes check is broken")
    for path in sorted((ROOT / "tests").rglob("*.rs")):
        code = rust_code(path.read_text(encoding="utf-8"), strings=True)
        for k in exact_encoded_lines(code):
            errors.append(f"{path.relative_to(ROOT).as_posix()}:{k + 1}: an exact count of "
                          "encoded bytes; btrfs leaves some blocks plain at random, so bound it")


# Every mklink in the tests goes through common::mklink_junction, which
# refuses a '/' in either path. cmd reads a '/' anywhere in an argument as a
# switch: round 263 passed "...\\d/again" and mklink failed with "Invalid
# switch". MKLINK_CASES tests the matcher.
MKLINK = re.compile(r'"mklink"')
MKLINK_CASES = [
    ("args", '        .args(["/C", "mklink", "/J"])', True),
    ("word", '    let tool = "mklink";', True),
    ("other", '        .args(["/C", "dir"])', False),
]


def check_mklink_calls():
    """A test makes a junction only through common::mklink_junction."""
    for what, line, want in MKLINK_CASES:
        if bool(MKLINK.search(line)) != want:
            errors.append(f"scripts/precheck.py: MKLINK gets MKLINK_CASES '{what}' wrong; "
                          "the mklink check is broken")
    for path in sorted((ROOT / "tests").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        lines = rust_code(path.read_text(encoding="utf-8"), strings=True).split("\n")
        own = rel == "tests/common/mod.rs"
        allowed = fn_lines(lines, "mklink_junction") if own else set()
        for k, line in enumerate(lines):
            if k not in allowed and MKLINK.search(line):
                errors.append(f"{rel}:{k + 1}: mklink outside mklink_junction; cmd takes a '/' "
                              "in a path for a switch, so make the junction through that helper")


# Bare rtrash runs allowed per test file. Empty since round 188: every test
# goes through common::rtrash or common::rtrash_real.
UNPINNED_LEFT: dict[str, int] = {}
UNPINNED = re.compile(r'Command::new\(\s*(?:bin\(\)|env!\("CARGO_BIN_EXE_rtrash"\)|rtrash)\s*\)')


def check_rtrash_pinned():
    """A test runs rtrash through common::rtrash(home), which pins HOME, the
    XDG folders and the macOS trash choice, or common::rtrash_real(why). A
    bare Command::new of the binary reaches the developer's own trash (on
    macOS the Finder Trash). Files not yet moved over have a fixed allowance."""
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        hits = [n for n, l in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
                if not l.lstrip().startswith("//") for _ in UNPINNED.findall(l)]
        allowed = UNPINNED_LEFT.get(rel, 0)
        if len(hits) > allowed:
            where = ", ".join(str(n) for n in hits)
            errors.append(f"{rel}: {len(hits)} bare Command::new of rtrash (allowed {allowed}; lines {where}); "
                          "use common::rtrash(home), or common::rtrash_real(Real::...) for the real trash")
        elif len(hits) < allowed:
            errors.append(f"{rel}: {len(hits)} bare Command::new of rtrash, fewer than the {allowed} "
                          "UNPINNED_LEFT allows; lower it in scripts/precheck.py")


def fn_body(text, name):
    """The text of fn `name` from its signature to the first `}` line at
    column 0; empty when there is none."""
    m = re.search(rf"(?m)^(?:pub(?:\([^)]*\))?\s+)?fn\s+{name}\b", text)
    if not m:
        return ""
    end = text.find("\n}\n", m.end())
    return text[m.start():end if end >= 0 else len(text)]


def check_bin_seam():
    """No test fills or reads the system Recycle Bin by accident (round 231:
    a parallel put changed the bin another test's du summary read).
    common::rtrash sets RTRASH_TEST_BIN_DIR, no test removes it, and the
    two places that reach the bin under that pin, the put hand-off and the
    du summary, ask win_recycle::test_bin_dir first. A test that needs the
    real bin uses common::rtrash_real(Real::RecycleBin)."""
    common = (ROOT / "tests" / "common" / "mod.rs").read_text(encoding="utf-8")
    if '.env("RTRASH_TEST_BIN_DIR"' not in fn_body(rust_code(common, strings=True), "rtrash"):
        errors.append("tests/common/mod.rs: rtrash(home) does not set RTRASH_TEST_BIN_DIR; "
                      "Windows runs would reach the system Recycle Bin")
    body = rust_code(common, strings=True)
    if '.env("XDG_CACHE_HOME"' not in fn_body(body, "rtrash"):
        errors.append("tests/common/mod.rs: rtrash(home) does not set XDG_CACHE_HOME; "
                      "an integration test links the library without cfg(test), so the "
                      "catalog is on and would write the real cache")
    if '.env("XDG_CACHE_HOME"' not in fn_body(body, "rtrash_real"):
        errors.append("tests/common/mod.rs: rtrash_real does not set XDG_CACHE_HOME; "
                      "a run with the caller's home would write the real cache")
    for path in sorted((ROOT / "tests").rglob("*.rs")):
        text = rust_code(path.read_text(encoding="utf-8"), strings=True)
        for m in re.finditer(r'env_remove\(\s*"RTRASH_TEST_BIN_DIR"', text):
            errors.append(f"{path.relative_to(ROOT).as_posix()}:{text.count(chr(10), 0, m.start()) + 1}: "
                          "removes the scratch bin pin; use common::rtrash_real(Real::RecycleBin) "
                          "for the real bin")
    for rel, fn in (
        ("src/allow_roots.rs", "trash_delete_as"),
        ("src/du.rs", "recycle_bin_on_scanned_drives"),
    ):
        body = fn_body(rust_code((ROOT / rel).read_text(encoding="utf-8")), fn)
        if "test_bin_dir()" not in body:
            errors.append(f"{rel}: {fn} does not ask win_recycle::test_bin_dir() first; "
                          "a test under common::rtrash would reach the system Recycle Bin")


def check_du_json_compares():
    """A test compares two du --json outputs through common::du_scan, which
    cuts off the live trash summary: it counts the trash at that moment,
    and round 231 went red on Windows when a parallel put changed it
    between two runs. Flag a name bound to du --json output (Tree::json,
    a run whose arguments hold "--json", or one that uses the variable of
    a loop over a list holding "--json") that an assert_eq!/assert_ne!
    compares whole. A value a free function takes from the output (a
    field, the listed paths) is not the whole output."""
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        text = rust_code(path.read_text(encoding="utf-8"), strings=True)
        line_of = lambda k: text.count("\n", 0, k) + 1
        loop_vars = set(re.findall(r'\bfor\s+(\w+)\s+in\s+\[[^\]]*"--json"', text))
        run = re.compile(r"\.(?:du|du_env)\s*\(|\.output\s*\(")
        for m in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*([^;]*);", text):
            name, rhs = m.group(1), m.group(2)
            # A free function around the run (paths_in, field) takes a part.
            if re.match(r"\s*&?(?!common::rtrash|String::from_utf8)[A-Za-z_][\w:]*\s*\(", rhs):
                continue
            from_loop = run.search(rhs) and any(re.search(rf"\b{v}\b", rhs) for v in loop_vars)
            if not (re.search(r"\.json\s*\(", rhs) or (run.search(rhs) and '"--json"' in rhs) or from_loop):
                continue
            end = re.compile(r"\n(?:#\[|fn |pub fn )").search(text, m.end())
            scope = text[m.end():end.start() if end else len(text)]
            whole = re.compile(rf"assert_(?:eq|ne)!\(\s*(?:{name}\s*,|[^;]*?,\s*{name}\s*[,)])")
            hit = whole.search(scope)
            if hit:
                errors.append(f"{rel}:{line_of(m.end() + hit.start())}: compares the du --json output "
                              f"`{name}` whole; compare common::du_scan of both, which leaves out "
                              "the live trash summary")


# `xs.iter().any(|x| *x == y)` over a slice of y's type is
# clippy::manual_contains, and only a build sees the types. Round 274 sent
# `filter_flags.iter().any(|f| *f == other)` and failed clippy. The check
# takes the shape with a deref (`*x` or a `|&x|` pattern) against a plain
# name, either side; by value (`|p| p == path`) the types often differ
# (PathBuf and &Path), and then the lint is silent.
MANUAL_CONTAINS = re.compile(
    r"\.iter\(\)\s*\.any\(\|(&?)(\w+)\|\s*(?:(\*?)(\w+)\s*==\s*&?([A-Za-z_]\w*)"
    r"|&?([A-Za-z_]\w*)\s*==\s*(\*?)(\w+))\s*\)")
MANUAL_CONTAINS_CASES = [
    ("round 274", "other => filter_flags.iter().any(|f| *f == other),\n", [1]),
    ("pattern", "let k = v.iter().any(|&b| b == byte);\n", [1]),
    ("other side", "let k = v.iter().any(|f| other == *f);\n", [1]),
    ("second line", "let a = 1;\nlet k = v.iter().any(|f| *f == &name);\n", [2]),
    ("literal", "args.iter().any(|a| a == \"--fix\")\n", []),
    ("by value", "warned.iter().any(|p| p == path)\n", []),
    ("index", "last.iter().any(|l| *l == items[i].0)\n", []),
    ("method", "got.iter().any(|g| *g == want.as_bytes())\n", []),
    ("or", "name.iter().any(|&b| b == b'/' || b == 0)\n", []),
    ("contains", "filter_flags.contains(&other)\n", []),
    ("comment", "// v.iter().any(|f| *f == other)\n", []),
]


def manual_contains_lines(text):
    """Lines of `text` (comments left out) with an `iter().any` that
    clippy::manual_contains would turn into `contains`."""
    code = rust_code(text, strings=True)
    hits = []
    for m in MANUAL_CONTAINS.finditer(code):
        pat_ref, arg = m.group(1), m.group(2)
        if m.group(4) is not None:
            star, used, other = m.group(3), m.group(4), m.group(5)
        else:
            star, used, other = m.group(7), m.group(8), m.group(6)
        if used != arg or other == arg or not (pat_ref or star):
            continue
        hits.append(code.count("\n", 0, m.start()) + 1)
    return hits


def check_manual_contains():
    """No `iter().any(|x| *x == y)` in src/ or tests/ (clippy::manual_contains),
    and the matcher meets every MANUAL_CONTAINS_CASES case."""
    for what, text, want in MANUAL_CONTAINS_CASES:
        if manual_contains_lines(text) != want:
            errors.append(f"scripts/precheck.py: manual_contains_lines gets MANUAL_CONTAINS_CASES "
                          f"'{what}' wrong; the manual-contains check is broken")
    for top in ("src", "tests"):
        for path in sorted((ROOT / top).rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            for line in manual_contains_lines(path.read_text(encoding="utf-8")):
                errors.append(f"{rel}:{line}: iter().any comparing a deref of its argument "
                              "with a name is clippy::manual_contains; use .contains(&name)")


# A test that reaches past its sandbox takes tests/cli.rs global_state()
# first, so a bare `empty` in one test cannot clear the volume trash of a
# mount another test just made (round 277). Past the sandbox means: a
# mount (`Binds(`, a "mount" argument), a look at a real mount's top
# (`mount_top(`), a walk of `mount_points()` (the HUD plants a
# `.Trash-$uid` on one), a bare `["empty"]`, or a put across devices that
# pins no trash folder (`other_device_dir(` and no pin string in the
# test). Only #[test] fns are checked; the helpers are not tests. The
# scan covers tests/*.rs and crates/*/tests/*.rs.
# The windows_* and wsl_* files are left out: windows_* reach only the
# scratch Recycle Bin of RTRASH_TEST_BIN_DIR, and wsl_* run `rtrash wsl`
# on a made-up drive tree, never a volume trash.
GLOBAL_STATE_NEEDS = [
    ("a mount", re.compile(r'Binds\(|"mount"')),
    ("a real mount's top", re.compile(r"\bmount_top\(")),
    ("a real mount's trash", re.compile(r"\bmount_points\(")),
    ("a bare empty", re.compile(r'\[\s*"empty"\s*\]')),
]
GLOBAL_STATE_CASES = [
    ("bare empty", '#[test]\nfn t() {\n    sb.run(&["empty"]);\n}\n', ["t"]),
    ("held", '#[test]\nfn t() {\n    let _global = global_state();\n'
     '    sb.run(&["empty"]);\n}\n', []),
    ("pinned empty", '#[test]\nfn t() {\n    sb.run(&["empty", &pin]);\n}\n', []),
    ("mount", '#[test]\nfn t() {\n    as_root(&["mount", "-t", "tmpfs"]);\n}\n', ["t"]),
    ("binds", '#[cfg(target_os = "linux")]\n#[test]\nfn t() {\n'
     '    let b = Binds(Vec::new());\n}\n', ["t"]),
    ("xdev unpinned", '#[test]\nfn t() {\n    let o = other_device_dir(&r, "x");\n}\n', ["t"]),
    ("xdev pinned", '#[test]\nfn t() {\n    let o = other_device_dir(&r, "x");\n'
     '    let pin = format!("--trash-dir={}", o.display());\n}\n', []),
    ("mount top", '#[test]\nfn t() {\n    let top = mount_top(&f);\n}\n', ["t"]),
    ("mount points", '#[test]\nfn t() {\n    for mp in mount_points() {}\n}\n', ["t"]),
    ("mount points held", '#[test]\nfn t() {\n    let _global = global_state();\n'
     '    for mp in mount_points() {}\n}\n', []),
    ("helper", 'fn as_root(a: &[&str]) {\n    Command::new("mount");\n}\n', []),
    ("comment", '#[test]\nfn t() {\n    // sb.run(&["empty"]);\n}\n', []),
]


def global_state_misses(text):
    """Names of the #[test] fns in `text` that reach past their sandbox
    without taking global_state()."""
    code = rust_code(text, strings=True)
    misses = []
    for m in re.finditer(r"(?m)^((?:#\[[^\n]*\]\n)*)fn\s+(\w+)", code):
        if "#[test]" not in m.group(1):
            continue
        end = code.find("\n}\n", m.end())
        body = code[m.end():end if end >= 0 else len(code)]
        needs = [what for what, rx in GLOBAL_STATE_NEEDS if rx.search(body)]
        if "other_device_dir(" in body and "--trash-dir=" not in body:
            needs.append("an unpinned put across devices")
        if needs and "global_state()" not in body:
            misses.append(m.group(2))
    return misses


def check_global_state():
    """Every test that mounts, looks at a real mount's top, walks
    mount_points(), puts across devices unpinned or runs a bare `empty`
    takes global_state(), in tests/*.rs and crates/*/tests/*.rs, and the
    matcher meets every GLOBAL_STATE_CASES case."""
    for what, text, want in GLOBAL_STATE_CASES:
        if global_state_misses(text) != want:
            errors.append(f"scripts/precheck.py: global_state_misses gets GLOBAL_STATE_CASES "
                          f"'{what}' wrong; the global-state check is broken")
    paths = sorted((ROOT / "tests").glob("*.rs"))
    paths += sorted((ROOT / "crates").glob("*/tests/*.rs"))
    for path in paths:
        rel = path.relative_to(ROOT).as_posix()
        if path.name.startswith(("windows_", "wsl_")):
            continue
        for name in global_state_misses(path.read_text(encoding="utf-8")):
            errors.append(f"{rel}: test {name} reaches past its sandbox (a mount, a real "
                          "mount's top, a volume trash on a real mount, an unpinned put "
                          "across devices or a bare empty) without "
                          "`let _global = global_state();`; tests run in parallel")


# cargo test and nextest hide the stderr of a passing test, so a skip
# note printed with eprintln! never reaches a CI log (round 276 could
# not tell whether the rsync half ran on Windows and macOS). A skipping
# test calls tests/common skip, which also writes the note to the
# RTRASH_SKIP_LOG file CI prints. The check takes an eprintln! whose
# format string has "skip" in it, in any case.
SKIP_NOTE = re.compile(r'\beprintln!\(\s*"((?:[^"\\]|\\.)*)"', re.S)
SKIP_NOTE_CASES = [
    ("plain", '    eprintln!("sudo unavailable; skipping");\n', [1]),
    ("args", 'let a = 1;\n    eprintln!("chattr {set} failed; {dir} case skipped");\n', [2]),
    ("split", '    eprintln!(\n        "{} may hold a trash; Skipping",\n'
     '        top.display()\n    );\n', [1]),
    ("helper", '    common::skip("sudo unavailable; skipping");\n', []),
    ("other note", '    eprintln!("dev, ino: {root:?}");\n', []),
    ("comment", '    // eprintln!("x; skipping");\n', []),
]


def skip_note_lines(text):
    """Lines of `text` (comments left out) with an eprintln! skip note."""
    code = rust_code(text, strings=True)
    return [code.count("\n", 0, m.start()) + 1 for m in SKIP_NOTE.finditer(code)
            if "skip" in m.group(1).lower()]


def check_skip_notes():
    """No test prints a skip note with eprintln!; it calls common::skip,
    and the matcher meets every SKIP_NOTE_CASES case."""
    for what, text, want in SKIP_NOTE_CASES:
        if skip_note_lines(text) != want:
            errors.append(f"scripts/precheck.py: skip_note_lines gets SKIP_NOTE_CASES "
                          f"'{what}' wrong; the skip-note check is broken")
    for path in sorted((ROOT / "tests").glob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        for line in skip_note_lines(path.read_text(encoding="utf-8")):
            errors.append(f"{rel}:{line}: a skip note printed with eprintln! is hidden on a "
                          "passing test; call common::skip(why), which CI's skip log shows")


def check_du_df_audit():
    """`scripts/du-df-audit.py --self-test` passes: its df parser, the
    rule for which mounts -x walks, the expected rows and the bounds,
    on canned macOS and Linux df output. Round 272b's macOS branch never
    ran before CI, and a missing data volume row went unseen."""
    script = ROOT / "scripts" / "du-df-audit.py"
    if not script.exists():
        return
    r = subprocess.run([sys.executable, str(script), "--self-test"], cwd=ROOT,
                       capture_output=True, text=True, timeout=60)
    if r.returncode != 0:
        why = (r.stdout + r.stderr).strip() or f"exit {r.returncode}"
        errors.append(f"scripts/du-df-audit.py --self-test failed: {why}")


# Every key src/config.rs reads is named in the README's `rtrash config`
# section and has a `key = ...` line under its [section] in the man page's
# config file example (round 288: the README skipped three [policy] keys,
# [macos] and [wsl], and the man example had no [wsl] table).
CONFIG_KEY = re.compile(r'\(\s*"([a-z_]+)",\s*"([a-z_]+)",\s*Kind::')
CONFIG_DOC_CASES = [
    ("named", [("du", "top")], "top = 30\n", "[du]\ntop = 20  # --top\n", []),
    ("backticked", [("du", "si")], "The other keys are `si`.\n", "[du]\nsi = false\n", []),
    ("missing in README", [("du", "si")], "nothing\n", "[du]\nsi = false\n",
     ["README du.si"]),
    ("word inside a word", [("du", "si")], "`size`\n", "[du]\nsi = false\n",
     ["README du.si"]),
    ("missing in man", [("wsl", "recycle")], "`recycle`\n", "[macos]\ntrash = 1\n",
     ["man wsl.recycle"]),
    ("man key under another table", [("wsl", "recycle")], "`recycle`\n",
     "[du]\nrecycle = 1\n[wsl]\n", ["man wsl.recycle"]),
]


def config_doc_gaps(keys, readme, man):
    """The (section, key) pairs of `keys` missing from the README config
    text or from the man page's config example."""
    tables = defaultdict(set)
    table = None
    for line in man.splitlines():
        m = re.match(r"\[([a-z_.]+)\]\s*$", line)
        if m:
            table = m.group(1)
            continue
        m = re.match(r"([a-z_]+)\s*=", line)
        if m and table:
            tables[table].add(m.group(1))
    gaps = []
    for s, k in keys:
        if not re.search(rf"`{k}`|^{k}\s*=", readme, re.M):
            gaps.append(f"README {s}.{k}")
        if k not in tables[s]:
            gaps.append(f"man {s}.{k}")
    return gaps


def check_config_docs():
    """Every config key is in the README config section and the man example,
    and the matcher meets every CONFIG_DOC_CASES case."""
    for what, keys, readme, man, want in CONFIG_DOC_CASES:
        if config_doc_gaps(keys, readme, man) != want:
            errors.append(f"scripts/precheck.py: config_doc_gaps gets CONFIG_DOC_CASES "
                          f"'{what}' wrong; the config-docs check is broken")
    src = (ROOT / "src/config.rs").read_text(encoding="utf-8")
    at = src.find("const KEYS")
    keys = CONFIG_KEY.findall(src[at:src.find("\n];", at)]) if at >= 0 else []
    if not keys:
        errors.append("src/config.rs: no KEYS table found; the config-docs check reads it")
        return
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    m = re.search(r"^### `rtrash config`\n(.*?)(?=^### )", readme, re.M | re.S)
    man = (ROOT / "man/rtrash.1").read_text(encoding="utf-8")
    n = re.search(r"^\.SS config\n(.*?)^\.fi$", man, re.M | re.S)
    if not m or not n:
        errors.append("README.md or man/rtrash.1: no config section found; the "
                      "config-docs check reads both")
        return
    for gap in config_doc_gaps(keys, m.group(1), n.group(1)):
        where, key = gap.split(" ", 1)
        table, name = key.split(".")
        if where == "README":
            errors.append(f"README.md: config key {key} (src/config.rs KEYS) is not named "
                          f"in the `rtrash config` section; add `{name}` there")
        else:
            errors.append(f"man/rtrash.1: config key {key} (src/config.rs KEYS) is missing "
                          f"from the config example; add a `{name} = ...` line under [{table}]")


# Every command the completions offer has a `.SS NAME` section in the man
# page, and every RTRASH_* variable src/ reads has a `.B NAME` entry in its
# ENVIRONMENT section (round 290: `rtrash keys`, RTRASH_KEYS and
# RTRASH_DU_BULK had none). Test seams are left out: the RTRASH_TEST_ and
# RTRASH_T_ prefixes and MAN_ENV_SEAMS.
MAN_ENV_SEAMS = {
    "RTRASH_OSASCRIPT": "a stand-in for osascript in the Finder tests",
    "RTRASH_SKIP_LOG": "the file CI prints after the suite; a skip appends one line",
    "RTRASH_WSL_CONF": "a stand-in for /etc/wsl.conf in the wsl tests",
    "RTRASH_WSL_OSRELEASE": "a stand-in for the kernel release in the wsl tests",
}
ENV_READ = re.compile(r'\bvar(?:_os)?\(\s*"(RTRASH_[A-Z0-9_]+)"')
MAN_COVER_CASES = [
    ("all there", ["put"], {"RTRASH_A"}, ".SS put\n.SH ENVIRONMENT\n.TP\n.B RTRASH_A\n.SH FILES\n",
     []),
    ("section with a note", ["rm"], set(), ".SS rm (permanent delete)\n.SH ENVIRONMENT\n.SH FILES\n",
     []),
    ("no section", ["keys"], set(), ".SS put\n.SH ENVIRONMENT\n.SH FILES\n", ["command keys"]),
    ("section prefix only", ["key"], set(), ".SS keys\n.SH ENVIRONMENT\n.SH FILES\n",
     ["command key"]),
    ("no variable", [], {"RTRASH_KEYS"}, ".SH ENVIRONMENT\n.SH FILES\n", ["variable RTRASH_KEYS"]),
    ("variable only outside ENVIRONMENT", [], {"RTRASH_KEYS"},
     ".SS keys\n.B RTRASH_KEYS\n.SH ENVIRONMENT\n.SH FILES\n", ["variable RTRASH_KEYS"]),
    ("seams", [], {"RTRASH_TEST_X", "RTRASH_T_SET", "RTRASH_OSASCRIPT"},
     ".SH ENVIRONMENT\n.SH FILES\n", []),
]


def man_cover_gaps(subs, env_vars, man):
    """The commands of `subs` with no `.SS` section in `man`, and the
    variables of `env_vars` (seams left out) with no ENVIRONMENT entry."""
    heads = set(re.findall(r"^\.SS (\S+)", man, re.M))
    at = man.find(".SH ENVIRONMENT")
    env = man[at:man.find(".SH ", at + 1)] if at >= 0 else ""
    listed = set(re.findall(r"^\.BR? (RTRASH_[A-Z0-9_]+)", env, re.M))
    gaps = [f"command {s}" for s in subs if s not in heads]
    for v in sorted(env_vars):
        if v.startswith(("RTRASH_TEST_", "RTRASH_T_")) or v in MAN_ENV_SEAMS:
            continue
        if v not in listed:
            gaps.append(f"variable {v}")
    return gaps


def check_man_coverage():
    """The man page has a section for every command and an entry for every
    variable, and the matcher meets every MAN_COVER_CASES case."""
    for what, subs, env_vars, man, want in MAN_COVER_CASES:
        if man_cover_gaps(subs, env_vars, man) != want:
            errors.append(f"scripts/precheck.py: man_cover_gaps gets MAN_COVER_CASES "
                          f"'{what}' wrong; the man-coverage check is broken")
    m = re.search(r"^_rtrash_subcommands=\(([^)]*)\)", read("completions/rtrash.bash"), re.M)
    if not m:
        errors.append("completions/rtrash.bash: no _rtrash_subcommands list; the "
                      "man-coverage check reads it")
        return
    env_vars = set()
    for path in sorted((ROOT / "src").rglob("*.rs")):
        env_vars.update(ENV_READ.findall(rust_code(path.read_text(encoding="utf-8"),
                                                   strings=True)))
    for gap in man_cover_gaps(m.group(1).split(), env_vars, read("man/rtrash.1")):
        kind, name = gap.split(" ", 1)
        if kind == "command":
            errors.append(f"man/rtrash.1: `rtrash {name}` (in the completions) has no "
                          f"`.SS {name}` section under COMMANDS; document it")
        else:
            errors.append(f"man/rtrash.1: src/ reads {name} but ENVIRONMENT has no "
                          f"`.B {name}` entry; document it, or add it to MAN_ENV_SEAMS "
                          "if only tests set it")


def check_rustfmt():
    """`cargo fmt --check` when a toolchain is there; three rounds in a row
    (170-172) needed a format-only amend after CI."""
    cargo = shutil.which("cargo")
    ok = cargo and subprocess.run([cargo, "fmt", "--version"], cwd=ROOT,
                                  capture_output=True).returncode == 0
    if not ok:
        warnings.append("cargo fmt not available; rustfmt check skipped (CI still runs it)")
        return
    r = subprocess.run([cargo, "fmt", "--all", "--check"], cwd=ROOT,
                       capture_output=True, text=True, timeout=600)
    if r.returncode != 0:
        files = sorted(set(re.findall(r"(?m)^Diff in (.+?):\d+:", r.stdout)))
        where = ", ".join(str(Path(f).relative_to(ROOT)) if f.startswith(str(ROOT)) else f
                          for f in files) or (r.stderr.strip() or "see cargo fmt --check")
        errors.append(f"cargo fmt --check failed; run `cargo fmt` (unformatted: {where})")


def main():
    if "--commit-msg" in sys.argv:
        return commit_msg_hook(sys.argv[sys.argv.index("--commit-msg") + 1])
    base = sys.argv[sys.argv.index("--base") + 1] if "--base" in sys.argv else None
    check_rust_code(); check_stale_cases(); check_split_cases(); check_completions(); check_test_tags(); check_pid_paths(); check_long_sleeps(); check_clock_waits(); check_tight_elapsed()
    check_fn_params(); check_permanent_gate(); check_test_seams(); check_os_trash_scoped(); check_cfg_helpers(); check_cfg_dead(); check_refusal_helpers(); check_rtrash_pinned(); check_bin_seam(); check_du_json_compares(); check_du_rows(); check_record_sections(); check_lock_rechecks(); check_scan_rechecks(); check_put_says(); check_browser_prints(); check_dot_operands(); check_copy_then_remove(); check_volume_trash_owner(); check_whole_file_writes(); check_key_reads(); check_prompt_answers(); check_doc_gaps(); check_size_sums(); check_size_args(); check_report_literals(); check_explorer_walks(); check_chain_totals(); check_mount_probes(); check_bounded_walks(); check_missing_looks(); check_filtered_opens(); check_mount_table_reads(); check_reparse_links(); check_mklink_calls(); check_exact_encoded(); check_message_paths(); check_lock_waits(); check_trash_root_sets(); check_link_credit(); check_claim_paths(); check_win_paths(); check_compressed_sizes(); check_disk_floors(); check_disk_reads(); check_directorysizes_paths(); check_link_copies(); check_rank_order(); check_listing_parsers(); check_pair_refusals()
    check_long_lines(base); check_struct_field_drift(base); check_call_arity(base); check_split_attributes(base); check_removed_literals(base); check_commit_subjects(base); check_codespell(base)
    check_musl_aliases(); check_libc_const_args(); check_copy_progress(); check_manual_contains(); check_global_state(); check_skip_notes(); check_du_df_audit(); check_config_docs(); check_man_coverage()
    if "--no-fmt" not in sys.argv:
        check_rustfmt()
    for w in warnings:
        print("warning:", w)
    for e in errors:
        print("error:", e)
    print(f"precheck: {len(errors)} error(s), {len(warnings)} warning(s)")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
