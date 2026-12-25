//! What a text means to npm where a range or a tag can stand, and which
//! versions it takes.
//!
//! npm reads ranges in its loose mode. That takes `==1`, `v 1` and `^ 1`,
//! leaves out a part that it does not understand (`^1, >=3` is `>=3`), and
//! takes `V1` for a tag. To take a range for a tag would say that any version
//! agrees. So this follows the steps of node-semver 7 one by one. The tests
//! hold it to answers of npm 10, 11 and 12, which agree.

use std::cmp::Ordering;

/// Bytes of a text up to which it is read. npm has limits of 250 and 256 for
/// parts of one.
const MAX_LEN: usize = 250;

/// Digits of a number up to which npm surely counts it exactly.
const MAX_DIGITS: usize = 15;

/// What a text means.
#[derive(Debug)]
pub(in super::super) enum Meaning {
    Range(Range),
    Tag,
    /// npm refuses it or takes it for a file, or it is too long.
    Unclear,
}

impl Meaning {
    /// `*` is read as any other range here: that npm takes every version for
    /// one that is asked for so is no rule of ranges.
    pub(in super::super) fn of(text: &str) -> Meaning {
        let text = text.trim_matches([' ', '\t', '\n', '\r']);
        let is_known = |b: u8| b.is_ascii_graphic() || matches!(b, b' ' | b'\t' | b'\n' | b'\r');
        if text.len() > MAX_LEN || !text.bytes().all(is_known) || is_file(text) {
            return Meaning::Unclear;
        }
        // As `encodeURIComponent` leaves it.
        let is_plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b);
        match Range::parse(text) {
            Ok(Some(range)) => Meaning::Range(range),
            Ok(None) if text.bytes().all(is_plain) && full(text).is_none() => Meaning::Tag,
            Ok(None) | Err(TooLarge) => Meaning::Unclear,
        }
    }
}

/// Whether npm takes a text for the path of a file or folder.
fn is_file(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    // npm 10 takes any character for the second dot of `.tar.gz`.
    let is_tar_gz = text
        .strip_suffix("gz")
        .and_then(|t| t.get(..t.len().checked_sub(1)?))
        .is_some_and(|t| t.ends_with(".tar"));
    text.starts_with('.') || text.ends_with(".tgz") || text.ends_with(".tar") || is_tar_gz
}

/// A number that has more than [`MAX_DIGITS`].
#[derive(Debug)]
struct TooLarge;

fn number(digits: &str) -> Result<u64, TooLarge> {
    if digits.len() > MAX_DIGITS {
        return Err(TooLarge);
    }
    digits.parse().map_err(|_| TooLarge)
}

/// The number after this one, as text.
fn next(digits: &str) -> Result<String, TooLarge> {
    Ok((number(digits)? + 1).to_string())
}

/// One part of the text after the last hyphen: `rc` and `1` of `-rc.1`.
/// Numbers come before texts.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    Number(u64),
    Text(String),
}

/// A version. The order is that of SemVer: a pre-release is below its version.
#[derive(Debug, PartialEq, Eq)]
pub(in super::super) struct Version {
    numbers: [u64; 3],
    pre: Vec<Id>,
}

impl Version {
    pub(in super::super) fn parse(text: &str) -> Option<Version> {
        let text = text.trim_matches([' ', '\t', '\n', '\r']);
        if text.len() > MAX_LEN {
            return None;
        }
        Version::of(&full(text)?).ok()
    }

    fn of(p: &Partial<'_>) -> Result<Version, TooLarge> {
        let id = |id: &str| {
            Ok(match id.bytes().all(|b| b.is_ascii_digit()) {
                true => Id::Number(number(id)?),
                false => Id::Text(id.to_string()),
            })
        };
        let pre = p.pre.into_iter().flat_map(|pre| pre.split('.'));
        Ok(Version {
            numbers: [number(p.major)?, number(p.minor)?, number(p.patch)?],
            pre: pre.map(id).collect::<Result<_, _>>()?,
        })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let of_pre = || match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => self.pre.cmp(&other.pre),
        };
        self.numbers.cmp(&other.numbers).then_with(of_pre)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `1`, `1.x` or `1.2.3-rc.1`. A part that is not there is empty.
#[derive(Debug, Clone, Copy)]
struct Partial<'s> {
    major: &'s str,
    minor: &'s str,
    patch: &'s str,
    pre: Option<&'s str>,
}

/// Whether a part stands for any number.
fn is_any(part: &str) -> bool {
    matches!(part, "" | "x" | "X" | "*")
}

/// Whether a text is made of parts with dots between them.
fn is_dotted(text: &str) -> bool {
    let is_part =
        |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    text.split('.').all(is_part)
}

/// What follows the third number: a pre-release, also one without a hyphen,
/// and a build. `None`: something else.
fn tail(text: &str) -> Option<Option<&str>> {
    let pre = match text.split_once('+') {
        Some((pre, build)) if is_dotted(build) => pre,
        Some(_) => return None,
        None => text,
    };
    if pre.is_empty() {
        return Some(None);
    }
    let without = pre.strip_prefix('-').filter(|p| is_dotted(p));
    without.or(Some(pre).filter(|p| is_dotted(p))).map(Some)
}

/// A whole text as a version of which parts can be left out.
fn partial(text: &str) -> Option<Partial<'_>> {
    /// The length of a number or a sign for any.
    fn part(text: &str) -> Option<usize> {
        match text.bytes().take_while(u8::is_ascii_digit).count() {
            0 => text.starts_with(['x', 'X', '*']).then_some(1),
            n => Some(n),
        }
    }
    let mut out = Partial {
        major: "",
        minor: "",
        patch: "",
        pre: None,
    };
    let text = text.trim_start_matches(['v', '=', ' ']);
    let (major, rest) = text.split_at(part(text)?);
    out.major = major;
    let Some(rest) = rest.strip_prefix('.') else {
        return rest.is_empty().then_some(out);
    };
    let (minor, rest) = rest.split_at(part(rest)?);
    out.minor = minor;
    let Some(rest) = rest.strip_prefix('.') else {
        return rest.is_empty().then_some(out);
    };
    let len = part(rest)?;
    // The last digit can belong to what follows: `1.2.34.5` is `1.2.3-4.5`.
    for len in [len, len - 1] {
        if len > 0
            && let Some(pre) = tail(&rest[len..])
        {
            out.patch = &rest[..len];
            out.pre = pre;
            return Some(out);
        }
    }
    None
}

/// The same, with all three numbers.
fn full(text: &str) -> Option<Partial<'_>> {
    partial(text).filter(|p| ![p.major, p.minor, p.patch].into_iter().any(is_any))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Less,
    AtMost,
    Greater,
    AtLeast,
}

/// The operator that a text starts with, and the rest.
fn operator(text: &str) -> (Op, &str) {
    for (sign, op) in [
        ("<=", Op::AtMost),
        (">=", Op::AtLeast),
        ("<", Op::Less),
        (">", Op::Greater),
        ("=", Op::Equal),
    ] {
        if let Some(rest) = text.strip_prefix(sign) {
            return (op, rest);
        }
    }
    (Op::Equal, text)
}

/// A range: the alternatives, each with what has to hold. One without
/// anything takes every version that is no pre-release.
#[derive(Debug)]
pub(in super::super) struct Range(Vec<Vec<(Op, Version)>>);

impl Range {
    /// `None`: it is no range.
    fn parse(text: &str) -> Result<Option<Range>, TooLarge> {
        let words: Vec<&str> = text.split_ascii_whitespace().collect();
        let mut all = Vec::new();
        for part in words.join(" ").split("||") {
            all.extend(alternative(part.trim())?);
        }
        // Beside `*` nothing else counts, so that no pre-release is named.
        if all.iter().any(Vec::is_empty) {
            all = vec![Vec::new()];
        }
        Ok((!all.is_empty()).then_some(Range(all)))
    }

    /// Whether it takes no version from `major` on, but for pre-releases of
    /// `major` itself.
    pub(in super::super) fn ends_before(&self, major: u64) -> bool {
        let is_below = |(op, than): &(Op, Version)| match op {
            Op::Less => than.numbers <= [major, 0, 0],
            Op::AtMost | Op::Equal => than.numbers < [major, 0, 0],
            Op::Greater | Op::AtLeast => false,
        };
        self.0.iter().all(|all| all.iter().any(is_below))
    }

    pub(in super::super) fn has(&self, v: &Version) -> bool {
        let holds = |(op, than): &(Op, Version)| {
            let order = v.cmp(than);
            match op {
                Op::Equal => order.is_eq(),
                Op::Less => order.is_lt(),
                Op::AtMost => order.is_le(),
                Op::Greater => order.is_gt(),
                Op::AtLeast => order.is_ge(),
            }
        };
        // A pre-release has to be asked for by one of the same version.
        let is_named = |all: &[(Op, Version)]| {
            let mut named = all.iter().filter(|(_, than)| !than.pre.is_empty());
            v.pre.is_empty() || named.any(|(_, than)| than.numbers == v.numbers)
        };
        self.0
            .iter()
            .any(|all| all.iter().all(holds) && is_named(all))
    }
}

/// One alternative. `None`: npm finds nothing in it that it understands.
fn alternative(text: &str) -> Result<Option<Vec<(Op, Version)>>, TooLarge> {
    let text = without_builds(text);
    let text = match text.split_once(" - ") {
        Some((from, to)) => match (partial(from), partial(to)) {
            (Some(f), Some(t)) => between((from, f), (to, t))?,
            _ => text,
        },
        None => text,
    };
    let text = joined(&joined(&beside_operators(&text), "~"), "^");
    let mut words: Vec<String> = Vec::new();
    for word in text.split(' ') {
        words.push(without_star(&each(
            &each(&each(word, caret)?, tilde)?,
            any_part,
        )?));
    }
    let text = words.join(" ");
    // A blank at an end leaves an empty word there, which is `*`.
    let is_star = text.is_empty() || text.starts_with(' ') || text.ends_with(' ');
    let mut found = is_star.then(Vec::new);
    for word in text.split_ascii_whitespace() {
        if word == ">=0.0.0" {
            found.get_or_insert_default();
            continue;
        }
        let (op, rest) = operator(word);
        // What is no version is left out.
        if let Some(version) = full(rest) {
            let version = Version::of(&version)?;
            found.get_or_insert_default().push((op, version));
        }
    }
    Ok(found)
}

/// A step for each word of a text.
fn each(text: &str, step: impl Fn(&str) -> Result<String, TooLarge>) -> Result<String, TooLarge> {
    let words: Result<Vec<String>, TooLarge> = text.split_ascii_whitespace().map(step).collect();
    Ok(words?.join(" "))
}

/// A text without its builds, `+...`.
fn without_builds(text: &str) -> String {
    let mut parts = text.split('+');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let mut end = 0;
        for id in part.split('.') {
            let is_id = |b: &u8| b.is_ascii_alphanumeric() || *b == b'-';
            let len = id.bytes().take_while(is_id).count();
            if len == 0 {
                break;
            }
            end += len + usize::from(end > 0);
            if len < id.len() {
                break;
            }
        }
        if end == 0 {
            out.push('+');
        }
        out.push_str(&part[end..]);
    }
    out
}

/// `1.2 - 2.3` as `>=1.2.0 <2.4.0-0`.
fn between(from: (&str, Partial<'_>), to: (&str, Partial<'_>)) -> Result<String, TooLarge> {
    let (text, p) = from;
    let from = match p {
        _ if is_any(p.major) => String::new(),
        _ if is_any(p.minor) => format!(">={}.0.0", p.major),
        _ if is_any(p.patch) => format!(">={}.{}.0", p.major, p.minor),
        _ => format!(">={text}"),
    };
    let (text, p) = to;
    let to = match p.pre {
        _ if is_any(p.major) => String::new(),
        _ if is_any(p.minor) => format!("<{}.0.0-0", next(p.major)?),
        _ if is_any(p.patch) => format!("<{}.{}.0-0", p.major, next(p.minor)?),
        Some(pre) => format!("<={}.{}.{}-{pre}", p.major, p.minor, p.patch),
        None => format!("<={text}"),
    };
    Ok(format!("{from} {to}").trim().to_string())
}

/// `>= 1` as `>=1`: takes one blank after each operator before a version.
fn beside_operators(text: &str) -> String {
    let b = text.as_bytes();
    let is_prefix = |b: u8| matches!(b, b'v' | b'=' | b' ');
    let is_start = |b: u8| b.is_ascii_digit() || matches!(b, b'x' | b'X' | b'*');
    let mut out = String::new();
    let (mut kept, mut at) = (0, 0);
    while at < b.len() {
        let start = at;
        if matches!(b[at], b'<' | b'>') {
            at += 1;
        } else if !is_prefix(b[at]) && !is_start(b[at]) {
            at += 1;
            continue;
        }
        while at < b.len() && is_prefix(b[at]) {
            at += 1;
        }
        if at == b.len() || !is_start(b[at]) {
            continue;
        }
        let mut blank = start;
        for signs in [&b" "[..], b"<>", b"="] {
            blank += usize::from(signs.contains(&b[blank]));
        }
        if b[blank] == b' ' {
            out.push_str(&text[kept..blank]);
            kept = blank + 1;
        }
        at = after_version(text, at);
    }
    out.push_str(&text[kept..]);
    out
}

/// Where the version ends that starts at `at`, as npm looks for it here.
fn after_version(text: &str, at: usize) -> usize {
    let b = text.as_bytes();
    let digits = |at: usize| {
        let rest = b[at..].iter();
        at + rest.take_while(|b| b.is_ascii_digit()).count()
    };
    let ids = |at: usize| {
        let is_id = |b: &&u8| b.is_ascii_alphanumeric() || **b == b'-';
        let part = |at: usize| at + b[at..].iter().take_while(is_id).count();
        let mut end = part(at);
        while end > at && b.get(end) == Some(&b'.') && part(end + 1) > end + 1 {
            end = part(end + 1);
        }
        end
    };
    let build = |at: usize| match b.get(at) {
        Some(b'+') if ids(at + 1) > at + 1 => ids(at + 1),
        _ => at,
    };
    // Three numbers, and a pre-release with or without a hyphen.
    let mut end = digits(at);
    let mut numbers = usize::from(end > at);
    while numbers > 0 && numbers < 3 && b.get(end) == Some(&b'.') && digits(end + 1) > end + 1 {
        end = digits(end + 1);
        numbers += 1;
    }
    if numbers == 3 {
        return build(ids(end));
    }
    // Up to three parts. A number that starts with a zero ends there.
    let part = |at: usize| match b.get(at) {
        Some(b'0' | b'x' | b'X' | b'*') => at + 1,
        _ => digits(at),
    };
    let mut end = part(at);
    for _ in 0..2 {
        if b.get(end) != Some(&b'.') || part(end + 1) == end + 1 {
            return end;
        }
        end = part(end + 1);
    }
    let pre = match b.get(end) {
        Some(b'-') if ids(end + 1) > end + 1 => ids(end + 1),
        _ => end,
    };
    build(pre)
}

/// `~ 1` as `~1` and `~> 1` as well, or `^ 1` as `^1`.
fn joined(text: &str, sign: &str) -> String {
    let mut parts = text.split(sign);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let after = part.strip_prefix('>').filter(|_| sign == "~");
        let after = after.unwrap_or(part);
        out.push_str(sign);
        out.push_str(match after.starts_with(' ') {
            true => after.trim_start(),
            false => part,
        });
    }
    out
}

fn caret(word: &str) -> Result<String, TooLarge> {
    let Some(p) = word.strip_prefix('^').and_then(partial) else {
        return Ok(word.to_string());
    };
    let Partial {
        major,
        minor,
        patch,
        pre,
    } = p;
    if is_any(major) {
        return Ok(String::new());
    }
    if is_any(minor) {
        return Ok(format!(">={major}.0.0 <{}.0.0-0", next(major)?));
    }
    // The first number that is not zero stays.
    let below = match (major, minor) {
        ("0", "0") if !is_any(patch) => format!("0.0.{}-0", next(patch)?),
        ("0", _) => format!("0.{}.0-0", next(minor)?),
        _ => format!("{}.0.0-0", next(major)?),
    };
    let patch = if is_any(patch) { "0" } else { patch };
    let pre = pre.filter(|_| !is_any(p.patch));
    let pre = pre.map(|pre| format!("-{pre}")).unwrap_or_default();
    Ok(format!(">={major}.{minor}.{patch}{pre} <{below}"))
}

fn tilde(word: &str) -> Result<String, TooLarge> {
    let rest = word.strip_prefix('~');
    let rest = rest.map(|r| r.strip_prefix('>').unwrap_or(r));
    let Some(p) = rest.and_then(partial) else {
        return Ok(word.to_string());
    };
    let (major, minor) = (p.major, p.minor);
    if is_any(major) {
        return Ok(String::new());
    }
    if is_any(minor) {
        return Ok(format!(">={major}.0.0 <{}.0.0-0", next(major)?));
    }
    let below = next(minor)?;
    let from = match (p.patch, p.pre) {
        (patch, _) if is_any(patch) => "0".to_string(),
        (patch, Some(pre)) => format!("{patch}-{pre}"),
        (patch, None) => patch.to_string(),
    };
    Ok(format!(">={major}.{minor}.{from} <{major}.{below}.0-0"))
}

/// `1.x`, `>1` or `<=1.2`: a version with a part that stands for any.
fn any_part(word: &str) -> Result<String, TooLarge> {
    let (op, rest) = operator(word);
    let Some(p) = partial(rest) else {
        return Ok(word.to_string());
    };
    let (major, minor) = (p.major, p.minor);
    // A number after a part that stands for any.
    let is_odd = (is_any(major) && !is_any(minor)) || (is_any(minor) && !is_any(p.patch));
    if is_odd || !is_any(p.patch) {
        return Ok(word.to_string());
    }
    if is_any(major) {
        return Ok(match op {
            Op::Less | Op::Greater => "<0.0.0-0".to_string(),
            _ => "*".to_string(),
        });
    }
    let above = match is_any(minor) {
        true => format!("{}.0.0", next(major)?),
        false => format!("{major}.{}.0", next(minor)?),
    };
    let from = match is_any(minor) {
        true => format!("{major}.0.0"),
        false => format!("{major}.{minor}.0"),
    };
    Ok(match op {
        Op::Equal => format!(">={from} <{above}-0"),
        Op::Greater => format!(">={above}"),
        Op::AtLeast => format!(">={from}"),
        Op::Less => format!("<{from}-0"),
        Op::AtMost => format!("<{above}-0"),
    })
}

/// A text without its first `*` and an operator before that.
fn without_star(text: &str) -> String {
    let Some(at) = text.find('*') else {
        return text.to_string();
    };
    let before = &text[..at];
    let before = before.strip_suffix(' ').unwrap_or(before);
    let before = before.strip_suffix('=').unwrap_or(before);
    let before = before.strip_suffix(['<', '>']).unwrap_or(before);
    format!("{before}{}", &text[at + 1..])
}
