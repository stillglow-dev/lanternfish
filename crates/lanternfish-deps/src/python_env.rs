//! The environments that a Python lockfile is for: which of them has a marker.
//!
//! What a lockfile installs depends on the version of Python and the platform.
//! Two markers on the way to a package can only be combined when each is known
//! for every environment, so a marker is read as the set of those that meet it.
//! Environments that no marker of the lockfile tells apart are one. The values
//! of `platform_release` and `platform_version` cannot be listed, but a marker
//! only compares them with texts, and so there is one environment for each way
//! in which these comparisons can end. What is not known (a platform with a name
//! that is not listed here, a comparison that is not understood) is in the wider
//! of two sets and not in the other.
//!
//! Versions of uv compare differently ([`Rule`]), and no lockfile says which one
//! installs it: its `revision` tells at most which one wrote it, and an older uv
//! reads it too. So each rule has environments of its own, and what is certain
//! is there with every rule ([`Envs::told_in`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::model::Ecosystem;
use crate::python_marker::{Key, Marker, OPERATORS, Python, Reader, Test, named, usual};
use crate::version::{Range, Version, parse_range};
use crate::work::step;

/// A longer marker is not looked at. uv writes long ones for groups that are
/// in conflict.
const MAX_MARKER: usize = 1 << 16;
/// With more comparisons than these, those of the version of Python, or of the
/// platform, are not looked at.
const MAX_PYTHONS: usize = 128;
/// Most versions of Python that are kept beside the usual ones.
const MAX_NAMED: usize = MAX_PYTHONS * 4;
const MAX_PLACES: usize = 256;
/// The same for those of the release, or of the version, of a platform. A
/// project with all of `pyobjc` has some 20.
const MAX_KERNELS: usize = 64;
/// Most texts that are looked for in one of them.
const MAX_PARTS: usize = 3;
/// Most environments that are told apart, and most with the releases and
/// versions of the platforms.
const MAX_ENVS: usize = 2048;
const MAX_ALL_ENVS: usize = 1 << 14;

/// Some of the environments. Most lockfiles tell few apart, and a search has very
/// many of these: a small one has no memory of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Set {
    Few(u64),
    Many(Box<[u64]>),
}

impl Set {
    fn of(words: Vec<u64>) -> Set {
        match words.as_slice() {
            [one] => Set::Few(*one),
            _ => Set::Many(words.into()),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Set::Few(w) => *w == 0,
            Set::Many(all) => all.iter().all(|w| *w == 0),
        }
    }

    /// The sets of one lockfile have one length.
    fn with(&self, o: &Set, f: impl Fn(u64, u64) -> u64) -> Set {
        match (self, o) {
            (Set::Few(a), Set::Few(b)) => Set::Few(f(*a, *b)),
            (Set::Many(a), Set::Many(b)) => {
                Set::Many(a.iter().zip(b).map(|(a, b)| f(*a, *b)).collect())
            }
            _ => unreachable!("sets of two lockfiles"),
        }
    }

    pub(crate) fn and(&self, o: &Set) -> Set {
        self.with(o, |a, b| a & b)
    }

    pub(crate) fn or(&self, o: &Set) -> Set {
        self.with(o, |a, b| a | b)
    }

    pub(crate) fn without(&self, o: &Set) -> Set {
        self.with(o, |a, b| a & !b)
    }
}

/// The environments that may meet a marker, and those that do for certain.
#[derive(Debug, Clone)]
pub(crate) struct Met {
    pub(crate) may: Set,
    pub(crate) sure: Set,
}

/// A marker with its comparisons as numbers: each is read once.
#[derive(Debug)]
enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    /// Of [`Conditions::ranges`].
    Python(usize),
    /// Of [`Conditions::ranges`], where Python is CPython: that has the same
    /// version. What another one has is not known.
    Implementation(usize),
    /// Of [`Conditions::tests`].
    Place(usize),
    Extra(bool, String),
    Other,
    /// Too long or too deep, or no marker.
    Unread,
}

/// The conditions of a lockfile and of what asks for its packages. Each has a
/// number; the one without a marker is 0.
#[derive(Debug, Default)]
pub(crate) struct Conditions {
    /// They are read as Poetry does, and not as uv.
    poetry: bool,
    all: Vec<Condition>,
    /// How many parts each has, and whether it names an extra.
    sizes: Vec<(usize, bool)>,
    /// The extras that each names with `==`, for the few that do.
    named: HashMap<usize, Vec<String>>,
    known: HashMap<(String, String), usize>,
    /// The comparisons of the version of Python: of the full one, or not.
    ranges: Vec<(bool, Range)>,
    known_ranges: HashMap<String, usize>,
    /// Those of the platform.
    tests: Vec<(Key, Test, String)>,
    known_tests: HashMap<(Key, Test, String), usize>,
    /// The names of extras in them.
    extras: HashSet<String>,
    /// The versions of Python that they name.
    pythons: HashSet<(u32, u32, u32)>,
    /// Whether one is of the version of the implementation.
    of_implementation: bool,
    /// Whether one is [`Condition::Unread`].
    unread: bool,
    /// Whether they name versions of Python that are not in `pythons`.
    unnamed: bool,
}

impl Conditions {
    pub(crate) fn new(poetry: bool) -> Self {
        let mut none = Conditions {
            poetry,
            ..Conditions::default()
        };
        none.add(None, None);
        none
    }

    /// `python` is a range as Poetry writes it.
    pub(crate) fn add(&mut self, marker: Option<&str>, python: Option<&str>) -> usize {
        let key = [marker, python].map(|t| t.unwrap_or_default().trim().to_string());
        let key: (String, String) = key.into();
        if let Some(known) = self.known.get(&key) {
            return *known;
        }
        let read = |t: &str| (t.len() <= MAX_MARKER).then(|| Reader::read(t)).flatten();
        let mut both = Vec::new();
        match key.0.as_str() {
            "" => {}
            // Poetry's word for one that nothing meets.
            "<empty>" => both.push(Condition::Any(Vec::new())),
            text => match read(text) {
                Some(marker) => both.push(self.condition(marker)),
                None => {
                    self.unread = true;
                    both.push(Condition::Unread);
                }
            },
        }
        let range = match key.1.as_str() {
            "" | "*" => None,
            text => parse_range(Ecosystem::Pypi, text),
        };
        both.extend(range.map(|r| self.condition(Marker::Python(true, r))));
        match self.pythons.len() < MAX_NAMED {
            true => self.pythons.extend(named(&key.0).chain(named(&key.1))),
            false => self.unnamed |= named(&key.0).chain(named(&key.1)).next().is_some(),
        }
        let all = Condition::All(both);
        self.sizes.push((size(&all), names_extra(&all)));
        let mut names = BTreeSet::new();
        extras_in(&all, &mut names);
        if !names.is_empty() {
            let names = names.into_iter().map(str::to_string);
            self.named.insert(self.all.len(), names.collect());
        }
        self.all.push(all);
        self.known.insert(key, self.all.len() - 1);
        self.all.len() - 1
    }

    /// Of [`Self::ranges`].
    fn range(&mut self, full: bool, range: Range) -> usize {
        let next = self.ranges.len();
        let at = self.known_ranges.entry(format!("{full}{range:?}"));
        let at = *at.or_insert(next);
        if at == next {
            self.ranges.push((full, range));
        }
        at
    }

    fn condition(&mut self, marker: Marker) -> Condition {
        // Poetry knows an order of the releases of a platform alone. For it
        // `platform_version >= '10'` is met by no value.
        let never = match &marker {
            Marker::Place(key, test, _) => test.is_of_order() && *key != Key::Release,
            Marker::Implementation(order, _) => *order,
            _ => false,
        };
        if self.poetry && never {
            return Condition::Any(Vec::new());
        }
        // And it writes the opposite of such a one as `platform_version == '>= 10'`,
        // a text that no platform has.
        if let (true, Marker::Place(_, test @ (Test::Is | Test::IsNot), text)) =
            (self.poetry, &marker)
            && text.starts_with(OPERATORS)
        {
            return match test {
                Test::Is => Condition::Any(Vec::new()),
                _ => Condition::All(Vec::new()),
            };
        }
        match marker {
            Marker::All(of) => Condition::All(of.into_iter().map(|m| self.condition(m)).collect()),
            Marker::Any(of) => Condition::Any(of.into_iter().map(|m| self.condition(m)).collect()),
            Marker::Python(full, range) => Condition::Python(self.range(full, range)),
            Marker::Implementation(_, range) => {
                self.of_implementation = true;
                Condition::Implementation(self.range(true, range))
            }
            Marker::Place(key, test, text) => {
                let next = self.tests.len();
                let of = (key, test, text);
                let at = *self.known_tests.entry(of.clone()).or_insert(next);
                if at == next {
                    self.tests.push(of);
                }
                Condition::Place(at)
            }
            Marker::Extra(on, name) => {
                self.extras.insert(name.clone());
                Condition::Extra(on, name)
            }
            Marker::Other => Condition::Other,
        }
    }

    /// The extras that the condition `at` names with `==`.
    pub(crate) fn extras_of(&self, at: usize) -> &[String] {
        self.named.get(&at).map_or(&[], Vec::as_slice)
    }

    /// Whether a condition names this extra.
    pub(crate) fn has_extra(&self, name: &str) -> bool {
        self.extras.contains(name)
    }
}

/// Which extras a marker is read for.
#[derive(Debug, Clone)]
pub(crate) struct Extras<'t> {
    /// Tells it from others in what is kept.
    pub(crate) id: usize,
    pub(crate) on: Vec<&'t str>,
    pub(crate) off: Rc<HashSet<String>>,
    /// Any other; `None`: that is not known.
    pub(crate) rest: Option<bool>,
    /// Each can be there or not, and what a marker says of it is met.
    pub(crate) either: bool,
    /// The same where a marker has one extra at a time, as Poetry 1.4
    /// reads it: for that nothing meets `extra == 'a' and extra == 'b'`.
    pub(crate) one: bool,
}

/// Most extras of a marker that are each looked at alone.
const MAX_ALONE: usize = 16;

impl Extras<'_> {
    /// Nothing is known of any extra.
    pub(crate) fn any() -> Self {
        Extras {
            id: usize::MAX,
            on: Vec::new(),
            off: Rc::default(),
            rest: None,
            either: false,
            one: false,
        }
    }

    fn has(&self, name: &str) -> Option<bool> {
        if self.on.contains(&name) {
            return Some(true);
        }
        match self.off.contains(name) {
            true => Some(false),
            false => self.rest,
        }
    }
}

/// A platform with an implementation of Python. A value that is `None` is none
/// of those in [`known`].
#[derive(Debug, Clone, Copy)]
struct Place {
    sys: Option<&'static str>,
    system: Option<&'static str>,
    os: Option<&'static str>,
    machine: Option<&'static str>,
    implementation: Option<(&'static str, &'static str)>,
}

type Platform = (
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
    &'static [Option<&'static str>],
);

const PLATFORMS: &[Platform] = &[
    (
        Some("linux"),
        Some("Linux"),
        Some("posix"),
        &[
            Some("x86_64"),
            Some("aarch64"),
            Some("i686"),
            Some("armv7l"),
            Some("armv6l"),
            Some("ppc64le"),
            Some("s390x"),
            Some("riscv64"),
            None,
        ],
    ),
    (
        Some("darwin"),
        Some("Darwin"),
        Some("posix"),
        &[Some("arm64"), Some("x86_64")],
    ),
    (
        Some("win32"),
        Some("Windows"),
        Some("nt"),
        &[Some("AMD64"), Some("ARM64"), Some("x86")],
    ),
    (Some("cygwin"), None, Some("posix"), &[Some("x86_64")]),
    (
        Some("emscripten"),
        Some("Emscripten"),
        Some("posix"),
        &[Some("wasm32")],
    ),
    (
        Some("android"),
        Some("Android"),
        Some("posix"),
        &[Some("aarch64"), Some("x86_64")],
    ),
    (
        Some("ios"),
        Some("iOS"),
        Some("posix"),
        &[Some("arm64"), Some("x86_64")],
    ),
    (None, None, Some("posix"), &[Some("amd64"), None]),
];

const IMPLEMENTATIONS: [Option<(&str, &str)>; 4] = [
    Some(("CPython", "cpython")),
    Some(("PyPy", "pypy")),
    Some(("GraalVM", "graalpy")),
    None,
];

/// The values of `key` that some [`Place`] has.
fn known(key: Key, text: &str) -> bool {
    let mut platforms = PLATFORMS.iter();
    match key {
        Key::Sys => platforms.any(|p| p.0 == Some(text)),
        Key::System => platforms.any(|p| p.1 == Some(text)),
        Key::Machine => platforms.any(|p| p.3.contains(&Some(text))),
        Key::Implementation => {
            text == "Jython" || IMPLEMENTATIONS.iter().flatten().any(|i| i.0 == text)
        }
        Key::ImplementationName => IMPLEMENTATIONS.iter().flatten().any(|i| i.1 == text),
        // Every place has a name for its kind of system.
        Key::Os | Key::Release | Key::Version | Key::ImplementationVersion => false,
    }
}

impl Place {
    fn is_cpython(&self) -> bool {
        self.implementation == IMPLEMENTATIONS[0]
    }

    fn all() -> impl Iterator<Item = Place> {
        PLATFORMS.iter().flat_map(|&(sys, system, os, machines)| {
            machines.iter().flat_map(move |&machine| {
                IMPLEMENTATIONS.map(|implementation| Place {
                    sys,
                    system,
                    os,
                    machine,
                    implementation,
                })
            })
        })
    }

    fn is_darwin(&self) -> bool {
        self.sys == Some("darwin")
    }

    fn meets(&self, key: Key, test: Test, text: &str, rule: Rule) -> Option<bool> {
        let value = match key {
            Key::Sys => self.sys,
            Key::System => self.system,
            Key::Os => self.os,
            Key::Machine => self.machine,
            Key::Implementation => self.implementation.map(|i| i.0),
            Key::ImplementationName => self.implementation.map(|i| i.1),
            Key::Release | Key::Version | Key::ImplementationVersion => None,
        };
        let test = match test {
            // A name has no order.
            Test::Below | Test::Above if rule != Rule::Texts => return Some(false),
            Test::AtMost | Test::AtLeast if rule != Rule::Texts => Test::Is,
            test => test,
        };
        Some(match (test, value) {
            (Test::Is, Some(v)) => v == text,
            (Test::IsNot, Some(v)) => v != text,
            (Test::In, Some(v)) => text.contains(v),
            (Test::NotIn, Some(v)) => !text.contains(v),
            (Test::Has, Some(v)) => v.contains(text),
            (Test::HasNot, Some(v)) => !v.contains(text),
            // By the order of the texts.
            (Test::Below, Some(v)) => v < text,
            (Test::AtMost, Some(v)) => v <= text,
            (Test::Above, Some(v)) => v > text,
            (Test::AtLeast, Some(v)) => v >= text,
            (Test::Is, None) if known(key, text) => false,
            (Test::IsNot, None) if known(key, text) => true,
            (_, None) => return None,
        })
    }
}

/// How a tool compares what is not a version of Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// uv before 0.11.22: everything by the order of the texts.
    Texts,
    /// uv from 0.11.22 on: only a release and a version of a platform have an
    /// order, that of the texts. For anything else `<=` is `==`, and nothing
    /// meets `<`.
    Names,
    /// uv from 0.12.16 on: on macOS a release is a version, where the marker
    /// has one.
    Releases,
    /// Poetry: every release is a version, and nothing else has an order.
    Poetry,
}

const RULES_OF_UV: [Rule; 3] = [Rule::Texts, Rule::Names, Rule::Releases];

/// The digits that a release starts with: `6.5.0` of `6.5.0-13-generic`. Both
/// tools leave the rest out.
fn plain_version(text: &str) -> &str {
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.'));
    text[..end.unwrap_or(text.len())].trim_end_matches('.')
}

/// The range of releases that `test` with `text` is for, where the rule
/// compares versions; `None` where it compares texts.
fn releases_of(test: Test, text: &str, rule: Rule) -> Option<Range> {
    let op = match test {
        Test::Is => "==",
        Test::IsNot => "!=",
        Test::Below => "<",
        Test::AtMost => "<=",
        Test::Above => ">",
        Test::AtLeast => ">=",
        _ => return None,
    };
    let text = text.trim();
    let every = text
        .strip_suffix(".*")
        .filter(|_| matches!(test, Test::Is | Test::IsNot));
    let version = every.unwrap_or(text);
    if rule != Rule::Poetry {
        Version::parse(Ecosystem::Pypi, version)?;
    }
    let plain = plain_version(version);
    Version::parse(Ecosystem::Pypi, plain)?;
    let all = if every.is_some() { ".*" } else { "" };
    parse_range(Ecosystem::Pypi, &format!("{op}{plain}{all}"))
}

/// How each of some comparisons of one text that cannot be listed ends; `None`
/// where that is not known.
type Ends = Vec<Option<bool>>;

/// Each way in which `tests` of the release (or with `false` of the version) of
/// a platform can end together. Without any there is one.
fn ends_of(tests: &[&(Key, Test, String)], release: bool, rule: Rule, darwin: bool) -> Vec<Ends> {
    if tests.is_empty() || tests.len() > MAX_KERNELS {
        return vec![vec![None; tests.len()]];
    }
    let is_part = |t: Test| matches!(t, Test::In | Test::NotIn | Test::Has | Test::HasNot);
    let not = |t: Test| matches!(t, Test::NotIn | Test::HasNot);
    // What is looked for in it, or it in what, can be there or not.
    let mut parts: Vec<(bool, &str)> = Vec::new();
    for (_, test, text) in tests.iter().filter(|t| is_part(t.1)) {
        let part = (matches!(test, Test::Has | Test::HasNot), text.as_str());
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    let known_parts = parts.len() <= MAX_PARTS;
    let ways = if known_parts { 1 << parts.len() } else { 1 };
    let as_versions = release && (rule == Rule::Poetry || rule == Rule::Releases && darwin);
    let ranges: Vec<Option<Range>> = tests
        .iter()
        .filter(|_| as_versions)
        .map(|(_, test, text)| releases_of(*test, text, rule))
        .collect();
    // Before all of the texts, each of them, and right after it. Those that are
    // not one of the texts stand for many.
    let mut values: Vec<(String, bool)> = vec![(String::new(), false), ("0".into(), false)];
    for (_, _, text) in tests.iter().filter(|t| !is_part(t.1)) {
        values.extend([(text.clone(), true), (format!("{text}\u{1}"), false)]);
        if as_versions {
            let plain = plain_version(text.trim());
            // The same version with up to three numbers, as real ones have.
            let zeros = ["", ".0", ".0.0"].into_iter();
            let all = zeros.map(|zeros| (format!("{plain}{zeros}"), true));
            values.extend(all.filter(|(v, _)| v == plain || v.matches('.').count() < 3));
            values.push((format!("{plain}.0.0.1"), false));
        }
    }
    step(values.len() * ways * tests.len());
    let mut seen: HashSet<Ends> = HashSet::new();
    let mut out: Vec<Ends> = Vec::new();
    for (value, is_one) in &values {
        let version = Version::parse(Ecosystem::Pypi, value);
        // A release that is compared as a version is one.
        if as_versions && version.is_none() {
            continue;
        }
        for way in 0..ways {
            let end = |(i, (_, test, text)): (usize, &&(Key, Test, String))| {
                if is_part(*test) {
                    let has = matches!(test, Test::Has | Test::HasNot);
                    if *is_one {
                        let there = match has {
                            true => value.contains(text.as_str()),
                            false => text.contains(value.as_str()),
                        };
                        return Some(there != not(*test));
                    }
                    let at = parts.iter().position(|p| *p == (has, text.as_str()))?;
                    return known_parts.then_some((way >> at & 1 == 1) != not(*test));
                }
                if let Some(Some(range)) = ranges.get(i) {
                    return range.admits(version.as_ref()?);
                }
                Some(match test {
                    Test::Is => value == text,
                    Test::IsNot => value != text,
                    Test::Below => value < text,
                    Test::AtMost => value <= text,
                    Test::Above => value > text,
                    _ => value >= text,
                })
            };
            let ends: Ends = tests.iter().enumerate().map(end).collect();
            if seen.insert(ends.clone()) {
                out.push(ends);
            }
        }
    }
    out
}

/// How `tests` end for each release and version of a platform; empty when there
/// are more than `most` ways.
fn kernels_of(tests: &[(Key, Test, String)], most: usize, rule: Rule, darwin: bool) -> Vec<Ends> {
    let of = |key: Key| -> Vec<usize> {
        let all = tests.iter().enumerate();
        all.filter(|(_, t)| t.0 == key).map(|(i, _)| i).collect()
    };
    let ends = |at: &[usize], release: bool| {
        let of: Vec<_> = at.iter().map(|i| &tests[*i]).collect();
        ends_of(&of, release, rule, darwin)
    };
    let (releases, versions) = (of(Key::Release), of(Key::Version));
    let (by_release, by_version) = (ends(&releases, true), ends(&versions, false));
    if by_release.len() * by_version.len() > most {
        return Vec::new();
    }
    step(by_release.len() * by_version.len() * tests.len());
    let mut out = Vec::new();
    for r in &by_release {
        for v in &by_version {
            let mut all = vec![None; tests.len()];
            for (at, ends) in [(&releases, r), (&versions, v)] {
                at.iter().zip(ends).for_each(|(i, e)| all[*i] = *e);
            }
            out.push(all);
        }
    }
    out
}

/// A platform with an implementation of Python, a release and a version, as far
/// as the comparisons of a lockfile tell it from others.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Host {
    /// How each of [`Conditions::tests`] ends.
    ends: Ends,
    /// Whether Python is CPython, where that is asked for.
    cpython: bool,
    /// Whether all comparisons fail here that were not looked at.
    fails: bool,
}

/// The hosts by `rule`; empty when there are more than `most`. Without `kernels`
/// nothing is known of releases and versions.
fn hosts_of(conditions: &Conditions, rule: Rule, most: usize, kernels: bool) -> Vec<Host> {
    let tests = &conditions.tests;
    let some = tests.iter().any(|t| is_of_kernel(t.0));
    let [others, darwins] = [false, true].map(|darwin| match some && kernels {
        true => kernels_of(tests, most, rule, darwin),
        false => vec![vec![None; tests.len()]],
    });
    if others.is_empty() || darwins.is_empty() {
        return Vec::new();
    }
    let mut seen: HashSet<Host> = HashSet::new();
    let mut out = Vec::new();
    let mut kinds = HashSet::new();
    for p in Place::all() {
        step(tests.len());
        let ends = tests.iter().map(|(k, t, v)| p.meets(*k, *t, v, rule));
        let place = Host {
            ends: ends.collect(),
            cpython: conditions.of_implementation && p.is_cpython(),
            fails: false,
        };
        if !kinds.insert((place.clone(), some && p.is_darwin())) {
            continue;
        }
        for kernel in if p.is_darwin() { &darwins } else { &others } {
            if out.len() >= most {
                return Vec::new();
            }
            step(1);
            let mut host = place.clone();
            for (i, end) in kernel.iter().enumerate() {
                if is_of_kernel(tests[i].0) {
                    host.ends[i] = *end;
                }
            }
            if seen.insert(host.clone()) {
                out.push(host);
            }
        }
    }
    out
}

/// The hosts for one way to compare. When how some comparisons end is not
/// known, or was not looked at, there is a second world where all of these fail:
/// what is there in both is there however they end.
#[derive(Debug)]
struct World {
    /// Numbers the rules that differ for the lockfile.
    rule: usize,
    hosts: Vec<Host>,
}

/// Whether how a comparison ends is not known without the hosts.
fn is_of_kernel(key: Key) -> bool {
    matches!(key, Key::Release | Key::Version)
}

/// `w`, where all that is not known of releases and versions fails, and all that
/// was not looked at.
fn firm_of(w: &World, tests: &[(Key, Test, String)]) -> World {
    let mut seen = HashSet::new();
    let mut hosts = w.hosts.clone();
    for h in &mut hosts {
        h.fails = true;
        for (end, (key, ..)) in h.ends.iter_mut().zip(tests) {
            if is_of_kernel(*key) {
                *end = Some(*end == Some(true));
            }
        }
    }
    hosts.retain(|h| seen.insert(h.clone()));
    World {
        rule: w.rule,
        hosts,
    }
}

/// The worlds of a lockfile. Without `all_read` there are comparisons that were
/// not looked at beside those of the platforms.
fn worlds_of(conditions: &Conditions, pythons: usize, all_read: bool) -> Vec<World> {
    let tests = &conditions.tests;
    // One host, and no comparison is looked at.
    let unknown = || {
        let any = World {
            rule: 0,
            hosts: vec![Host {
                ends: Vec::new(),
                cpython: false,
                fails: false,
            }],
        };
        let firm = firm_of(&any, tests);
        vec![any, firm]
    };
    if tests.len() > MAX_PLACES {
        return unknown();
    }
    // The rules differ in the order of values alone, and in what is equal to a
    // release.
    let differs = |(key, test, _): &(Key, Test, String)| test.is_of_order() || *key == Key::Release;
    let rules = match (conditions.poetry, tests.iter().any(differs)) {
        (true, _) => &[Rule::Poetry][..],
        (_, true) => &RULES_OF_UV,
        (_, false) => &RULES_OF_UV[2..],
    };
    let make = |kernels: bool| {
        let mut worlds: Vec<World> = Vec::new();
        for rule in rules {
            let hosts = hosts_of(conditions, *rule, MAX_ALL_ENVS / pythons.max(1), kernels);
            let known = |w: &World| {
                w.hosts.len() == hosts.len() && {
                    let had: HashSet<&Host> = w.hosts.iter().collect();
                    hosts.iter().all(|h| had.contains(h))
                }
            };
            if !worlds.iter().any(known) {
                worlds.push(World {
                    rule: worlds.len(),
                    hosts,
                });
            }
        }
        let open = |(i, end): (usize, &Option<bool>)| end.is_none() && is_of_kernel(tests[i].0);
        let is_open = |h: &Host| h.ends.iter().enumerate().any(open);
        let some = worlds
            .iter()
            .filter(|w| !all_read || w.hosts.iter().any(is_open));
        let firm: Vec<World> = some.map(|w| firm_of(w, tests)).collect();
        worlds.extend(firm);
        worlds
    };
    let size = |w: &[World]| w.iter().map(|w| w.hosts.len()).sum::<usize>() * pythons.max(1);
    // One without a host had too many.
    let fits = |w: &[World], most: usize| w.iter().all(|w| !w.hosts.is_empty()) && size(w) <= most;
    let all = make(true);
    if fits(&all, MAX_ALL_ENVS) {
        return all;
    }
    let few = make(false);
    match fits(&few, MAX_ENVS) {
        true => few,
        false => unknown(),
    }
}

/// In which of the [`World`]s something is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Told {
    /// Whichever version of the tool compares.
    Always,
    /// With some versions of the tool, and not with others.
    ByVersion,
    /// That is not known.
    Perhaps,
}

/// The environments, and what is known of each condition.
#[derive(Debug)]
pub(crate) struct Envs {
    conditions: Conditions,
    /// One of each kind; empty when they are not told apart.
    pythons: Vec<Python>,
    hosts: Vec<Host>,
    /// The environments of each world, when there are several, and its rule.
    worlds: Vec<(usize, Set)>,
    /// All that the lockfile is for.
    every: Set,
    /// By comparison.
    ranges: Vec<Met>,
    tests: Vec<Met>,
    /// The ranges, for the version of the implementation.
    implementations: Vec<Met>,
    /// Any comparison that was not looked at.
    unread: Met,
    /// By condition and, for one that names an extra, [`Extras::id`].
    met: HashMap<(usize, usize), Rc<Met>>,
}

impl Envs {
    /// For the versions of Python of `requires`; without it, or when it is not
    /// understood, for all. `limits` are conditions of which one has to be met,
    /// if there are any.
    pub(crate) fn new(requires: Option<&str>, limits: &[usize], conditions: Conditions) -> Self {
        let text = requires.unwrap_or_default().trim();
        let text = if text.len() <= MAX_MARKER { text } else { "" };
        let allowed = match text {
            "" => None,
            text => parse_range(Ecosystem::Pypi, text),
        };
        let ranges = &conditions.ranges;
        let mut pythons = Vec::new();
        let few = ranges.len() <= MAX_PYTHONS && !conditions.unnamed;
        if few {
            let mut kinds = HashSet::new();
            let named = named(text).chain(conditions.pythons.iter().copied());
            let mut all: Vec<_> = usual().chain(named).collect();
            all.sort_unstable();
            all.dedup();
            let all = all.into_iter().filter_map(Python::read);
            for v in all.filter(|v| allowed.as_ref().is_none_or(|a| v.is_in(a))) {
                step(ranges.len());
                let kind: Vec<_> = ranges.iter().map(|(full, r)| v.meets(*full, r)).collect();
                if kinds.insert(kind) {
                    pythons.push(v);
                }
            }
        }
        let all_read = few && !conditions.unread;
        let worlds = worlds_of(&conditions, pythons.len(), all_read);
        let hosts = worlds.iter().flat_map(|w| w.hosts.iter().cloned());
        let none = Set::of(Vec::new());
        let mut envs = Envs {
            hosts: hosts.collect(),
            conditions,
            pythons,
            worlds: Vec::new(),
            every: none.clone(),
            ranges: Vec::new(),
            tests: Vec::new(),
            implementations: Vec::new(),
            unread: Met {
                may: none.clone(),
                sure: none,
            },
            met: HashMap::new(),
        };
        if worlds.len() > 1 {
            let mut from = 0;
            for w in &worlds {
                let here = from..from + w.hosts.len();
                from = here.end;
                let set = envs.set_by(|_, h| here.contains(&h));
                envs.worlds.push((w.rule, set));
            }
        }
        envs.every = envs.set(|_, _| true);
        // Without environments that are told apart nothing is known of them.
        let ranges = envs.conditions.ranges.iter();
        let ranges = ranges.filter(|_| !envs.pythons.is_empty());
        envs.ranges = ranges
            .map(|(full, r)| envs.told(|p, _| p?.meets(*full, r)))
            .collect();
        let tests = 0..envs.conditions.tests.len();
        let tests = tests.filter(|i| envs.hosts.iter().any(|h| *i < h.ends.len()));
        envs.tests = tests.map(|i| envs.told(|_, h| *h?.ends.get(i)?)).collect();
        if envs.conditions.of_implementation && few {
            let ranges = envs.conditions.ranges.iter();
            let of = |r: &Range, p: Option<&Python>, h: Option<&Host>| {
                h.filter(|h| h.cpython).and(p)?.meets(true, r)
            };
            envs.implementations = ranges.map(|(_, r)| envs.told(|p, h| of(r, p, h))).collect();
        }
        envs.unread = envs.told(|_, _| None);
        if !limits.is_empty() {
            let any = Extras::any();
            let mut every = envs.none();
            for at in limits {
                every = every.or(&envs.met(*at, &any).may);
            }
            // What was kept is for all of them, and so it stays, but for what
            // was not looked at: a limit is met there.
            envs.every = every;
            if !all_read || envs.tests.len() < envs.conditions.tests.len() {
                envs.met.clear();
            }
        }
        envs.unread = envs.told(|_, h| h?.fails.then_some(false));
        envs
    }

    pub(crate) fn has_extra(&self, name: &str) -> bool {
        self.conditions.has_extra(name)
    }

    /// Keep nothing of the conditions that were looked at: the extras have other
    /// numbers in the next search.
    pub(crate) fn forget(&mut self) {
        self.met.clear();
    }

    /// Whether the condition `at` is that of something without any.
    pub(crate) fn is_always(&self, at: usize) -> bool {
        matches!(&self.conditions.all[at], Condition::All(all) if all.is_empty())
    }

    /// Whether the condition `at` names an extra.
    pub(crate) fn names_extra(&self, at: usize) -> bool {
        self.conditions.sizes[at].1
    }

    /// The extras that the condition `at` names with `==`.
    pub(crate) fn extras_of(&self, at: usize) -> &[String] {
        self.conditions.extras_of(at)
    }

    /// The size of a set.
    pub(crate) fn words(&self) -> usize {
        self.len().div_ceil(64)
    }

    fn len(&self) -> usize {
        self.pythons.len().max(1) * self.hosts.len().max(1)
    }

    /// In which worlds one of the environments `at` is.
    pub(crate) fn told_in(&self, at: &Set) -> Told {
        let mut always = true;
        let mut some = false;
        for rule in 0..self.worlds.iter().map(|w| w.0 + 1).max().unwrap_or(0) {
            let of = self.worlds.iter().filter(|w| w.0 == rule);
            let mut has = of.map(|w| !w.1.and(at).is_empty());
            let first = has.next() == Some(true);
            // In both worlds of a rule, or in none.
            if has.any(|has| has != first) {
                some = true;
            }
            always &= first;
        }
        match (some, always) {
            (true, _) => Told::Perhaps,
            (_, true) => Told::Always,
            _ => Told::ByVersion,
        }
    }

    pub(crate) fn none(&self) -> Set {
        Set::of(vec![0; self.words()])
    }

    pub(crate) fn all(&self) -> Set {
        self.every.clone()
    }

    fn set(&self, has: impl Fn(Option<&Python>, Option<&Host>) -> bool) -> Set {
        self.set_by(|p, h| has(self.pythons.get(p), self.hosts.get(h)))
    }

    /// The same by the places in the two lists.
    fn set_by(&self, has: impl Fn(usize, usize) -> bool) -> Set {
        step(self.len());
        let mut words = vec![0u64; self.words()];
        let mut at = 0;
        for p in 0..self.pythons.len().max(1) {
            for h in 0..self.hosts.len().max(1) {
                if has(p, h) {
                    words[at / 64] |= 1 << (at % 64);
                }
                at += 1;
            }
        }
        Set::of(words)
    }

    /// The steps that [`Self::met`] takes: none for what is known.
    pub(crate) fn cost(&self, at: usize, extras: &Extras<'_>) -> usize {
        match self.met.contains_key(&self.key(at, extras)) {
            true => 0,
            false => 1 + self.conditions.sizes[at].0 * self.words() / 8,
        }
    }

    fn key(&self, at: usize, extras: &Extras<'_>) -> (usize, usize) {
        let of_extra = self.conditions.sizes[at].1;
        (at, if of_extra { extras.id } else { usize::MAX })
    }

    /// The environments that meet the condition `at` with these extras.
    pub(crate) fn met(&mut self, at: usize, extras: &Extras<'_>) -> Rc<Met> {
        let key = self.key(at, extras);
        if let Some(met) = self.met.get(&key) {
            return met.clone();
        }
        let met = match extras.one && self.names_extra(at) {
            true => self.eval_alone(at, extras),
            false => self.eval(&self.conditions.all[at], extras),
        };
        let met = Rc::new(met);
        self.met.insert(key, met.clone());
        met
    }

    /// The environments that meet the condition `at` with one extra, whichever.
    fn eval_alone(&self, at: usize, extras: &Extras<'_>) -> Met {
        let names = self.conditions.extras_of(at);
        let condition = &self.conditions.all[at];
        if names.len() > MAX_ALONE {
            return self.eval(condition, extras);
        }
        let mut all = Met {
            may: self.none(),
            sure: self.none(),
        };
        // And one that it does not name.
        for on in names.iter().map(|n| vec![n.as_str()]).chain([Vec::new()]) {
            let alone = Extras {
                on,
                rest: Some(false),
                either: false,
                one: false,
                ..extras.clone()
            };
            let met = self.eval(condition, &alone);
            all.may = all.may.or(&met.may);
            all.sure = all.sure.or(&met.sure);
        }
        all
    }

    /// The environments for which `has` says so, or does not know.
    fn told(&self, has: impl Fn(Option<&Python>, Option<&Host>) -> Option<bool>) -> Met {
        Met {
            may: self.set(|p, h| has(p, h) != Some(false)),
            sure: self.set(|p, h| has(p, h) == Some(true)),
        }
    }

    fn eval(&self, c: &Condition, extras: &Extras<'_>) -> Met {
        step(1);
        let fold = |of: &[Condition], start: Set, f: fn(&Set, &Set) -> Set| {
            let mut all = Met {
                may: start.clone(),
                sure: start,
            };
            for c in of {
                let one = self.eval(c, extras);
                all.may = f(&all.may, &one.may);
                all.sure = f(&all.sure, &one.sure);
            }
            all
        };
        let when = |has: Option<bool>| Met {
            may: if has == Some(false) {
                self.none()
            } else {
                self.all()
            },
            sure: if has == Some(true) {
                self.all()
            } else {
                self.none()
            },
        };
        let known = |of: &[Met], at: usize| of.get(at).unwrap_or(&self.unread).clone();
        match c {
            Condition::All(of) => fold(of, self.all(), Set::and),
            Condition::Any(of) => fold(of, self.none(), Set::or),
            Condition::Python(at) => known(&self.ranges, *at),
            Condition::Implementation(at) => known(&self.implementations, *at),
            Condition::Place(at) => known(&self.tests, *at),
            Condition::Extra(..) if extras.either => when(Some(true)),
            Condition::Extra(on, name) => when(extras.has(name).map(|has| has == *on)),
            Condition::Other => when(None),
            Condition::Unread => self.unread.clone(),
        }
    }
}

fn names_extra(c: &Condition) -> bool {
    match c {
        Condition::All(of) | Condition::Any(of) => of.iter().any(names_extra),
        Condition::Extra(..) => true,
        _ => false,
    }
}

/// The extras that it names with `==`.
fn extras_in<'c>(c: &'c Condition, all: &mut BTreeSet<&'c str>) {
    match c {
        Condition::All(of) | Condition::Any(of) => of.iter().for_each(|c| extras_in(c, all)),
        Condition::Extra(true, name) => {
            all.insert(name);
        }
        _ => {}
    }
}

/// How many parts it has.
fn size(c: &Condition) -> usize {
    match c {
        Condition::All(of) | Condition::Any(of) => 1 + of.iter().map(size).sum::<usize>(),
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: fn() -> Extras<'static> = || Extras {
        id: 0,
        on: Vec::new(),
        off: Rc::default(),
        rest: None,
        either: false,
        one: false,
    };

    /// Whether some environment may meet all of `markers`, and some does.
    fn together(requires: &str, markers: &[&str], extras: &Extras<'_>) -> (bool, bool) {
        let mut conditions = Conditions::new(false);
        let at: Vec<usize> = markers
            .iter()
            .map(|m| conditions.add(Some(m), None))
            .collect();
        let mut envs = Envs::new(Some(requires), &[], conditions);
        let (mut may, mut sure) = (envs.all(), envs.all());
        for at in at {
            let met = envs.met(at, extras);
            (may, sure) = (may.and(&met.may), sure.and(&met.sure));
        }
        (!may.is_empty(), !sure.is_empty())
    }

    #[test]
    fn markers_are_read_together() {
        for (requires, markers, want) in [
            (
                ">=3.11",
                &["python_version < '3.12'", "python_version >= '3.12'"][..],
                (false, false),
            ),
            (
                ">=3.11",
                &["python_full_version < '3.12'", "python_version == '3.11'"],
                (true, true),
            ),
            // No version of Python is between the two.
            (
                ">=3.9,!=3.10.*",
                &["python_version >= '3.10'", "python_version < '3.11'"],
                (false, false),
            ),
            (
                ">=3.9",
                &[
                    "python_full_version > '3.10.4'",
                    "python_full_version < '3.10.6'",
                ],
                (true, true),
            ),
            (
                ">=3.9",
                &["sys_platform == 'linux'", "sys_platform == 'win32'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["sys_platform == 'linux'", "os_name == 'nt'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["platform_system == 'Darwin'", "sys_platform != 'win32'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_machine == 'arm64'", "sys_platform == 'linux'"],
                (false, false),
            ),
            (
                ">=3.9",
                &[
                    "platform_machine in 'x86_64 AMD64'",
                    "sys_platform == 'win32'",
                ],
                (true, true),
            ),
            (
                ">=3.9",
                &[
                    "platform_machine not in 'x86_64 AMD64'",
                    "platform_machine == 'AMD64'",
                ],
                (false, false),
            ),
            (
                ">=3.9",
                &["'linux' in sys_platform", "sys_platform == 'darwin'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["'lin' in sys_platform", "sys_platform == 'linux'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["'linux' not in sys_platform", "sys_platform == 'darwin'"],
                (true, true),
            ),
            (
                ">=3.9",
                &[
                    "platform_python_implementation == 'PyPy'",
                    "implementation_name == 'cpython'",
                ],
                (false, false),
            ),
            (
                ">=3.9",
                &[
                    "platform_python_implementation != 'PyPy'",
                    "implementation_name != 'PyPy'",
                ],
                (true, true),
            ),
            // One of three is enough.
            (
                ">=3.9",
                &[
                    "sys_platform == 'win32' or os_name == 'nt' or python_version < '3.10'",
                    "sys_platform == 'linux'",
                ],
                (true, true),
            ),
            // Not known: it may be so.
            // One value or another meets it, and not every two at once.
            (">=3.9", &["platform_release >= '6'"], (true, true)),
            (
                ">=3.9",
                &["platform_release >= '6'", "platform_release < '6'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["platform_release >= '6'", "platform_release > '6'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_release >= '6'", "platform_release <= '6'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_release == '6'", "platform_release != '7'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_release >= '6'", "platform_version < '6'"],
                (true, true),
            ),
            (
                ">=3.9",
                &[
                    "'azure' in platform_release",
                    "'azure' not in platform_release",
                ],
                (false, false),
            ),
            (
                ">=3.9",
                &["'azure' in platform_release", "'aws' in platform_release"],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_release in '5 6'", "platform_release not in '5 6'"],
                (false, false),
            ),
            (">=3.9", &["platform_release ~= '6'"], (true, false)),
            // CPython has the version of Python, and others have their own.
            (
                ">=3.9",
                &[
                    "implementation_version >= '3.12'",
                    "python_version < '3.12'",
                ],
                (true, false),
            ),
            (
                ">=3.9",
                &[
                    "implementation_version >= '3.12'",
                    "python_version < '3.12'",
                    "implementation_name == 'cpython'",
                ],
                (false, false),
            ),
            (">=3.9", &["implementation_version >= '3.12'"], (true, true)),
            (
                ">=3.9",
                &["sys_platform < 'linux'", "sys_platform == 'linux'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["sys_platform >= 'linux'", "sys_platform == 'linux'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["sys_platform > 'linux'", "sys_platform == 'linux'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["sys_platform <= 'linux'", "sys_platform == 'linux'"],
                (true, true),
            ),
            // Between two texts there is another one.
            (
                ">=3.9",
                &["platform_release > '6'", "platform_release < '7'"],
                (true, true),
            ),
            // Platforms by the order of their names.
            (
                ">=3.9",
                &["sys_platform >= 'linux'", "sys_platform == 'darwin'"],
                (false, false),
            ),
            (
                ">=3.9",
                &["sys_platform < 'linux'", "sys_platform == 'darwin'"],
                (true, true),
            ),
            (">=3.9", &["sys_platform == 'plan9'"], (true, false)),
            // A platform without a name here is none of those that have one.
            (
                ">=3.9",
                &[
                    "sys_platform != 'linux' and sys_platform != 'darwin' and sys_platform != 'win32'",
                    "sys_platform != 'cygwin' and sys_platform != 'emscripten'",
                    "sys_platform != 'android' and sys_platform != 'ios'",
                ],
                (true, true),
            ),
            (
                ">=3.9",
                &["platform_python_implementation != 'Jython'"],
                (true, true),
            ),
            (
                ">=3.9",
                &["sys_platform == 'plan9'", "os_name == 'nt'"],
                (false, false),
            ),
            (">=3.9", &["what is this"], (true, false)),
            (">=3.9", &["extra == 'x'"], (true, false)),
            (">=3.9", &["<empty>"], (false, false)),
            ("what", &["python_version < '2.7'"], (true, true)),
        ] {
            assert_eq!(
                together(requires, markers, &NONE()),
                want,
                "{requires} {markers:?}"
            );
        }
    }

    /// Whether an environment that meets all of `markers` is there with each
    /// version of the tool.
    fn told(poetry: bool, markers: &[&str]) -> &'static str {
        let mut conditions = Conditions::new(poetry);
        let at: Vec<usize> = markers
            .iter()
            .map(|m| conditions.add(Some(m), None))
            .collect();
        let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
        let mut met = envs.all();
        for at in at {
            met = met.and(&envs.met(at, &NONE()).may);
        }
        match envs.told_in(&met) {
            _ if met.is_empty() => "never",
            Told::Always => "always",
            Told::ByVersion => "by version",
            Told::Perhaps => "perhaps",
        }
    }

    /// As uv 0.11.21, 0.12.15 and 0.12.16 install it with releases of Linux,
    /// macOS and Windows, and Poetry 1.8 to 2.5.
    #[test]
    fn each_version_of_uv_compares_in_its_own_way() {
        const LINUX: &str = "sys_platform == 'linux'";
        const MAC: &str = "sys_platform == 'darwin'";
        const WINDOWS: &str = "sys_platform == 'win32'";
        for (markers, uv, poetry) in [
            // By the text '20' is before '9'; as versions 9 to 19 are between.
            (
                &["platform_release >= '9' and platform_release < '20'"][..],
                "by version",
                "always",
            ),
            (
                &["'9' <= platform_release", "'20' > platform_release"],
                "by version",
                "always",
            ),
            (
                &["platform_release >= '9'", "platform_release < '20'", MAC],
                "by version",
                "always",
            ),
            (
                &["platform_release >= '9'", "platform_release < '20'", LINUX],
                "never",
                "always",
            ),
            (
                &[
                    "platform_release >= '9'",
                    "platform_release < '20'",
                    WINDOWS,
                ],
                "never",
                "always",
            ),
            // The other way round.
            (
                &["platform_release > '20'", "platform_release < '9'", MAC],
                "by version",
                "never",
            ),
            (
                &["platform_release > '20'", "platform_release < '9'"],
                "always",
                "never",
            ),
            (
                &["platform_release >= '9'", "platform_release < '9'"],
                "never",
                "never",
            ),
            (
                &["platform_release <= '9'", "platform_release >= '9'", MAC],
                "always",
                "always",
            ),
            (
                &["platform_release > '9'", "platform_release <= '9'", MAC],
                "never",
                "never",
            ),
            // `20` is `20.0.0` for a version alone.
            (
                &[
                    "platform_release == '20'",
                    "platform_release == '20.0.0'",
                    MAC,
                ],
                "by version",
                "always",
            ),
            (
                &[
                    "platform_release == '20'",
                    "platform_release != '20.0.0'",
                    MAC,
                ],
                "by version",
                "never",
            ),
            (
                &[
                    "platform_release == '23.*'",
                    "platform_release > '23.1'",
                    MAC,
                ],
                "by version",
                "always",
            ),
            (
                &[
                    "platform_release != '23.*'",
                    "platform_release == '23.5'",
                    MAC,
                ],
                "by version",
                "never",
            ),
            // What is no version is a text for uv. Poetry reads no such lockfile.
            (
                &["platform_release < 'abc'", "platform_release > '9'", MAC],
                "always",
                "",
            ),
            (
                &[
                    "platform_release >= '9.0-generic'",
                    "platform_release < '20.0-generic'",
                    MAC,
                ],
                "never",
                "",
            ),
            (&["platform_release > 'abc'", LINUX], "always", ""),
            (&["platform_release > 'abc'", MAC], "by version", ""),
            // Without what stands after the release.
            (
                &[
                    "platform_release >= '9.0-1'",
                    "platform_release < '20.0-1'",
                    MAC,
                ],
                "by version",
                "always",
            ),
            // `in` looks for a text.
            (
                &[
                    "platform_release in '9.8.0 20.0.0'",
                    "platform_release == '21'",
                ],
                "never",
                "never",
            ),
            (
                &[
                    "platform_release not in '9.8.0 20.0.0'",
                    "platform_release == '9.8.0'",
                ],
                "never",
                "never",
            ),
            (
                &[
                    "'20.0.0' in platform_release",
                    "platform_release == '20'",
                    MAC,
                ],
                "by version",
                "always",
            ),
            // The version of a platform is never one.
            (
                &["platform_version >= '9' and platform_version < '20'", MAC],
                "never",
                "never",
            ),
            (
                &["platform_version >= '20' and platform_version < '9'", MAC],
                "always",
                "never",
            ),
            // Names had an order in uv before 0.11.22, and have none in Poetry.
            (&["sys_platform > 'darwin'"], "by version", "never"),
            (&["sys_platform >= 'darwin'"], "always", "never"),
            (&["sys_platform >= 'darwin'", LINUX], "by version", "never"),
            (&["sys_platform <= 'linux'", LINUX], "always", "never"),
            (&["'linux' > sys_platform", MAC], "by version", "never"),
            (&["os_name < 'posix'"], "by version", "never"),
            (&["platform_machine <= 'arm64'", MAC], "always", "never"),
            (&["platform_system < 'Linux'"], "by version", "never"),
            (&["implementation_name > 'cpython'"], "by version", "never"),
            (&[LINUX, MAC], "never", "never"),
            // Before all others there is a text, and a version.
            (&["platform_release < '!'", LINUX], "always", ""),
            (&["platform_release < '2'", MAC], "always", "always"),
            // An implementation that is known, and that no place has.
            (
                &["platform_python_implementation == 'Jython'"],
                "never",
                "never",
            ),
            (&["os_name == 'java'"], "never", "never"),
            (
                &["platform_python_implementation == 'Stackless'"],
                "always",
                "always",
            ),
        ] {
            assert_eq!(told(false, markers), uv, "uv: {markers:?}");
            if !poetry.is_empty() {
                assert_eq!(told(true, markers), poetry, "Poetry: {markers:?}");
            }
        }
    }

    /// With very many releases it is not known which are met together, and that
    /// is said. The bounds of a real project are told apart.
    #[test]
    fn many_releases_are_told_apart_or_not_certain() {
        let with = |n: usize, more: &[&str]| {
            let mut all: Vec<String> = (0..n)
                .map(|i| format!("sys_platform == 'win32' or platform_release != '7.{i}'"))
                .collect();
            all.extend(more.iter().map(|m| m.to_string()));
            all
        };
        for poetry in [false, true] {
            for n in [
                0,
                15,
                16,
                17,
                40,
                MAX_KERNELS - 2,
                MAX_KERNELS - 1,
                200,
                MAX_PLACES + 1,
            ] {
                let told = |more: &[&str]| {
                    let all = with(n, more);
                    told(poetry, &all.iter().map(String::as_str).collect::<Vec<_>>())
                };
                let known = n + 2 <= MAX_KERNELS;
                let mac = "sys_platform == 'darwin' and";
                let pubsub = format!("{mac} platform_release >= '9.0' and platform_release < '18'");
                let want = match (known, poetry) {
                    (true, true) => "always",
                    (true, false) => "by version",
                    (false, _) => "perhaps",
                };
                assert_eq!(told(&[&pubsub]), want, "{n}");
                let both = told(&["platform_release < '7'", "platform_release > '7'"]);
                assert_eq!(both, if known { "never" } else { "perhaps" }, "{n}");
                if known || n == 0 {
                    assert_eq!(told(&[]), "always", "{n}");
                }
            }
        }
        // The same for texts that a release has in it.
        let has = |c: char| format!("'{c}' in platform_release");
        for (all, want) in [("abc", "never"), ("abcd", "perhaps")] {
            let mut all: Vec<String> = all.chars().map(has).collect();
            all.push("'a' not in platform_release".into());
            let all: Vec<&str> = all.iter().map(String::as_str).collect();
            assert_eq!(told(false, &all), want);
        }
        // And for a release beside very many versions of Python and platforms.
        for (n, want) in [(1, "always"), (MAX_PYTHONS - 2, "perhaps")] {
            let any = |of: String| format!("{of} or platform_release > '9'");
            let mut all: Vec<String> = (0..n)
                .map(|i| any(format!("python_full_version != '3.12.{i}'")))
                .collect();
            for (.., machines) in PLATFORMS {
                let machines = machines.iter().flatten();
                all.extend(machines.map(|m| any(format!("platform_machine != '{m}'"))));
            }
            for (sys, ..) in PLATFORMS.iter().filter(|_| n > 1) {
                let sys = sys.unwrap_or("?");
                all.push(any(format!("sys_platform != '{sys}'")));
            }
            for (name, _) in IMPLEMENTATIONS.iter().flatten() {
                all.push(any(format!("platform_python_implementation != '{name}'")));
            }
            all.push("platform_release > '9'".into());
            let all: Vec<&str> = all.iter().map(String::as_str).collect();
            assert_eq!(told(false, &all), want, "{n}");
        }
    }

    /// What is compared of a release: the version that it starts with, without the
    /// spaces around it; `.*` stands for all that follow after `==` and `!=` alone.
    #[test]
    fn a_release_in_a_marker_is_read_as_a_version() {
        for (text, want) in [
            ("6.5.0-13-generic", "6.5.0"),
            ("6.5.0+deb13", "6.5.0"),
            ("23.1.", "23.1"),
            ("6.5.x", "6.5"),
            ("20", "20"),
            ("generic", ""),
        ] {
            assert_eq!(plain_version(text), want, "{text}");
        }
        let admits = |test: Test, text: &str, rule: Rule, release: &str| {
            let release = Version::parse(Ecosystem::Pypi, release).unwrap();
            releases_of(test, text, rule).map(|r| r.admits(&release))
        };
        for (test, text, release, uv, poetry) in [
            (Test::AtLeast, " 20 ", "21", Some(true), Some(true)),
            (Test::Is, "23.*", "23.5", Some(true), Some(true)),
            (Test::IsNot, "23.*", "23.5", Some(false), Some(false)),
            // Of an order uv takes it for a text, and Poetry leaves it out.
            (Test::AtLeast, "23.*", "23.5", None, Some(true)),
            (Test::AtMost, "23.*", "23.5", None, Some(false)),
            (Test::AtLeast, "6.5.0-13-generic", "6.6", None, Some(true)),
        ] {
            let [uv_has, poetry_has] = [Rule::Releases, Rule::Poetry]
                .map(|rule| admits(test, text, rule, release).map(|r| r == Some(true)));
            assert_eq!((uv_has, poetry_has), (uv, poetry), "{test:?} {text}");
        }
        // There is a release past one with spaces around it.
        assert_eq!(told(true, &["platform_release > ' 20.5 '"]), "always");
    }

    /// Each bound on what is told apart holds, and one more is not left out in
    /// silence: nothing is known then.
    #[test]
    fn the_bounds_on_environments_hold() {
        let tests = |n: usize| -> Vec<(Key, Test, String)> {
            let of = |key| (0..n).map(move |i| (key, Test::Is, format!("{i}.5")));
            of(Key::Release).chain(of(Key::Version)).collect()
        };
        for rule in [Rule::Poetry, Rule::Names] {
            let all = kernels_of(&tests(9), usize::MAX, rule, false).len();
            assert_eq!(kernels_of(&tests(9), all, rule, false).len(), all);
            assert_eq!(kernels_of(&tests(9), all - 1, rule, false).len(), 0);
        }
        let conditions = |pythons: usize, machines: usize, releases: usize| {
            let mut all = Conditions::new(false);
            for i in 0..pythons {
                all.add(
                    Some(&format!("python_full_version != '3.12.{}'", i * 2)),
                    None,
                );
            }
            for m in PLATFORMS.iter().flat_map(|p| p.3).flatten().take(machines) {
                all.add(Some(&format!("platform_machine != '{m}'")), None);
            }
            for i in 0..releases {
                all.add(Some(&format!("platform_release >= '{i}.5'")), None);
            }
            all
        };
        let hosts = |most: usize| hosts_of(&conditions(0, 5, 5), Rule::Names, most, true).len();
        let all = hosts(usize::MAX);
        assert_eq!((hosts(all * 2), hosts(all - 1)), (all, 0));
        // All rules of uv together, and without the releases.
        let size = |pythons: usize, machines: usize, releases: usize| {
            Envs::new(Some(">=3.11"), &[], conditions(pythons, machines, releases)).len()
        };
        let (mut most, mut cut) = (0, false);
        for releases in (4..=60).step_by(4) {
            let size = size(24, 9, releases);
            assert!(size <= MAX_ALL_ENVS, "{releases}: {size}");
            cut |= size < most;
            most = most.max(size);
        }
        assert!(cut && most > MAX_ALL_ENVS / 2, "{most}");
        let mut sizes: Vec<usize> = Vec::new();
        for pythons in (8..=120).step_by(16) {
            let size = size(pythons, 20, 63);
            assert!(size <= MAX_ENVS, "{pythons}: {size}");
            sizes.push(size);
        }
        assert!(sizes.iter().any(|s| *s > MAX_ENVS / 2), "{sizes:?}");
    }

    /// Past each limit on the comparisons that are told apart, markers that no
    /// platform meets together are not taken for certain, and neither is what
    /// rests on one of them. What has no marker stays certain.
    #[test]
    fn past_a_limit_nothing_that_rests_on_a_marker_is_certain() {
        let machines = |n: usize| (0..n).map(|i| format!("platform_machine != 'm{i}'"));
        let pythons = |n: usize| (0..n).map(|i| format!("python_full_version != '3.12.{i}'"));
        let check = |many: Vec<String>, two: [&str; 2], known: bool, one: &str| {
            for poetry in [false, true] {
                let with = |more: &[&str]| {
                    let mut conditions = Conditions::new(poetry);
                    for m in &many {
                        conditions.add(Some(m), None);
                    }
                    let at = more.iter().map(|m| conditions.add(Some(m), None));
                    let at: Vec<usize> = at.collect();
                    let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
                    let mut met = envs.all();
                    for at in at {
                        met = met.and(&envs.met(at, &NONE()).may);
                    }
                    (!met.is_empty()).then(|| envs.told_in(&met))
                };
                let n = many.len();
                assert_eq!(with(&[]), Some(Told::Always), "{n}");
                let want = if known { None } else { Some(Told::Perhaps) };
                assert_eq!(with(&two), want, "{n} {two:?}");
                let want = if known { Told::Always } else { Told::Perhaps };
                assert_eq!(with(&two[..1]), Some(want), "{n} {two:?}");
                // What the other limit counts is told apart as before.
                assert_eq!(with(&[one]), Some(Told::Always), "{n} {one}");
            }
        };
        let places = ["sys_platform == 'linux'", "sys_platform == 'win32'"];
        let versions = ["python_version < '3.12'", "python_version >= '3.12'"];
        // The two themselves are among them.
        check(
            machines(MAX_PLACES - 2).collect(),
            places,
            true,
            versions[0],
        );
        check(machines(MAX_PLACES).collect(), places, false, versions[0]);
        check(
            pythons(MAX_PYTHONS - 2).collect(),
            versions,
            true,
            places[0],
        );
        check(pythons(MAX_PYTHONS).collect(), versions, false, places[0]);
        // The version of the implementation is one of Python.
        for (n, want) in [
            (MAX_PYTHONS - 1, Told::Always),
            (MAX_PYTHONS, Told::Perhaps),
        ] {
            let mut conditions = Conditions::new(false);
            for m in pythons(n) {
                conditions.add(Some(&m), None);
            }
            let at = conditions.add(Some("implementation_version >= '3.12'"), None);
            let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
            let met = envs.met(at, &NONE()).may.clone();
            assert_eq!(envs.told_in(&met), want, "{n}");
        }
        // Exactly at the border, and one past it.
        let both = |many: Vec<String>, two: [&str; 2]| {
            let all = many.iter().map(String::as_str).chain(two);
            let mut conditions = Conditions::new(false);
            let at: Vec<usize> = all.map(|m| conditions.add(Some(m), None)).collect();
            let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
            let [a, b] = [at.len() - 2, at.len() - 1].map(|i| envs.met(at[i], &NONE()));
            let met = a.may.and(&b.may);
            (!met.is_empty()).then(|| envs.told_in(&met))
        };
        for (past, want) in [(0, None), (1, Some(Told::Perhaps))] {
            let few = machines(MAX_PLACES - 2 + past).collect();
            assert_eq!(both(few, places), want, "{past}");
            let few = pythons(MAX_PYTHONS - 2 + past).collect();
            assert_eq!(both(few, versions), want, "{past}");
        }
        // The versions of Python that the markers name: a range can have many.
        // Without those of the last marker none would meet it.
        let last = "python_full_version > '3.12.9000' and python_full_version < '3.12.9002'";
        for (first, want) in [
            ("!=3.12.1,!=3.12.2", Told::Always),
            ("!=3.12.0", Told::Perhaps),
        ] {
            let mut conditions = Conditions::new(true);
            let more = if want == Told::Always { 169 } else { 170 };
            let not: String = (1..=more)
                .map(|i| format!(",!=3.12.{}", i * 4 + 1))
                .collect();
            conditions.add(None, Some(&format!("{first}{not}")));
            let named = conditions.pythons.len();
            assert_eq!(named < MAX_NAMED, want == Told::Always, "{named}");
            assert!(named.abs_diff(MAX_NAMED) < 2, "{named}");
            let at = conditions.add(Some(last), None);
            let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
            let met = envs.met(at, &NONE()).may.clone();
            assert!(!met.is_empty(), "{named}");
            assert_eq!(envs.told_in(&met), want, "{named}");
        }
    }

    /// One of two limits of a lockfile that was not looked at may be the one that
    /// is met, and what has it as its marker is not certain.
    #[test]
    fn what_has_the_marker_of_a_limit_is_not_certain_past_the_border() {
        let long =
            |n: usize| format!("sys_platform == 'linux'{}", " ".repeat(n)) + "or os_name == 'x'";
        let fits = MAX_MARKER - long(0).len();
        for (marker, many, want) in [
            (long(fits), 0, Told::Always),
            (long(fits + 1), 0, Told::Perhaps),
            (long(0), MAX_PLACES - 3, Told::Always),
            (long(0), MAX_PLACES - 2, Told::Perhaps),
        ] {
            let mut conditions = Conditions::new(false);
            let one = conditions.add(Some(&marker), None);
            let two = conditions.add(Some("sys_platform == 'win32'"), None);
            for i in 0..many {
                conditions.add(Some(&format!("platform_machine != 'm{i}'")), None);
            }
            let mut envs = Envs::new(Some(">=3.11"), &[one, two], conditions);
            let met = envs.all().and(&envs.met(one, &NONE()).may);
            assert_eq!(envs.told_in(&met), want, "{} {many}", marker.len());
            assert_eq!(envs.told_in(&envs.all()), Told::Always);
        }
    }

    /// A marker that is too long or too deep to be read is met or not: what it
    /// is on may be there, and is not certain.
    #[test]
    fn a_marker_that_is_not_read_is_not_certain() {
        const LINUX: &str = "sys_platform == 'linux'";
        let long = |n: usize| format!("{LINUX}{}", " ".repeat(n)) + "or python_version < '3'";
        let fits = MAX_MARKER - long(0).len();
        let deep = |n: usize| format!("{}{LINUX}{}", "(".repeat(n), ")".repeat(n));
        for (marker, want) in [
            (long(fits), "always"),
            (long(fits + 1), "perhaps"),
            (deep(8), "always"),
            (deep(40), "perhaps"),
        ] {
            for poetry in [false, true] {
                let of = told(poetry, &[&marker]);
                assert_eq!(of, want, "{}", marker.len());
                // On Windows it is not met where it is read.
                let both = told(poetry, &[&marker, "sys_platform == 'win32'"]);
                let none = if want == "always" { "never" } else { want };
                assert_eq!(both, none, "{}", marker.len());
            }
        }
        // As a limit of the lockfile it leaves the rest as it is.
        for n in [fits, fits + 1] {
            let mut conditions = Conditions::new(false);
            let limit = conditions.add(Some(&long(n)), None);
            let on = conditions.add(Some(LINUX), None);
            let win = conditions.add(Some("sys_platform == 'win32'"), None);
            let mut envs = Envs::new(Some(">=3.11"), &[limit], conditions);
            let met = |envs: &mut Envs, at: usize| {
                let met = envs.all().and(&envs.met(at, &NONE()).may);
                match envs.told_in(&met) {
                    _ if met.is_empty() => "never",
                    Told::Always => "always",
                    _ => "perhaps",
                }
            };
            assert_eq!(met(&mut envs, 0), "always");
            assert_eq!(met(&mut envs, on), "always");
            let there = if n == fits { "never" } else { "always" };
            assert_eq!(met(&mut envs, win), there);
        }
    }

    #[test]
    fn an_extra_is_there_or_not() {
        let off = Rc::new(HashSet::from(["a".to_string(), "b".to_string()]));
        let of = |on: Vec<&'static str>, rest| Extras {
            id: 1,
            on,
            off: off.clone(),
            rest,
            either: false,
            one: false,
        };
        let both = "extra == 'a' and extra == 'b'";
        for (marker, extras, want) in [
            ("extra == 'a'", of(vec![], None), (false, false)),
            ("extra != 'a'", of(vec![], None), (true, true)),
            ("extra == 'a'", of(vec!["a"], None), (true, true)),
            (both, of(vec!["a"], None), (false, false)),
            (both, of(vec!["a", "b"], None), (true, true)),
            ("extra == 'c'", of(vec!["a"], None), (true, false)),
            ("extra == 'c'", of(vec!["a"], Some(false)), (false, false)),
            ("extra == 'c'", of(vec!["a"], Some(true)), (true, true)),
        ] {
            assert_eq!(
                together(">=3.9", &[marker], &extras),
                want,
                "{marker} {extras:?}"
            );
        }
        // What was found with one extra is not taken for another one.
        let mut conditions = Conditions::new(false);
        let at = conditions.add(Some("extra == 'a'"), None);
        assert!(conditions.has_extra("a") && !conditions.has_extra("b"));
        let mut envs = Envs::new(None, &[], conditions);
        assert!(!envs.met(at, &of(vec!["a"], None)).may.is_empty());
        let other = Extras {
            id: 2,
            ..of(vec!["b"], None)
        };
        assert!(envs.met(at, &other).may.is_empty());
    }

    #[test]
    fn a_range_of_poetry_and_the_limits_of_a_lockfile_count() {
        let mut conditions = Conditions::new(false);
        let at = conditions.add(Some("sys_platform == 'linux'"), Some("<3.12"));
        let same = conditions.add(Some(" sys_platform == 'linux'"), Some("<3.12"));
        let new = conditions.add(Some("python_version >= '3.12'"), None);
        let win = conditions.add(Some("sys_platform == 'win32'"), None);
        let mac = conditions.add(Some("sys_platform == 'darwin'"), None);
        assert_eq!((at, conditions.add(None, None)), (same, 0));
        let mut envs = Envs::new(Some(">=3.11"), &[at, win], conditions);
        let mut met = |at: usize| envs.met(at, &NONE()).may.clone();
        let (linux, new, win, mac) = (met(at), met(new), met(win), met(mac));
        assert!(linux.and(&new).is_empty());
        let all = envs.all();
        assert!(!all.and(&win).and(&new).is_empty());
        assert!(!all.and(&linux).is_empty() && all.and(&mac).is_empty());
        assert_eq!(all.without(&linux).or(&linux), all);
    }

    /// Very many releases, versions and platforms beside each other take few
    /// steps too.
    #[test]
    fn many_releases_and_versions_take_few_steps() {
        for n in [20, 60, 100, 3000] {
            let steps = crate::work::steps_of(|| {
                let mut conditions = Conditions::new(false);
                for i in 0..n {
                    for of in ["release", "version"] {
                        conditions.add(Some(&format!("platform_{of} < '{i}.1'")), None);
                        conditions.add(Some(&format!("'{i}x' in platform_{of}")), None);
                    }
                    conditions.add(Some(&format!("platform_machine > '{i}'")), None);
                    conditions.add(Some(&format!("python_full_version < '3.12.{i}'")), None);
                }
                Envs::new(Some(">=3.11"), &[], conditions);
            });
            assert!(steps < 3_000_000, "{n}: {steps}");
        }
    }

    /// A lockfile with very many markers is read in few steps, and what is not
    /// told apart may be there.
    #[test]
    fn too_many_markers_are_not_told_apart() {
        let steps = |n: usize| {
            crate::work::steps_of(|| {
                let mut conditions = Conditions::new(false);
                for i in 0..n {
                    conditions.add(Some(&format!("python_full_version < '3.12.{i}'")), None);
                    conditions.add(Some(&format!("platform_machine == 'm{i}'")), None);
                }
                let old = conditions.add(Some("python_version < '3.12'"), None);
                let new = conditions.add(Some("python_version >= '3.12'"), None);
                let mut envs = Envs::new(Some(">=3.11"), &[], conditions);
                let both = envs.met(old, &NONE()).may.and(&envs.met(new, &NONE()).may);
                assert_eq!(both.is_empty(), n < MAX_PYTHONS, "{n}");
            })
        };
        // Many releases beside each other are not told apart either.
        for n in [MAX_KERNELS, MAX_KERNELS + 1] {
            let mut conditions = Conditions::new(false);
            let of = |i: usize| format!("platform_release < '{i:02}'");
            let at: Vec<usize> = (1..n).map(|i| conditions.add(Some(&of(i)), None)).collect();
            let not = conditions.add(Some("platform_release >= '01'"), None);
            let mut envs = Envs::new(None, &[], conditions);
            let met = envs
                .met(not, &NONE())
                .may
                .and(&envs.met(at[0], &NONE()).may);
            assert_eq!(met.is_empty(), n == MAX_KERNELS, "{n}");
        }
        let few = steps(20);
        assert!(few < 60_000, "{few}");
        assert!(steps(40_000) < 60_000);
        let long = format!("python_version < '3.12{}'", " ".repeat(MAX_MARKER));
        assert_eq!(together(">=3.13", &[&long], &NONE()), (true, false));
    }
}
