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

use std::collections::{HashMap, HashSet};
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
const MAX_PLACES: usize = 64;
/// The same for those of the release, or of the version, of a platform.
const MAX_KERNELS: usize = 16;
/// Most texts that are looked for in one of them.
const MAX_PARTS: usize = 3;
/// Most environments that are told apart.
const MAX_ENVS: usize = 2048;

/// Some of the environments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Set(Box<[u64]>);

impl Set {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    pub(crate) fn and(&self, o: &Set) -> Set {
        Set(self.0.iter().zip(&o.0).map(|(a, b)| a & b).collect())
    }

    pub(crate) fn or(&self, o: &Set) -> Set {
        Set(self.0.iter().zip(&o.0).map(|(a, b)| a | b).collect())
    }

    pub(crate) fn without(&self, o: &Set) -> Set {
        Set(self.0.iter().zip(&o.0).map(|(a, b)| a & !b).collect())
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
            text => both.push(self.condition(read(text).unwrap_or(Marker::Other))),
        }
        let range = match key.1.as_str() {
            "" | "*" => None,
            text => parse_range(Ecosystem::Pypi, text),
        };
        both.extend(range.map(|r| self.condition(Marker::Python(true, r))));
        if self.pythons.len() < MAX_PYTHONS * 4 {
            self.pythons.extend(named(&key.0).chain(named(&key.1)));
        }
        let all = Condition::All(both);
        self.sizes.push((size(&all), names_extra(&all)));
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
}

impl Extras<'_> {
    /// Nothing is known of any extra.
    pub(crate) fn any() -> Self {
        Extras {
            id: usize::MAX,
            on: Vec::new(),
            off: Rc::default(),
            rest: None,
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
        Key::Os => matches!(text, "posix" | "nt" | "java"),
        Key::Machine => platforms.any(|p| p.3.contains(&Some(text))),
        Key::Implementation => {
            text == "Jython" || IMPLEMENTATIONS.iter().flatten().any(|i| i.0 == text)
        }
        Key::ImplementationName => IMPLEMENTATIONS.iter().flatten().any(|i| i.1 == text),
        Key::Release | Key::Version | Key::ImplementationVersion => false,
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

    fn meets(&self, key: Key, test: Test, text: &str) -> Option<bool> {
        let value = match key {
            Key::Sys => self.sys,
            Key::System => self.system,
            Key::Os => self.os,
            Key::Machine => self.machine,
            Key::Implementation => self.implementation.map(|i| i.0),
            Key::ImplementationName => self.implementation.map(|i| i.1),
            Key::Release | Key::Version | Key::ImplementationVersion => None,
        };
        Some(match (test, value) {
            (Test::Is, Some(v)) => v == text,
            (Test::IsNot, Some(v)) => v != text,
            (Test::In, Some(v)) => text.contains(v),
            (Test::NotIn, Some(v)) => !text.contains(v),
            (Test::Has, Some(v)) => v.contains(text),
            (Test::HasNot, Some(v)) => !v.contains(text),
            // By the order of the texts, as uv does it.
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

/// How each of some comparisons of one text that cannot be listed ends; `None`
/// where that is not known.
type Ends = Vec<Option<bool>>;

/// Each way in which `tests` of the release, or of the version, of a platform
/// can end together. Without any there is one.
fn ends_of(tests: &[&(Key, Test, String)], poetry: bool) -> Vec<Ends> {
    if tests.is_empty() || tests.len() > MAX_KERNELS {
        return vec![vec![None; tests.len()]];
    }
    step(tests.len() * tests.len());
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
    // Poetry compares releases as versions, and all other texts are texts.
    let as_version = |key: Key| poetry && key == Key::Release;
    let ranges: Vec<Option<Range>> = tests
        .iter()
        .map(|(key, test, text)| {
            let op = match test {
                Test::Is => "==",
                Test::IsNot => "!=",
                Test::Below => "<",
                Test::AtMost => "<=",
                Test::Above => ">",
                Test::AtLeast => ">=",
                _ => return None,
            };
            Version::parse(Ecosystem::Pypi, text).filter(|_| as_version(*key))?;
            parse_range(Ecosystem::Pypi, &format!("{op}{text}"))
        })
        .collect();
    // Before all of the texts, each of them, and right after it.
    let mut values: Vec<String> = vec![String::new(), "0".into()];
    for (key, _, text) in tests.iter().filter(|t| !is_part(t.1)) {
        let after = if as_version(*key) { ".0.0.1" } else { "\u{1}" };
        values.extend([text.clone(), format!("{text}{after}")]);
    }
    let mut out: Vec<Ends> = Vec::new();
    for value in &values {
        let version = Version::parse(Ecosystem::Pypi, value);
        for way in 0..ways {
            let end = |(i, (key, test, text)): (usize, &&(Key, Test, String))| {
                if is_part(*test) {
                    let has = matches!(test, Test::Has | Test::HasNot);
                    let at = parts.iter().position(|p| *p == (has, text.as_str()))?;
                    return known_parts.then_some((way >> at & 1 == 1) != not(*test));
                }
                if as_version(*key) {
                    return ranges[i].as_ref()?.admits(version.as_ref()?);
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
            // Poetry installs nothing where the release is no version.
            let unread = version.is_none() && tests.iter().any(|t| as_version(t.0));
            if !unread && !out.contains(&ends) {
                out.push(ends);
            }
        }
    }
    out
}

/// How `tests` end for each release and version of a platform.
fn kernels_of(tests: &[(Key, Test, String)], poetry: bool) -> Vec<Ends> {
    let of = |key: Key| -> Vec<usize> {
        let all = tests.iter().enumerate();
        all.filter(|(_, t)| t.0 == key).map(|(i, _)| i).collect()
    };
    let ends = |at: &[usize]| {
        let of: Vec<_> = at.iter().map(|i| &tests[*i]).collect();
        ends_of(&of, poetry)
    };
    let (releases, versions) = (of(Key::Release), of(Key::Version));
    if releases.is_empty() && versions.is_empty() {
        return Vec::new();
    }
    let (by_release, by_version) = (ends(&releases), ends(&versions));
    if (by_release.len() * by_version.len()).saturating_mul(tests.len()) > MAX_ENVS * MAX_PLACES {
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

/// The environments, and what is known of each condition.
#[derive(Debug)]
pub(crate) struct Envs {
    conditions: Conditions,
    /// One of each kind; empty when they are not told apart.
    pythons: Vec<Python>,
    places: Vec<Place>,
    /// How the comparisons of [`Conditions::tests`] with the release and the
    /// version of the platform end; the others have `None`.
    kernels: Vec<Ends>,
    /// All that the lockfile is for.
    every: Set,
    /// By comparison.
    ranges: Vec<Met>,
    tests: Vec<Met>,
    /// The ranges, for the version of the implementation.
    implementations: Vec<Met>,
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
        let (ranges, tests) = (&conditions.ranges, &conditions.tests);
        let mut pythons = Vec::new();
        if ranges.len() <= MAX_PYTHONS {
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
        let mut places = Vec::new();
        if tests.len() <= MAX_PLACES {
            let mut kinds = HashSet::new();
            for p in Place::all() {
                step(tests.len());
                let kind: Vec<_> = tests.iter().map(|(k, t, v)| p.meets(*k, *t, v)).collect();
                let kind = (kind, conditions.of_implementation && p.is_cpython());
                if kinds.insert(kind) {
                    places.push(p);
                }
            }
        }
        if pythons.len() * places.len() > MAX_ENVS {
            places.clear();
        }
        let mut kernels = match tests.len() <= MAX_PLACES {
            true => kernels_of(tests, conditions.poetry),
            false => Vec::new(),
        };
        if pythons.len().max(1) * places.len().max(1) * kernels.len() > MAX_ENVS {
            kernels.clear();
        }
        let mut envs = Envs {
            conditions,
            pythons,
            places,
            kernels,
            every: Set(Box::default()),
            ranges: Vec::new(),
            tests: Vec::new(),
            implementations: Vec::new(),
            met: HashMap::new(),
        };
        envs.every = envs.set(|_, _, _| true);
        // Without environments that are told apart nothing is known of them.
        let ranges = envs.conditions.ranges.iter();
        let ranges = ranges.filter(|_| !envs.pythons.is_empty());
        envs.ranges = ranges
            .map(|(full, r)| envs.told(|p, _, _| p?.meets(*full, r)))
            .collect();
        let tests = envs.conditions.tests.iter().enumerate();
        let told_apart = !envs.places.is_empty() || !envs.kernels.is_empty();
        let tests = tests.filter(|_| told_apart);
        envs.tests = tests
            .map(|(i, (key, test, text))| match key {
                Key::Release | Key::Version => envs.told(|_, _, k| *k?.get(i)?),
                _ => envs.told(|_, q, _| q?.meets(*key, *test, text)),
            })
            .collect();
        if envs.conditions.of_implementation {
            let ranges = envs.conditions.ranges.iter();
            let of = |r: &Range, p: Option<&Python>, q: Option<&Place>| {
                q.filter(|q| q.is_cpython()).and(p)?.meets(true, r)
            };
            envs.implementations = ranges
                .map(|(_, r)| envs.told(|p, q, _| of(r, p, q)))
                .collect();
        }
        if !limits.is_empty() {
            let any = Extras::any();
            let mut every = envs.none();
            for at in limits {
                every = every.or(&envs.met(*at, &any).may);
            }
            // What was kept is for all of them, and so it stays.
            envs.every = every;
        }
        envs
    }

    pub(crate) fn has_extra(&self, name: &str) -> bool {
        self.conditions.has_extra(name)
    }

    /// Whether the condition `at` names an extra.
    pub(crate) fn names_extra(&self, at: usize) -> bool {
        self.conditions.sizes[at].1
    }

    /// The size of a set.
    pub(crate) fn words(&self) -> usize {
        self.len().div_ceil(64)
    }

    fn len(&self) -> usize {
        self.pythons.len().max(1) * self.places.len().max(1) * self.kernels.len().max(1)
    }

    pub(crate) fn none(&self) -> Set {
        Set(vec![0; self.words()].into())
    }

    pub(crate) fn all(&self) -> Set {
        self.every.clone()
    }

    fn set(&self, has: impl Fn(Option<&Python>, Option<&Place>, Option<&Ends>) -> bool) -> Set {
        step(self.len());
        let mut words = vec![0u64; self.words()];
        let mut at = 0;
        for p in 0..self.pythons.len().max(1) {
            for q in 0..self.places.len().max(1) {
                for k in 0..self.kernels.len().max(1) {
                    if has(self.pythons.get(p), self.places.get(q), self.kernels.get(k)) {
                        words[at / 64] |= 1 << (at % 64);
                    }
                    at += 1;
                }
            }
        }
        Set(words.into())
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
        let met = Rc::new(self.eval(&self.conditions.all[at], extras));
        self.met.insert(key, met.clone());
        met
    }

    /// The environments for which `has` says so, or does not know.
    fn told(
        &self,
        has: impl Fn(Option<&Python>, Option<&Place>, Option<&Ends>) -> Option<bool>,
    ) -> Met {
        Met {
            may: self.set(|p, q, k| has(p, q, k) != Some(false)),
            sure: self.set(|p, q, k| has(p, q, k) == Some(true)),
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
        let known = |of: &[Met], at: usize| of.get(at).cloned().unwrap_or_else(|| when(None));
        match c {
            Condition::All(of) => fold(of, self.all(), Set::and),
            Condition::Any(of) => fold(of, self.none(), Set::or),
            Condition::Python(at) => known(&self.ranges, *at),
            Condition::Implementation(at) => known(&self.implementations, *at),
            Condition::Place(at) => known(&self.tests, *at),
            Condition::Extra(on, name) => when(extras.has(name).map(|has| has == *on)),
            Condition::Other => when(None),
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
            // By the text, '20' is before '6'.
            (
                ">=3.9",
                &["platform_release >= '6'", "platform_release < '20'"],
                (false, false),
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

    #[test]
    fn an_extra_is_there_or_not() {
        let off = Rc::new(HashSet::from(["a".to_string(), "b".to_string()]));
        let of = |on: Vec<&'static str>, rest| Extras {
            id: 1,
            on,
            off: off.clone(),
            rest,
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
                assert_eq!(both.is_empty(), n < MAX_PLACES, "{n}");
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
