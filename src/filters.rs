//! Listing filters shared by the FreeDesktop and Recycle Bin backends:
//! `--older-than`/`--newer-than` on when an item was trashed, and
//! `--larger-than`/`--smaller-than` on how much it takes on disk.

/// The age, size and match flags restore reads in `--flag=VALUE` form.
const SPACED: [&str; 6] = [
    "--older-than",
    "--newer-than",
    "--larger-than",
    "--smaller-than",
    "--match",
    "-m",
];

/// The KIND of restore's `--match=KIND` (or `-m KIND`, which
/// [`join_spaced`] makes `-m=KIND`), when `a` is that option.
pub fn match_arg(a: &str) -> Option<Result<Match, String>> {
    let v = match a.strip_prefix("--match=") {
        Some(v) => v,
        None => a.strip_prefix("-m=")?,
    };
    Some(Match::parse(v))
}

/// Join `--older-than 30` and the other [`SPACED`] flags given as two
/// words into `--older-than=30`, as list takes them, so a parser that
/// reads only the `=` form sees both. Words after `--` stay as they are.
pub fn join_spaced(args: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            out.push(a.clone());
            out.extend(it.cloned());
            break;
        }
        if SPACED.contains(&a.as_str()) {
            let v = it.next().ok_or_else(|| format!("{a} requires a value"))?;
            out.push(format!("{a}={v}"));
        } else {
            out.push(a.clone());
        }
    }
    Ok(out)
}

/// Parse a SIZE argument. Every option and variable that takes a size
/// reads it here, so `5mb` means the same everywhere (precheck
/// `check_size_args` keeps it so): `--larger-than`, `--smaller-than`,
/// `empty --max-size`, `du --min-size`, the size part of `--until-free`
/// and of reap targets, `RTRASH_MAX_SIZE`, `RTRASH_MIN_FREE`,
/// `RTRASH_WARN_SIZE`, `RTRASH_EXTENT_MIN` and their config keys.
///
/// A number, then an optional unit: K, M, G, T or P in any case, alone or
/// followed by `B` or `iB` in any case. Every unit is a power of 1024, so
/// `5M`, `5MB`, `5mb` and `5MiB` all mean 5 MiB (5242880 bytes). For a
/// power of 1000, write the bytes (`5000000` or `5e6`). The number may
/// have a fraction or an exponent (`1.5G`, `1e3`), and a fraction of a
/// byte is dropped. Whole numbers are read exactly, past 2^53 too.
/// Spaces around the number and before the unit are allowed (`5 M`).
/// A negative number, an unknown unit, `iB` with no unit letter and a
/// size past 2^64 - 1 give `None`.
pub fn parse_size(s: &str) -> Option<u64> {
    let lower = s.trim().to_ascii_lowercase();
    let (body, binary) = match lower.strip_suffix("ib") {
        Some(b) => (b, true),
        None => (lower.strip_suffix('b').unwrap_or(&lower), false),
    };
    let (num, mult) = match body.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&body[..i], size_unit(c)?),
        // `iB` names a binary unit, so it needs the unit letter.
        _ if binary => return None,
        _ => (body, 1),
    };
    let num = num.trim();
    if let Ok(n) = num.parse::<u64>() {
        return n.checked_mul(mult);
    }
    let v: f64 = num.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    // `u64::MAX as f64` is 2^64 itself, one past the largest size.
    let bytes = v * mult as f64;
    (bytes < u64::MAX as f64).then_some(bytes as u64)
}

/// The bytes one unit letter of a SIZE stands for (lowercase).
fn size_unit(c: char) -> Option<u64> {
    let power = match c {
        'k' => 1,
        'm' => 2,
        'g' => 3,
        't' => 4,
        'p' => 5,
        _ => return None,
    };
    Some(1u64 << (10 * power))
}

/// `--larger-than` and `--smaller-than`: bounds, both exclusive, on an
/// item's disk usage (payload plus `.trashinfo`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SizeFilter {
    pub larger_than: Option<u64>,
    pub smaller_than: Option<u64>,
}

impl SizeFilter {
    pub fn is_set(&self) -> bool {
        self.larger_than.is_some() || self.smaller_than.is_some()
    }

    /// Whether an item of `bytes` passes both bounds.
    pub fn keeps(&self, bytes: u64) -> bool {
        self.larger_than.is_none_or(|n| bytes > n) && self.smaller_than.is_none_or(|n| bytes < n)
    }

    /// Take `--larger-than` or `--smaller-than` at `args[*i]`, as
    /// `--flag=SIZE` or `--flag SIZE` (then `*i` moves past the value).
    /// `None` when `args[*i]` is neither flag.
    pub fn take(&mut self, args: &[String], i: &mut usize) -> Option<Result<(), String>> {
        let arg = args[*i].as_str();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        let slot = match name {
            "--larger-than" => &mut self.larger_than,
            "--smaller-than" => &mut self.smaller_than,
            _ => return None,
        };
        let value = match inline {
            Some(v) => v,
            None => {
                *i += 1;
                match args.get(*i) {
                    Some(v) => v.as_str(),
                    None => return Some(Err(format!("{name} requires SIZE"))),
                }
            }
        };
        Some(match parse_size(value) {
            Some(n) => {
                *slot = Some(n);
                Ok(())
            }
            None => Err(format!(
                "invalid SIZE '{value}' for {name} (e.g. 500M, 1.5G)"
            )),
        })
    }

    /// Bounds that no item can pass are a usage error.
    pub fn check(&self) -> Result<(), String> {
        match (self.larger_than, self.smaller_than) {
            (Some(l), Some(s)) if l.saturating_add(1) >= s => Err(format!(
                "--larger-than={l} and --smaller-than={s} leave no size between them"
            )),
            _ => Ok(()),
        }
    }
}

/// An age for `--older-than` and `--newer-than` in seconds: a bare
/// number is days (`7`), otherwise one or more NUMBER UNIT pairs with
/// units s, m (or min), h, d, w, mo (30 days) and y (365 days), as gdu
/// takes them (`2h`, `30m`, `1d12h`, `1y2mo`).
pub fn parse_age_secs(s: &str) -> Result<i64, String> {
    let t = s.trim();
    let bad = || format!("invalid age '{s}' (want DAYS or a duration such as 2h, 30m or 1d12h)");
    if t.is_empty() {
        return Err(bad());
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t
            .parse::<i64>()
            .ok()
            .and_then(|d| d.checked_mul(86_400))
            .ok_or_else(bad);
    }
    let mut total: i64 = 0;
    let mut rest = t;
    while !rest.is_empty() {
        let n_end = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
        if n_end == 0 {
            return Err(bad());
        }
        let n: i64 = rest[..n_end].parse().map_err(|_| bad())?;
        let after = &rest[n_end..];
        let u_end = after
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(after.len());
        let mul = match &after[..u_end] {
            "s" => 1,
            "m" | "min" => 60,
            "h" => 3600,
            "d" => 86_400,
            "w" => 7 * 86_400,
            "mo" => 30 * 86_400,
            "y" => 365 * 86_400,
            _ => return Err(bad()),
        };
        total = n
            .checked_mul(mul)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(bad)?;
        rest = &after[u_end..];
    }
    Ok(total)
}

/// `--older-than` and `--newer-than`, in seconds, on when an item was
/// trashed. The cutoff is `empty DAYS`'s: older keeps items trashed at or
/// before it, newer keeps items trashed after it, and both leave out an
/// item with no readable date, whose age is unknown (trash-cli's
/// `trash-empty DAYS` keeps such items too).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgeFilter {
    pub older_than: Option<i64>,
    pub newer_than: Option<i64>,
}

impl AgeFilter {
    pub fn is_set(&self) -> bool {
        self.older_than.is_some() || self.newer_than.is_some()
    }

    /// Whether an item trashed at `epoch` (seconds, `None` when unknown)
    /// passes both bounds, as of `now`.
    pub fn keeps_at(&self, epoch: Option<i64>, now: i64) -> bool {
        let cutoff = |secs: i64| now.saturating_sub(secs);
        let old = self
            .older_than
            .is_none_or(|d| epoch.is_some_and(|t| t <= cutoff(d)));
        let new = self
            .newer_than
            .is_none_or(|d| epoch.is_some_and(|t| t > cutoff(d)));
        old && new
    }

    /// [`AgeFilter::keeps_at`] as of now.
    pub fn keeps(&self, epoch: Option<i64>) -> bool {
        self.keeps_at(epoch, crate::util::now_epoch())
    }

    /// Take `--older-than` or `--newer-than` at `args[*i]`, as
    /// `--flag=AGE` or `--flag AGE` (then `*i` moves past the value), AGE
    /// as [`parse_age_secs`] reads it.
    /// `None` when `args[*i]` is neither flag.
    pub fn take(&mut self, args: &[String], i: &mut usize) -> Option<Result<(), String>> {
        let arg = args[*i].as_str();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        let slot = match name {
            "--older-than" => &mut self.older_than,
            "--newer-than" => &mut self.newer_than,
            _ => return None,
        };
        let value = match inline {
            Some(v) => v,
            None => {
                *i += 1;
                match args.get(*i) {
                    Some(v) => v.as_str(),
                    None => return Some(Err(format!("{name} requires an AGE"))),
                }
            }
        };
        Some(parse_age_secs(value).map(|d| *slot = Some(d)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_units_take_any_case_and_are_all_binary() {
        let mib = 5u64 << 20;
        let cases: [(&str, Option<u64>); 33] = [
            ("123", Some(123)),
            ("123b", Some(123)),
            ("64k", Some(64 << 10)),
            ("5M", Some(mib)),
            ("5m", Some(mib)),
            ("5MB", Some(mib)),
            ("5mb", Some(mib)),
            ("5Mb", Some(mib)),
            ("5MiB", Some(mib)),
            ("5mib", Some(mib)),
            ("5MIB", Some(mib)),
            (" 5 M ", Some(mib)),
            ("10kib", Some(10 << 10)),
            ("1.5G", Some(3 << 29)),
            ("1.5gb", Some(3 << 29)),
            ("2TB", Some(2 << 40)),
            ("1P", Some(1 << 50)),
            ("1e3", Some(1000)),
            ("1E3", Some(1000)),
            ("1e3k", Some(1000 << 10)),
            ("0.5", Some(0)),
            ("9007199254740993", Some(9_007_199_254_740_993)),
            ("18446744073709551615", Some(u64::MAX)),
            ("16384P", None),
            ("18446744073709551616", None),
            ("5iB", None),
            ("kb", None),
            ("5X", None),
            ("5bb", None),
            ("5M B", None),
            ("-1G", None),
            ("inf", None),
            ("", None),
        ];
        for (text, want) in cases {
            assert_eq!(parse_size(text), want, "{text:?}");
        }
    }

    #[test]
    fn spaced_flags_join_their_value() {
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = join_spaced(&words(&["--older-than", "30", "-f", "--larger-than", "1K"]));
        assert_eq!(
            got.unwrap(),
            words(&["--older-than=30", "-f", "--larger-than=1K"])
        );
        let kept = join_spaced(&words(&["--", "--newer-than", "2"])).unwrap();
        assert_eq!(kept, words(&["--", "--newer-than", "2"]));
        assert!(join_spaced(&words(&["--smaller-than"])).is_err());
    }

    #[test]
    fn ages_take_days_and_compound_durations() {
        assert_eq!(parse_age_secs("7"), Ok(7 * 86_400));
        assert_eq!(parse_age_secs("0"), Ok(0));
        assert_eq!(parse_age_secs("2h"), Ok(7200));
        assert_eq!(parse_age_secs("30m"), Ok(1800));
        assert_eq!(parse_age_secs("90min"), Ok(5400));
        assert_eq!(parse_age_secs("1d12h"), Ok(129_600));
        assert_eq!(parse_age_secs("1w"), Ok(604_800));
        // gdu --max-age units: 365 + 2 * 30 days.
        assert_eq!(parse_age_secs("1y2mo"), Ok(36_720_000));
        assert_eq!(parse_age_secs("2h30m"), Ok(9000));
        for bad in ["", "h", "-1", "2x", "1.5h", "2h-", "99999999999999999999"] {
            assert!(parse_age_secs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn size_filters_parse_both_forms_and_bound_strictly() {
        let args: Vec<String> = [
            "--larger-than=1K",
            "--smaller-than",
            "2k",
            "--size",
            "--larger-than",
        ]
        .map(String::from)
        .to_vec();
        let mut f = SizeFilter::default();
        let mut i = 0;
        assert_eq!(f.take(&args, &mut i), Some(Ok(())));
        i += 1;
        assert_eq!(f.take(&args, &mut i), Some(Ok(())));
        assert_eq!(i, 2);
        i += 1;
        assert_eq!(f.take(&args, &mut i), None);
        i += 1;
        assert!(f.take(&args, &mut i).unwrap().is_err());
        assert_eq!(
            f,
            SizeFilter {
                larger_than: Some(1024),
                smaller_than: Some(2048)
            }
        );
        assert!(!f.keeps(1024) && f.keeps(1025) && f.keeps(2047) && !f.keeps(2048));
        assert!(f.check().is_ok());
        let none = SizeFilter {
            larger_than: Some(5),
            smaller_than: Some(6),
        };
        assert!(none.check().is_err());
        assert!(SizeFilter::default().keeps(0) && !SizeFilter::default().is_set());
    }

    #[test]
    fn age_bounds_follow_the_empty_cutoff() {
        let now = 100 * 86_400;
        let old = AgeFilter {
            older_than: Some(30 * 86_400),
            newer_than: None,
        };
        assert!(old.keeps_at(Some(now - 30 * 86_400), now));
        assert!(!old.keeps_at(Some(now - 30 * 86_400 + 1), now));
        assert!(!old.keeps_at(None, now));
        let new = AgeFilter {
            older_than: None,
            newer_than: Some(86_400),
        };
        assert!(new.keeps_at(Some(now - 100), now));
        assert!(!new.keeps_at(Some(now - 86_400), now));
        assert!(!new.keeps_at(None, now));
        let both = AgeFilter {
            older_than: Some(86_400),
            newer_than: Some(7 * 86_400),
        };
        assert!(both.keeps_at(Some(now - 3 * 86_400), now));
        assert!(!both.keeps_at(Some(now - 10 * 86_400), now));
        assert!(AgeFilter::default().keeps_at(None, now) && !AgeFilter::default().is_set());
    }

    #[test]
    fn age_flags_parse_both_forms() {
        let args: Vec<String> = [
            "--older-than=3",
            "--newer-than",
            "9",
            "--newer-than=-1",
            "--older-than",
        ]
        .map(String::from)
        .to_vec();
        let mut f = AgeFilter::default();
        let mut i = 0;
        assert_eq!(f.take(&args, &mut i), Some(Ok(())));
        i += 1;
        assert_eq!(f.take(&args, &mut i), Some(Ok(())));
        assert_eq!(
            (i, f.older_than, f.newer_than),
            (2, Some(3 * 86_400), Some(9 * 86_400))
        );
        i += 1;
        assert!(f
            .take(&args, &mut i)
            .unwrap()
            .unwrap_err()
            .contains("invalid age"));
        i += 1;
        assert!(f
            .take(&args, &mut i)
            .unwrap()
            .unwrap_err()
            .contains("requires"));
        assert_eq!(f.take(&["--size".to_string()], &mut 0), None);
    }
}

/// How `rm` reads its PATTERNs: trashy's `--match` kinds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Match {
    /// Shell glob on the original path, its basename or the trash name.
    #[default]
    Glob,
    /// Regular expression searched anywhere in the original path.
    Regex,
    /// Text found anywhere in the original path.
    Substring,
    /// The original path, or a path below it.
    Prefix,
    /// The whole original path, character for character.
    Exact,
    /// One trash item: [`item_id`] of its name and deletion date.
    Id,
}

impl Match {
    pub fn parse(s: &str) -> Result<Match, String> {
        match s {
            "glob" => Ok(Match::Glob),
            "regex" => Ok(Match::Regex),
            "substring" => Ok(Match::Substring),
            "prefix" => Ok(Match::Prefix),
            "exact" => Ok(Match::Exact),
            "id" => Ok(Match::Id),
            _ => Err(format!(
                "invalid --match '{s}' (use exact, glob, regex, substring, prefix or id)"
            )),
        }
    }
}

/// A prefix that names a whole volume: `/`, `\`, or a drive root in any
/// of the spellings Windows accepts (`C:\`, `C:/`, `C:`, `\\?\C:\`).
fn prefix_is_mass(p: &str) -> bool {
    if p == "/" || p == "\\" {
        return true;
    }
    let bare = p.strip_prefix(r"\\?\").unwrap_or(p);
    let s = bare.replace('/', "\\");
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2..].iter().all(|c| *c == b'\\')
}

/// The PATTERN operands of `rm`, read as `kind` says. `texts` keeps them
/// as given; `regex` holds them compiled when `kind` is [`Match::Regex`].
#[derive(Debug, Clone, Default)]
pub struct Patterns {
    pub kind: Match,
    pub texts: Vec<String>,
    pub regex: Vec<regex_lite::Regex>,
    /// Exact operands as typed, before [`crate::orig_path::forms`] expands
    /// them into `texts`. Empty for every other kind.
    pub operands: Vec<String>,
}

/// The stable id `list` prints as `{id}`: the trash name, deletion date and
/// the trash root. A later item that reuses the name and date under another
/// root has another id.
pub fn item_id(name: &str, date: &str, root: &std::path::Path) -> String {
    let root = crate::util::str_from_os_ref(root.as_os_str());
    let root = crate::util::url_encode(root.as_bytes());
    format!(
        "{}@{}@{root}",
        crate::util::url_encode(name.as_bytes()),
        date
    )
}

impl Patterns {
    pub fn new(texts: Vec<String>, kind: Match) -> Result<Patterns, String> {
        let regex = if kind == Match::Regex {
            texts
                .iter()
                .map(|p| regex_lite::Regex::new(p).map_err(|e| format!("invalid regex '{p}': {e}")))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let operands = if kind == Match::Exact {
            texts.clone()
        } else {
            Vec::new()
        };
        Ok(Patterns {
            kind,
            texts,
            regex,
            operands,
        })
    }

    /// Exact-path patterns never compile regular expressions and cannot fail.
    pub fn exact(texts: Vec<String>) -> Patterns {
        Patterns {
            kind: Match::Exact,
            operands: texts.clone(),
            texts,
            regex: Vec::new(),
        }
    }

    /// A pattern whose effective scope is the whole trash, or every entry
    /// under one scope root: a glob or regex that matches every probed
    /// path in such a set, a substring every absolute path contains, or a
    /// prefix whose match key is empty, a volume root, the home directory
    /// or a trash root. The decision is what the pattern matches, not a
    /// list of spellings.
    pub fn is_mass(&self) -> bool {
        if self.unknown_scope_needs_force() {
            return true;
        }
        match self.kind {
            Match::Glob => self.texts.iter().any(|p| glob_is_mass(p)),
            Match::Regex => self.regex.iter().any(regex_is_mass),
            Match::Substring => self.texts.iter().any(|p| substring_is_mass(p)),
            Match::Prefix => self.texts.iter().any(|p| prefix_pattern_is_mass(p)),
            Match::Exact | Match::Id => false,
        }
    }

    /// Whether broad matching is unavailable because no scope root is known.
    pub fn unknown_scope_needs_force(&self) -> bool {
        if crate::rm_match::known_scope_roots().is_some() {
            return false;
        }
        match self.kind {
            Match::Regex | Match::Substring => true,
            Match::Glob => self.texts.iter().any(|text| text.contains(['/', '\\'])),
            Match::Prefix | Match::Exact | Match::Id => false,
        }
    }

    /// [`hit`], and for [`Match::Id`] the id of `name` at `date` under
    /// `root`.
    pub fn selects(
        &self,
        full: &str,
        base: &str,
        name: &str,
        date: &str,
        root: &std::path::Path,
    ) -> bool {
        if self.kind == Match::Id {
            let id = item_id(name, date, root);
            return self.texts.iter().any(|p| p == &id);
        }
        self.hit(full, base, name)
    }

    pub fn hit(&self, full: &str, base: &str, name: &str) -> bool {
        match self.kind {
            Match::Glob => self.glob_hit(full, base, name),
            Match::Regex => self.regex.iter().any(|r| r.is_match(full)),
            Match::Substring => self.texts.iter().any(|p| full.contains(p.as_str())),
            Match::Prefix => self
                .texts
                .iter()
                .any(|p| std::path::Path::new(full).starts_with(std::path::Path::new(p))),
            Match::Exact => self.texts.iter().any(|p| p == full),
            // The date is not here; [`selects`] matches an id.
            Match::Id => false,
        }
    }

    pub(crate) fn glob_hit(&self, full: &str, base: &str, name: &str) -> bool {
        self.texts.iter().any(|p| {
            if !crate::rm_match::scope_roots_are_known() && !p.contains(['/', '\\']) {
                crate::util::fnmatch(p, base) || crate::util::fnmatch(p, name)
            } else {
                glob_hits_path(p, full)
                    || crate::util::fnmatch(p, base)
                    || crate::util::fnmatch(p, name)
            }
        })
    }
}

fn glob_hits_path(pattern: &str, full: &str) -> bool {
    let full_hit = crate::util::fnmatch(pattern, full);
    if !full_hit || pattern.contains(['/', '\\']) {
        return full_hit;
    }
    suppress_inherited_glob_hit(pattern, full_hit, scope_relative(full))
}

fn suppress_inherited_glob_hit(
    pattern: &str,
    full_hit: bool,
    scope: Option<(String, String)>,
) -> bool {
    if let Some((inherited, relative)) = scope {
        if crate::util::fnmatch(pattern, &inherited) {
            return crate::util::fnmatch(pattern, &relative);
        }
    }
    full_hit
}

fn scope_relative(full: &str) -> Option<(String, String)> {
    let roots = crate::rm_match::known_scope_roots()?;
    #[cfg(windows)]
    {
        let shown = crate::util::plain_path(std::path::Path::new(full))
            .to_string_lossy()
            .into_owned();
        let key = crate::win_recycle::path_key(full, &[]);
        let roots: Vec<String> = roots
            .iter()
            .map(|root| crate::win_recycle::path_key(&root.to_string_lossy(), &[]))
            .collect();
        scope_relative_parts(&shown, &key, &roots, b'\\')
    }
    #[cfg(not(windows))]
    {
        let roots: Vec<String> = roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect();
        scope_relative_parts(full, full, &roots, b'/')
    }
}

fn scope_relative_parts(
    shown: &str,
    key: &str,
    roots: &[String],
    separator: u8,
) -> Option<(String, String)> {
    let key_parts: Vec<&str> = key
        .split(char::from(separator))
        .filter(|part| !part.is_empty())
        .collect();
    let root_parts: Vec<Vec<&str>> = roots
        .iter()
        .map(|root| {
            root.split(char::from(separator))
                .filter(|part| !part.is_empty())
                .collect()
        })
        .collect();
    let common = (0..key_parts.len())
        .take_while(|&n| {
            root_parts
                .iter()
                .all(|root| root.get(n) == Some(&key_parts[n]))
        })
        .count();
    if common == 0 {
        // No part of this path is safely distinguishable from the
        // inherited spellings of every known scope. Treat the whole path
        // as inherited so a separator-free glob cannot gain a match from
        // one root's parent while an age filter hides the other roots.
        return Some((shown.to_string(), String::new()));
    }
    let spans = component_spans(shown, separator);
    if spans.len() < common {
        return None;
    }
    let inherited = shown[..spans[common - 1].1].to_string();
    let relative = spans
        .get(common)
        .map_or("", |span| &shown[span.0..])
        .to_string();
    Some((inherited, relative))
}

fn component_spans(path: &str, separator: u8) -> Vec<(usize, usize)> {
    let bytes = path.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        while at < bytes.len() && bytes[at] == separator {
            at += 1;
        }
        let start = at;
        while at < bytes.len() && bytes[at] != separator {
            at += 1;
        }
        if start < at {
            spans.push((start, at));
        }
    }
    spans
}

/// Names a glob has to match before it counts as taking every item, and
/// absolute paths a glob or regex has to match before it counts as taking
/// every entry, or every entry on one volume or under one scope root.
/// `*.*` stays mass because its only literal is `.` and it matches every
/// dotted name. The absolute probes leave out a bare `/` and a one-letter
/// name, so a pattern that matches every real path (`/?*`, `/`, `..`) is
/// mass and one that matches a single letter is not.
fn glob_is_mass(p: &str) -> bool {
    const NAMES: &[&str] = &[
        "a", "b", "z", "0", "9", ".", "-", "_", " ", "ab", "a.b", ".a", "a.", "foo", "*", "?",
    ];
    if NAMES.iter().all(|n| crate::util::fnmatch(p, n)) {
        return true;
    }
    if covers_absolute(|full| crate::util::fnmatch(p, full)) || glob_covers_any_scope(p) {
        return true;
    }
    let only_dot = p.bytes().any(|c| c == b'.')
        && p.bytes()
            .all(|c| matches!(c, b'*' | b'?' | b'[' | b']' | b'.'));
    only_dot
        && ["a.b", ".a", "a.", "foo.bar", "a.b.c"]
            .iter()
            .all(|n| crate::util::fnmatch(p, n))
}

/// A regex that matches the empty string, or every path in one probe set,
/// so `.`, `/`, `..` and `.{2}` are mass and `foo` is not.
fn regex_is_mass(r: &regex_lite::Regex) -> bool {
    r.is_match("") || covers_absolute(|full| r.is_match(full)) || regex_covers_any_scope(r)
}

fn every(probes: &[&str], hit: &mut impl FnMut(&str) -> bool) -> bool {
    probes.iter().all(|p| hit(p))
}

/// True when `hit` accepts every Unix absolute probe, every drive-letter
/// probe, or every probe on one drive.
fn covers_absolute(mut hit: impl FnMut(&str) -> bool) -> bool {
    const UNIX: &[&str] = &[
        "/a",
        "/b/c",
        "/tmp/x",
        "/var/y",
        "/.a",
        "/home/u/a",
        "/x.y",
        "//x",
    ];
    const WIN_ANY: &[&str] = &[r"C:\a", r"D:\x", r"E:\z.y", r"C:\b\c"];
    const WIN_C: &[&str] = &[r"C:\a", r"C:\b\c", r"C:\Users\q", r"C:\z.y"];
    const WIN_D: &[&str] = &[r"D:\a", r"D:\b\c", r"D:\q"];
    every(UNIX, &mut hit)
        || every(WIN_ANY, &mut hit)
        || every(WIN_C, &mut hit)
        || every(WIN_D, &mut hit)
}

/// A glob that matches every entry under a known scope root and names that
/// directory literally. `*e*` is not this: it has no directory, and the
/// home spelling is what made every probe match.
fn glob_covers_any_scope(pat: &str) -> bool {
    let Some(roots) = crate::rm_match::known_scope_roots() else {
        return false;
    };
    roots
        .iter()
        .any(|root| glob_covers_root(pat, &root.to_string_lossy()))
}

fn glob_covers_root(pat: &str, root: &str) -> bool {
    let probes = probes_under(root);
    if !probes.iter().all(|p| crate::util::fnmatch(pat, p)) {
        return false;
    }
    let literal: String = pat
        .chars()
        .take_while(|c| !matches!(c, '*' | '?' | '['))
        .collect();
    let literal = literal.trim_end_matches(['/', '\\']);
    if literal.is_empty() {
        return false;
    }
    let root = root.trim_end_matches(['/', '\\']);
    root.starts_with(literal) || literal.starts_with(root)
}

/// A regex whose match on every probe under a scope root starts at the
/// first character and ends at the same place. That is a prefix of the
/// scope (`^/home/u`), not a letter that happens to sit in the root.
fn regex_covers_any_scope(r: &regex_lite::Regex) -> bool {
    let Some(roots) = crate::rm_match::known_scope_roots() else {
        return false;
    };
    roots
        .iter()
        .any(|root| regex_covers_root(r, &root.to_string_lossy()))
}

fn regex_covers_root(r: &regex_lite::Regex, root: &str) -> bool {
    let probes = probes_under(root);
    let mut end_at: Option<usize> = None;
    for probe in &probes {
        let Some(found) = r.find(probe) else {
            return false;
        };
        if found.start() != 0 {
            return false;
        }
        match end_at {
            None => end_at = Some(found.end()),
            Some(end) if end == found.end() => {}
            Some(_) => return false,
        }
    }
    end_at.is_some()
}

fn probes_under(root: &str) -> Vec<String> {
    let root = root.trim_end_matches(['/', '\\']);
    let sep = if root.contains('\\') { '\\' } else { '/' };
    ["a", "b/c", "z.y", ".q"]
        .into_iter()
        .map(|tail| {
            let tail = if sep == '\\' {
                tail.replace('/', "\\")
            } else {
                tail.to_string()
            };
            format!("{root}{sep}{tail}")
        })
        .collect()
}

/// Whether a broad `selected` pattern takes every recorded original in
/// `all`, or every original under a real scope root. Exact paths, ids,
/// prefixes and literal globs name their selection deliberately. The probe
/// check ([`Patterns::is_mass`]) remains the early error for a prefix that
/// is itself a scope or volume root; this check handles result sets of
/// wildcard globs, regexes and substrings.
pub fn selection_covers_scope(
    pats: &Patterns,
    selected: &[std::path::PathBuf],
    all: &[std::path::PathBuf],
) -> bool {
    let broad = match pats.kind {
        Match::Glob => pats.texts.iter().any(|text| text.contains(['*', '?', '['])),
        Match::Regex | Match::Substring => true,
        // A prefix names a path literally. `Patterns::is_mass` already
        // refuses it when that path is a scope or volume root.
        Match::Prefix | Match::Exact | Match::Id => false,
    };
    if !broad || selected.is_empty() {
        return false;
    }
    crate::rm_match::selection_wipes(selected, all)
}

/// A substring every Unix absolute path contains, or every Windows path
/// contains. When no scope root is known, every substring needs `--force`
/// before this content check matters.
fn substring_is_mass(p: &str) -> bool {
    p.is_empty()
        || ["/", "/a", "/a/b"].iter().all(|s| s.contains(p))
        || [r"\", r"\a", r"\a\b"].iter().all(|s| s.contains(p))
}

/// A prefix whose match key is empty, a volume root, the home directory
/// or a trash root. The raw drive-root spellings stay mass too.
fn prefix_pattern_is_mass(p: &str) -> bool {
    if prefix_is_mass(p) {
        return true;
    }
    let key = crate::rm_match::match_key(std::path::Path::new(p));
    if key.as_os_str().is_empty() {
        return true;
    }
    let shown = key.to_string_lossy();
    if prefix_is_mass(&shown) || shown == "/" || shown == "\\" {
        return true;
    }
    #[cfg(windows)]
    if crate::win_recycle::mass_canonical_key(&crate::win_recycle::path_key(&shown, &[])) {
        return true;
    }
    crate::rm_match::is_scope_root(&key)
}

/// What an `rm` run did, for `--json`.
pub struct RmSummary {
    pub dry_run: bool,
    pub removed: u64,
    pub bytes: u64,
}

impl RmSummary {
    /// The `rm --json` object: the counts and the matched originals.
    pub fn json(&self, matches: &[String]) -> String {
        let mut out = format!(
            "{{\n  \"dry_run\": {},\n  \"removed\": {},\n  \"bytes\": {},\n  \"matches\": [\n",
            self.dry_run, self.removed, self.bytes
        );
        for (i, path) in matches.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            out.push_str(&format!("    \"{}\"", crate::util::json_escape(path)));
        }
        if !matches.is_empty() {
            out.push('\n');
        }
        out.push_str("  ]\n}\n");
        out
    }
}

#[cfg(test)]
mod pattern_tests {
    use super::{Match, Patterns};

    /// An absolute home for this thread. It does not have to exist, and
    /// the checks below do not read `HOME`.
    fn pin_home() -> crate::util::HomeOverride {
        crate::util::override_home(Some(
            std::env::temp_dir().join("rtrash-pattern-home-absent"),
        ))
    }

    #[test]
    fn regex_patterns_search_the_whole_path() {
        let _home = pin_home();
        let p = Patterns::new(vec![r"/old-[0-9]+/".into()], Match::Regex).unwrap();
        assert!(p.hit("/home/u/old-42/a.txt", "a.txt", "a.txt"));
        assert!(!p.hit("/home/u/old-x/a.txt", "a.txt", "a.txt"));
        assert!(!p.is_mass());
        assert!(Patterns::new(vec![".*".into()], Match::Regex)
            .unwrap()
            .is_mass());
        assert!(!Patterns::new(vec![r"\.o$".into()], Match::Regex)
            .unwrap()
            .is_mass());
        assert!(Patterns::new(vec!["(".into()], Match::Regex).is_err());
        let g = Patterns::new(vec!["*.o".into()], Match::Glob).unwrap();
        assert!(g.hit("/x/a.o", "a.o", "a.o"));
        assert!(!g.is_mass());
        for mass in ["*", "*.*", "**", "**/*"] {
            assert!(
                Patterns::new(vec![mass.into()], Match::Glob)
                    .unwrap()
                    .is_mass(),
                "{mass}"
            );
        }
    }

    #[test]
    fn substring_and_exact_match_the_original_path() {
        let _home = pin_home();
        let sub = Patterns::new(vec!["old-pro".into()], Match::Substring).unwrap();
        assert!(sub.hit("/home/u/old-project/a", "a", "a"));
        assert!(!sub.hit("/home/u/new/a", "a", "a"));
        for narrow in ["notes", "b.log"] {
            assert!(
                !Patterns::new(vec![narrow.into()], Match::Substring)
                    .unwrap()
                    .is_mass(),
                "{narrow}"
            );
        }
        assert!(Patterns::new(vec!["/".into()], Match::Substring)
            .unwrap()
            .is_mass());
        let ex = Patterns::new(vec!["/home/u/a".into()], Match::Exact).unwrap();
        assert!(ex.hit("/home/u/a", "a", "a"));
        assert!(!ex.hit("/home/u/a2", "a2", "a2"));
        assert!(!ex.hit("/x/a", "a", "a"));
        assert_eq!(Match::parse("exact"), Ok(Match::Exact));
        assert!(Match::parse("fuzzy").is_err());
    }

    #[test]
    fn exact_match_ignores_globs_and_duplicate_basenames() {
        let _home = pin_home();
        let star = Patterns::new(vec!["/w/*.log".into()], Match::Exact).unwrap();
        assert!(star.hit("/w/*.log", "*.log", "*.log"));
        assert!(!star.hit("/w/notes.log", "notes.log", "notes.log"));
        // The trash's internal name is not a second key.
        assert!(!star.hit("/w/other", "other", "*.log"));
        let dup = Patterns::new(vec!["/w/a/foo".into()], Match::Exact).unwrap();
        assert!(dup.hit("/w/a/foo", "foo", "foo"));
        assert!(!dup.hit("/w/b/foo", "foo", "foo.2"));
        let glob = Patterns::new(vec!["foo".into()], Match::Glob).unwrap();
        assert!(glob.hit("/w/a/foo", "foo", "foo"));
        assert!(glob.hit("/w/b/foo", "foo", "foo.2"));
        let gstar = Patterns::new(vec!["*.log".into()], Match::Glob).unwrap();
        assert!(gstar.hit("/w/*.log", "*.log", "*.log"));
        assert!(gstar.hit("/w/notes.log", "notes.log", "notes.log"));
    }

    #[test]
    fn drive_root_prefixes_are_mass() {
        let _home = pin_home();
        for p in [
            r"C:\", "C:/", "c:\\", "D:", r"\\?\C:\", r"\\?\C:/", r"\\?\d:",
        ] {
            assert!(
                Patterns::new(vec![p.into()], Match::Prefix)
                    .unwrap()
                    .is_mass(),
                "{p}"
            );
        }
        assert!(!Patterns::new(vec![r"C:\Users".into()], Match::Prefix)
            .unwrap()
            .is_mass());
        assert!(
            !Patterns::new(vec![r"C:\safe-junction".into()], Match::Prefix)
                .unwrap()
                .is_mass()
        );
        assert!(Patterns::new(vec!["/".into()], Match::Prefix)
            .unwrap()
            .is_mass());
        assert!(Patterns::new(vec![r"\".into()], Match::Prefix)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn a_glob_of_question_star_matches_every_name() {
        let _home = pin_home();
        assert!(Patterns::new(vec!["?*".into()], Match::Glob)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn a_regex_dot_matches_every_nonempty_path() {
        let _home = pin_home();
        let dot = Patterns::new(vec![".".into()], Match::Regex).unwrap();
        assert!(dot.is_mass());
        assert!(!dot.unknown_scope_needs_force());
        assert!(!Patterns::new(vec![r"\.o$".into()], Match::Regex)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn an_empty_prefix_matches_every_path() {
        let _home = pin_home();
        assert!(Patterns::new(vec![String::new()], Match::Prefix)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn slash_slash_is_a_root_prefix() {
        let _home = pin_home();
        assert!(Patterns::new(vec!["//".into()], Match::Prefix)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn slash_dot_is_a_root_prefix() {
        let _home = pin_home();
        assert!(Patterns::new(vec!["/.".into()], Match::Prefix)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn a_dot_dot_prefix_that_climbs_to_the_root_is_mass() {
        let _home = pin_home();
        assert!(Patterns::new(vec!["/tmp/..".into()], Match::Prefix)
            .unwrap()
            .is_mass());
    }

    #[test]
    fn tilde_is_the_home_root() {
        let _home = pin_home();
        assert!(Patterns::new(vec!["~".into()], Match::Prefix)
            .unwrap()
            .is_mass());
        assert!(
            !Patterns::new(vec!["~/not-a-root-alias".into()], Match::Prefix)
                .unwrap()
                .is_mass()
        );
    }

    #[test]
    fn a_trash_root_alias_is_mass() {
        let _home = pin_home();
        let home = crate::util::home_dir().expect("pinned home");
        let trash = home.join(".local/share/Trash");
        let alias = format!("{}/.", trash.display());
        assert!(Patterns::new(vec![alias], Match::Prefix).unwrap().is_mass());
        assert!(
            Patterns::new(vec!["~/.local/share/Trash/.".into()], Match::Prefix)
                .unwrap()
                .is_mass()
        );
    }

    #[test]
    fn rm_summary_json_lists_the_matches() {
        let sum = super::RmSummary {
            dry_run: true,
            removed: 1,
            bytes: 4096,
        };
        let j = sum.json(&["C:\\a \"b\".txt".into()]);
        assert!(j.contains("\"dry_run\": true"), "{j}");
        assert!(j.contains("\"bytes\": 4096"), "{j}");
        assert!(j.contains(r#""C:\\a \"b\".txt""#), "{j}");
        let none = super::RmSummary {
            dry_run: false,
            removed: 0,
            bytes: 0,
        };
        assert!(none.json(&[]).ends_with("\"matches\": [\n  ]\n}\n"));
    }

    #[test]
    fn item_ids_differ_across_trash_roots() {
        let name = "same.txt";
        let date = "2026-11-20T10:11:12";
        let a = super::item_id(
            name,
            date,
            std::path::Path::new("/fixture/home/.local/share/Trash"),
        );
        let b = super::item_id(name, date, std::path::Path::new("/mnt/disk/.Trash-1000"));
        assert_ne!(a, b);
    }

    #[test]
    fn a_regex_that_matches_every_path_is_mass() {
        let _home = pin_home();
        for mass in ["/", "^/", "..", ".{2}", r"\\"] {
            assert!(
                Patterns::new(vec![mass.into()], Match::Regex)
                    .unwrap()
                    .is_mass(),
                "{mass}"
            );
        }
        let scoped_child = crate::rm_match::known_scope_roots()
            .and_then(|roots| roots.into_iter().next())
            .unwrap_or_else(std::env::temp_dir)
            .join("rtrash-narrow");
        let scoped_child = format!("^{}", regex_lite::escape(&scoped_child.to_string_lossy()));
        for narrow in ["foo", "a", r"^/home/u/proj"]
            .into_iter()
            .map(str::to_owned)
            .chain(std::iter::once(scoped_child))
        {
            assert!(
                !Patterns::new(vec![narrow.clone()], Match::Regex)
                    .unwrap()
                    .is_mass(),
                "{narrow}"
            );
        }
    }

    #[test]
    fn a_glob_that_matches_every_path_is_mass() {
        let _home = pin_home();
        for mass in ["/?*", "/*?", "**/?*", "*/?*", "?:\\*"] {
            assert!(
                Patterns::new(vec![mass.into()], Match::Glob)
                    .unwrap()
                    .is_mass(),
                "{mass}"
            );
        }
        if let Some(root) =
            crate::rm_match::known_scope_roots().and_then(|roots| roots.into_iter().next())
        {
            let root = root.to_string_lossy();
            let sep = if root.contains('\\') { '\\' } else { '/' };
            let mass = format!("{}{sep}*", root.trim_end_matches(['/', '\\']));
            assert!(
                Patterns::new(vec![mass.clone()], Match::Glob)
                    .unwrap()
                    .is_mass(),
                "{mass}"
            );
        }
        let platform_narrow = crate::rm_match::known_scope_roots()
            .and_then(|roots| roots.into_iter().next())
            .unwrap_or_else(std::env::temp_dir)
            .join("rtrash-narrow")
            .join("*")
            .to_string_lossy()
            .into_owned();
        for narrow in ["*.o", "foo"]
            .into_iter()
            .map(str::to_owned)
            .chain(std::iter::once(platform_narrow))
        {
            assert!(
                !Patterns::new(vec![narrow.clone()], Match::Glob)
                    .unwrap()
                    .is_mass(),
                "{narrow}"
            );
        }
    }

    #[test]
    fn a_selection_of_every_entry_under_a_scope_is_mass() {
        let _home = pin_home();
        let star = Patterns::new(vec!["*".into()], Match::Glob).unwrap();
        let files = vec![std::path::PathBuf::from("/tmp/proj/a.txt")];
        assert!(super::selection_covers_scope(&star, &files, &files));
        let literal = Patterns::new(vec!["a.txt".into()], Match::Glob).unwrap();
        assert!(!super::selection_covers_scope(&literal, &files, &files));
        let exact = Patterns::new(vec!["/tmp/proj/a.txt".into()], Match::Exact).unwrap();
        assert!(!super::selection_covers_scope(&exact, &files, &files));
        let by_id =
            Patterns::new(vec!["a.txt@2020-01-01T00:00:00@/tmp".into()], Match::Id).unwrap();
        assert!(!super::selection_covers_scope(&by_id, &files, &files));
        let objects = Patterns::new(vec!["*.o".into()], Match::Glob).unwrap();
        let two = vec![
            std::path::PathBuf::from("/tmp/proj/a.o"),
            std::path::PathBuf::from("/tmp/proj/b.o"),
        ];
        let mut with_other = two.clone();
        with_other.push(std::path::PathBuf::from("/tmp/proj/c.c"));
        assert!(!super::selection_covers_scope(&objects, &two, &with_other));
        assert!(super::selection_covers_scope(&objects, &two, &two));
        let prefix = Patterns::new(vec!["/tmp/proj".into()], Match::Prefix).unwrap();
        assert!(!prefix.is_mass());
        assert!(!super::selection_covers_scope(&prefix, &two, &with_other));
        assert!(!super::selection_covers_scope(&prefix, &two, &two));
        let drives = vec![
            std::path::PathBuf::from(r"E:\a.txt"),
            std::path::PathBuf::from(r"E:\b.txt"),
            std::path::PathBuf::from(r"C:\c.txt"),
        ];
        let on_e = vec![
            std::path::PathBuf::from(r"E:\a.txt"),
            std::path::PathBuf::from(r"E:\b.txt"),
        ];
        let glob = Patterns::new(vec![r"E:\*".into()], Match::Glob).unwrap();
        assert!(!glob.is_mass());
        assert!(super::selection_covers_scope(&glob, &on_e, &drives));
        let one = vec![std::path::PathBuf::from(r"E:\a.txt")];
        assert!(!super::selection_covers_scope(&glob, &one, &drives));
        let regex = Patterns::new(vec![r"^E:\\.*".into()], Match::Regex).unwrap();
        assert!(!regex.is_mass());
        assert!(super::selection_covers_scope(&regex, &on_e, &drives));
    }

    #[test]
    fn inherited_windows_scope_paths_ignore_case_and_prefix_spelling() {
        let roots = [
            crate::win_recycle::path_key(r"C:\Users\FolderO\hm", &[]),
            crate::win_recycle::path_key(r"c:/users/foldero/xdg", &[]),
        ];
        let key = crate::win_recycle::path_key(r"\\?\c:\USERS\FolderO\work\foo.txt", &[]);
        let got =
            super::scope_relative_parts(r"C:\USERS\FolderO\work\foo.txt", &key, &roots, b'\\');
        assert_eq!(
            got,
            Some((r"C:\USERS\FolderO".to_string(), r"work\foo.txt".to_string()))
        );

        let roots = [
            crate::win_recycle::path_key(r"\\server\share\FolderO\hm", &[]),
            crate::win_recycle::path_key(r"\\?\UNC\SERVER\SHARE\foldero\xdg", &[]),
        ];
        let key = crate::win_recycle::path_key(r"\\?\UNC\Server\Share\FolderO\work\foo.txt", &[]);
        let got = super::scope_relative_parts(
            r"\\Server\Share\FolderO\work\foo.txt",
            &key,
            &roots,
            b'\\',
        );
        assert_eq!(
            got,
            Some((
                r"\\Server\Share\FolderO".to_string(),
                r"work\foo.txt".to_string()
            ))
        );
    }

    #[test]
    fn disjoint_scope_roots_treat_the_whole_path_as_inherited() {
        let roots = ["/home/person".to_string(), "/media/data".to_string()];
        let full = "/home/person/work/foo.txt";
        let got = super::scope_relative_parts(full, full, &roots, b'/');
        assert_eq!(got, Some((full.to_string(), String::new())));
        assert!(!super::suppress_inherited_glob_hit("*person*", true, got));
    }
}
