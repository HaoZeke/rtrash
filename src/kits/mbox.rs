//! What `git format-patch` writes: messages of headers, a commit message, a
//! diffstat and a diff. Any line that fits none of these ends the reading.

use std::iter::Peekable;
use std::str::Split;

use super::git::is_oid;

/// One message of a patch file.
#[derive(Debug, PartialEq, Eq)]
pub struct Patch {
    pub oid: String,
    pub subject: String,
    /// The lines of the commit message after the subject.
    pub body: Vec<String>,
    pub files: Vec<File>,
}

/// One `diff --git` section.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct File {
    /// `None` for a new file.
    pub old: Option<String>,
    /// `None` for a deleted file.
    pub new: Option<String>,
    /// The start of the blob ids on both sides, when the content changed.
    pub ids: Option<(String, String)>,
    pub copied: bool,
}

/// Header names that format-patch writes, in lower case.
const HEADERS: &[&str] = &[
    "from",
    "date",
    "subject",
    "to",
    "cc",
    "in-reply-to",
    "references",
    "message-id",
    "mime-version",
    "content-type",
    "content-transfer-encoding",
];

/// The most the headers of one message may take.
const HEADERS_CAP: usize = 16 << 10;

type Lines<'a> = Peekable<Split<'a, char>>;

/// The messages of `text`, `None` when any line is not one of theirs.
pub fn parse(text: &str) -> Option<Vec<Patch>> {
    let mut lines = text.split('\n').peekable();
    let mut patches = Vec::new();
    while lines.peek().is_some() {
        patches.push(patch(&mut lines)?);
        while lines.next_if(|l| l.is_empty()).is_some() {}
    }
    (!patches.is_empty()).then_some(patches)
}

/// The commit of the line that starts a message.
fn start(line: &str) -> Option<&str> {
    let oid = line
        .strip_prefix("From ")?
        .strip_suffix(" Mon Sep 17 00:00:00 2001")?;
    is_oid(oid).then_some(oid)
}

fn patch(lines: &mut Lines) -> Option<Patch> {
    let oid = start(lines.next()?)?.to_string();
    let subject = headers(lines)?;
    let mut text = Vec::new();
    let ends = |l: &str| l.starts_with("diff --git ") || l == "-- " || start(l).is_some();
    while let Some(line) = lines.next_if(|l| !ends(l)) {
        text.push(line);
    }
    let mut files = Vec::new();
    while lines.peek().is_some_and(|l| l.starts_with("diff --git ")) {
        files.push(file(lines)?);
    }
    if !files.is_empty() {
        let at = text.iter().rposition(|l| *l == "---")?;
        let stat = text.split_off(at);
        if !stat[1..].iter().all(|l| is_stat(l, &files)) {
            return None;
        }
    } else {
        // The base of a series can follow the message of an empty commit.
        while text.pop_if(|l| l.is_empty() || base_line(l)).is_some() {}
    }
    while lines.next_if(|l| l.is_empty()).is_some() {}
    while lines.next_if(|l| base_line(l)).is_some() {}
    if lines.next_if_eq(&"-- ").is_some() && !lines.next().is_some_and(is_version) {
        return None;
    }
    Some(Patch {
        oid,
        subject,
        body: text.into_iter().map(str::to_string).collect(),
        files,
    })
}

/// The subject, once every header up to the blank line is a known one.
fn headers(lines: &mut Lines) -> Option<String> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut size = 0;
    loop {
        let line = lines.next()?;
        size += line.len();
        if line.is_empty() {
            break;
        }
        if size > HEADERS_CAP {
            return None;
        }
        if line.starts_with([' ', '\t']) {
            found.last_mut()?.1.push_str(line);
            continue;
        }
        let (name, value) = line.split_once(':')?;
        let name = name.to_ascii_lowercase();
        if !HEADERS.contains(&&*name) || found.iter().any(|(n, _)| *n == name) {
            return None;
        }
        found.push((name, value.trim_start().to_string()));
    }
    let value = |name: &str| found.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    value("from").and(value("date"))?;
    decode(value("subject")?)
}

/// A header value with its `=?UTF-8?q?..?=` words decoded.
fn decode(value: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut rest = value;
    let mut after_word = false;
    while let Some((plain, word)) = rest.split_once("=?") {
        if !(after_word && plain.trim().is_empty()) {
            out.extend_from_slice(plain.as_bytes());
        }
        let mut parts = word.splitn(3, '?');
        let (charset, kind, more) = (parts.next()?, parts.next()?, parts.next()?);
        let (text, next) = more.split_once("?=")?;
        if !charset.eq_ignore_ascii_case("utf-8") || !kind.eq_ignore_ascii_case("q") {
            return None;
        }
        let text = text.replace('%', "=25").replace('_', " ").replace('=', "%");
        out.extend(crate::util::url_decode(&text));
        (rest, after_word) = (next, true);
    }
    out.extend_from_slice(rest.as_bytes());
    Some(crate::util::str_from_bytes(out))
}

fn base_line(line: &str) -> bool {
    let id = line
        .strip_prefix("base-commit: ")
        .or_else(|| line.strip_prefix("prerequisite-patch-id: "));
    id.is_some_and(is_oid)
}

/// Whether `line` is a git version, which closes a message.
fn is_version(line: &str) -> bool {
    let fits = |b: u8| b.is_ascii_alphanumeric() || b".-+()_ ".contains(&b);
    line.len() <= 60
        && line.contains('.')
        && line.starts_with(|c: char| c.is_ascii_digit())
        && line.bytes().all(fits)
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.len() < 16 && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_mode(text: &str) -> bool {
    text.len() == 6 && text.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

/// Whether `line` is one of a diffstat or a summary of `files`.
fn is_stat(line: &str, files: &[File]) -> bool {
    if line.is_empty() {
        return true;
    }
    let Some(line) = line.strip_prefix(' ') else {
        return false;
    };
    let named = |name: &str| ends_a_path(name.trim_end(), files);
    if let Some((name, count)) = line.rsplit_once(" | ") {
        return named(name) && is_count(count.trim_start());
    }
    let mut words = line.splitn(4, ' ');
    let word = words.next().unwrap_or("");
    if let ("create" | "delete", Some("mode"), Some(mode), Some(name)) =
        (word, words.next(), words.next(), words.next())
    {
        return is_mode(mode) && named(name);
    }
    if let Some(rest) = line.strip_prefix("mode change ") {
        let mut words = rest.splitn(4, ' ');
        let modes = words.next().is_some_and(is_mode)
            && words.next() == Some("=>")
            && words.next().is_some_and(is_mode);
        return modes && words.next().is_none_or(named);
    }
    if matches!(word, "rename" | "copy" | "rewrite") {
        let rest = line[word.len()..].trim_start();
        return rest
            .strip_suffix("%)")
            .and_then(|r| r.rsplit_once(" ("))
            .is_some_and(|(name, share)| is_number(share) && named(name));
    }
    line.split(", ").all(|part| {
        let what = part.split_once(' ').filter(|(n, _)| is_number(n));
        let known = [
            "file changed",
            "files changed",
            "insertion(+)",
            "insertions(+)",
            "deletion(-)",
            "deletions(-)",
        ];
        what.is_some_and(|(_, what)| known.contains(&what))
    })
}

/// `12 +++--`, `0`, `Bin` or `Bin 0 -> 12 bytes`.
fn is_count(text: &str) -> bool {
    if let Some(sizes) = text.strip_prefix("Bin") {
        let sizes = sizes
            .strip_suffix(" bytes")
            .and_then(|s| s.split_once(" -> "));
        return text == "Bin" || sizes.is_some_and(|(a, b)| is_number(a.trim()) && is_number(b));
    }
    let (n, graph) = text.split_once(' ').unwrap_or((text, ""));
    is_number(n) && graph.bytes().all(|b| matches!(b, b'+' | b'-'))
}

/// Whether `name`, which a diffstat may cut at its start, is the end of the
/// path of one of `files`. A rename has the new name after `=>`.
fn ends_a_path(name: &str, files: &[File]) -> bool {
    let end = match name.rsplit_once("=> ") {
        Some((_, new)) => unquote(new).map(|n| n.replacen('}', "", 1)),
        None => match name.strip_prefix("...") {
            Some(cut) if cut.ends_with('"') => unquote(&format!("\"{cut}")),
            cut => unquote(cut.unwrap_or(name)),
        },
    };
    let sides = |f: &File| [f.new.clone(), f.old.clone()];
    let mut paths = files.iter().flat_map(sides).flatten();
    end.is_some_and(|end| !end.is_empty() && paths.any(|p| p.ends_with(&end)))
}

/// A path as git writes it: quoted like a C string, or as it is.
fn unquote(text: &str) -> Option<String> {
    let Some(inner) = text.strip_prefix('"') else {
        return Some(text.to_string());
    };
    let mut bytes = inner.strip_suffix('"')?.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        out.push(match bytes.next()? {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            same @ (b'"' | b'\\') => same,
            first @ b'0'..=b'3' => {
                let mut value = first - b'0';
                for _ in 0..2 {
                    let digit = bytes.next().filter(|d| (b'0'..=b'7').contains(d))?;
                    value = value * 8 + (digit - b'0');
                }
                value
            }
            _ => return None,
        });
    }
    Some(crate::util::str_from_bytes(out))
}

/// `name`, as written after `rename from`, below `a/` or `b/`.
fn below(side: &str, name: &str) -> String {
    match name.strip_prefix('"') {
        Some(rest) => format!("\"{side}{rest}"),
        None => format!("{side}{name}"),
    }
}

/// Read one section of a diff, from its `diff --git` line on.
fn file(lines: &mut Lines) -> Option<File> {
    let head = lines.next()?.strip_prefix("diff --git ")?;
    let (mut from, mut to) = (None, None);
    let (mut is_new, mut is_gone) = (false, false);
    let mut out = File::default();
    let words = [
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "index ",
    ];
    while let Some(word) = lines
        .peek()
        .and_then(|l| words.iter().find(|w| l.starts_with(*w)))
    {
        let value = &lines.next()?[word.len()..];
        let fits = match *word {
            "index " => {
                let (ids, mode) = value
                    .split_once(' ')
                    .map_or((value, None), |(ids, mode)| (ids, Some(mode)));
                let (a, b) = ids.split_once("..")?;
                out.ids = Some((a.to_string(), b.to_string()));
                let is_id = |id: &str| {
                    (4..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
                };
                is_id(a) && is_id(b) && mode.is_none_or(is_mode)
            }
            "similarity index " | "dissimilarity index " => {
                value.strip_suffix('%').is_some_and(is_number)
            }
            "rename from " | "copy from " => {
                from = Some(value);
                out.copied = word.starts_with("copy");
                true
            }
            "rename to " | "copy to " => {
                to = Some(value);
                true
            }
            _ => {
                is_new |= word.starts_with("new file");
                is_gone |= word.starts_with("deleted");
                is_mode(value)
            }
        };
        if !fits {
            return None;
        }
    }
    let (from, to) = match (from, to) {
        (Some(from), Some(to)) => (below("a/", from), below("b/", to)),
        (None, None) => {
            let middle = head.len().checked_sub(1)? / 2;
            let (a, b) = (head.get(..middle)?, head.get(middle + 1..)?);
            (a.to_string(), b.to_string())
        }
        _ => return None,
    };
    if head != format!("{from} {to}") {
        return None;
    }
    let path = |name: &str, side: &str| Some(unquote(name)?.strip_prefix(side)?.to_string());
    let (old, new) = (path(&from, "a/")?, path(&to, "b/")?);
    if out.ids.is_some() {
        let old = if is_new { "/dev/null" } else { &from };
        let new = if is_gone { "/dev/null" } else { &to };
        content(lines, old, new)?;
    }
    out.old = (!is_new).then_some(old);
    out.new = (!is_gone).then_some(new);
    Some(out)
}

/// Read past the hunks or the binary data of the file `old`, now `new`.
fn content(lines: &mut Lines, old: &str, new: &str) -> Option<()> {
    if lines.next_if_eq(&"GIT binary patch").is_some() {
        binary(lines)?;
        return binary(lines);
    }
    let Some(line) = lines.next_if(|l| l.starts_with("--- ")) else {
        return Some(());
    };
    // Git ends a name that has a space with a tab.
    let names = |line: &str, sign: &str, name: &str| {
        let line = line.strip_prefix(sign)?;
        (line.strip_suffix('\t').unwrap_or(line) == name).then_some(())
    };
    names(line, "--- ", old)?;
    names(lines.next()?, "+++ ", new)?;
    while let Some(line) = lines.next_if(|l| l.starts_with("@@ -")) {
        hunk(lines, line)?;
    }
    Some(())
}

fn hunk(lines: &mut Lines, head: &str) -> Option<()> {
    let (ranges, _) = head.strip_prefix("@@ -")?.split_once(" @@")?;
    let count = |range: &str| {
        let (at, n) = range.split_once(',').unwrap_or((range, "1"));
        is_number(at).then(|| n.parse::<u64>().ok()).flatten()
    };
    let (old, new) = ranges.split_once(" +")?;
    let (mut old, mut new) = (count(old)?, count(new)?);
    while old > 0 || new > 0 {
        match lines.next()?.bytes().next().unwrap_or(b' ') {
            b' ' => {
                old = old.checked_sub(1)?;
                new = new.checked_sub(1)?;
            }
            b'-' => old = old.checked_sub(1)?,
            b'+' => new = new.checked_sub(1)?,
            b'\\' => {}
            _ => return None,
        }
    }
    lines.next_if_eq(&"\\ No newline at end of file");
    Some(())
}

/// Read past one `literal` or `delta` block, whose lines are base85.
fn binary(lines: &mut Lines) -> Option<()> {
    let (kind, size) = lines.next()?.split_once(' ')?;
    if !matches!(kind, "literal" | "delta") || !is_number(size) {
        return None;
    }
    loop {
        let line = lines.next()?.as_bytes();
        let Some((&first, data)) = line.split_first() else {
            return Some(());
        };
        let bytes = match first {
            b'A'..=b'Z' => first - b'A' + 1,
            b'a'..=b'z' => first - b'a' + 27,
            _ => return None,
        };
        let fits = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&()*+-;<=>?@^_`{|}~".contains(b);
        if data.len() != usize::from(bytes).div_ceil(4) * 5 || !data.iter().all(fits) {
            return None;
        }
    }
}

/// The content of a zstd file of at most `cap` bytes, `None` when it does
/// not decode whole or is larger.
pub fn unpack(mut from: &[u8], cap: u64) -> Option<Vec<u8>> {
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    let mut decoder = FrameDecoder::new();
    let mut out = Vec::new();
    while !from.is_empty() {
        decoder.init(&mut from).ok()?;
        loop {
            let step = BlockDecodingStrategy::UptoBytes(1 << 20);
            let done = decoder.decode_blocks(&mut from, step).ok()?;
            decoder.collect_to_writer(&mut out).ok()?;
            if out.len() as u64 > cap {
                return None;
            }
            if done {
                break;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn message(more: &str, body: &str, diff: &str) -> String {
        format!(
            "From {A} Mon Sep 17 00:00:00 2001\nFrom: K <k@t.invalid>\n\
             Date: Tue, 29 Dec 2026 10:00:00 +0000\n{more}\n{body}{diff}-- \n2.43.0\n\n"
        )
    }

    const DIFF: &str = "---\n a.txt | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n\n\
        diff --git a/a.txt b/a.txt\nindex 5626abf..814f4a4 100644\n--- a/a.txt\n+++ b/a.txt\n\
        @@ -1 +1 @@\n-one\n+two\n";

    #[test]
    fn a_message_is_read_whole() {
        let one = message("Subject: [PATCH 1/2] Change\n a.txt\n", "Why.\n", DIFF);
        let empty = message("Subject: [PATCH 2/2] Nothing\n", "", "\n");
        let all = parse(&(one.clone() + &empty)).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].subject, "[PATCH 1/2] Change a.txt");
        assert_eq!(all[0].body, ["Why."]);
        assert_eq!(all[0].files[0].new.as_deref(), Some("a.txt"));
        assert!(all[1].files.is_empty());
        let based = one.replace("-- \n", &format!("\nbase-commit: {A}\n-- \n"));
        assert!(parse(&based).is_some());
        assert!(parse(&one.replace("-- \n2.43.0\n", "")).is_some());
        assert!(parse(&one.replace("2.43.0", "2.39.5 (Apple Git-154)")).is_some());
    }

    #[test]
    fn a_line_that_git_did_not_write_is_refused() {
        let one = message("Subject: [PATCH] Change a.txt\n", "", DIFF);
        for (from, to) in [
            ("2.43.0\n", "2.43.0\n\nmore text\n"),
            ("2.43.0\n", "a note\n"),
            ("-- \n", "a note\n-- \n"),
            ("+two\n", "+two\n+three\n"),
            ("---\n", "---\nnote: x\n"),
            (" a.txt |", " a note |"),
            (" 1 file changed", " a note, 1 file changed"),
            ("Subject:", "X-Note: x\nSubject:"),
            ("Date:", "Notes:"),
            ("index ", "note\nindex "),
            ("+++ b/a.txt", "+++ b/b.txt"),
            ("--- a/a.txt", "--- a/a.txt note"),
            ("diff --git a/a.txt b/a.txt", "diff --git a/a.txt b/b.txt"),
        ] {
            assert!(one.contains(from), "{from}");
            assert!(parse(&one.replacen(from, to, 1)).is_none(), "{to}");
        }
        assert!(parse(&format!("From {A} Mon Sep 17 00:00:00 2001\n")).is_none());
        assert!(parse(&format!("note\n{one}")).is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn a_name_and_a_subject_lose_their_encoding() {
        assert_eq!(unquote(r#""a\303\251\t\"""#).as_deref(), Some("aé\t\""));
        assert_eq!(unquote(r#""a\9""#), None);
        let text = "[PATCH] =?UTF-8?q?r=C3=A9sum=C3=A9=20100%?= =?UTF-8?q?_x_=3D?=";
        assert_eq!(decode(text).as_deref(), Some("[PATCH] résumé 100% x ="));
        assert_eq!(decode("=?latin1?q?x?="), None);
    }

    #[test]
    fn a_zstd_file_decodes_whole_or_not_at_all() {
        let level = ruzstd::encoding::CompressionLevel::Fastest;
        let part = ruzstd::encoding::compress_to_vec(&b"text\n"[..], level);
        let two = [part.clone(), part.clone()].concat();
        assert_eq!(unpack(&two, 100).as_deref(), Some(&b"text\ntext\n"[..]));
        assert_eq!(unpack(&two, 9), None);
        assert_eq!(unpack(&two[..two.len() - 1], 100), None);
        assert_eq!(unpack(&[&part[..], b"x"].concat(), 100), None);
    }
}
