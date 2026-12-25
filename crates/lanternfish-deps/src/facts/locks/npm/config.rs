//! What a repository says of the npm that installs it, where the versions of
//! npm do not agree on a lockfile.
//!
//! npm 12 does not read `npm-shrinkwrap.json`. Unless it is allowed to, it
//! fetches nothing from a git repository (`allow-git`) or from an address that
//! is not in the registry in use (`allow-remote`), and `npm ci` fails. npm 11
//! has both settings and allows all by default, npm 10 does not know them.
//!
//! So it counts whether something settles the version. By npm's own code:
//!
//! - `packageManager` does not. npm never reads it, and Corepack leaves npm
//!   alone unless it was turned on for it.
//! - `devEngines.packageManager` does. `npm ci` and `npm install` check it
//!   first (`checkDevEngines` in `lib/base-cmd.js`, npm 10.9 and later) and
//!   stop if no entry agrees, unless the last one has `onFail` as `warn` or
//!   `ignore`.
//! - `engines.npm` does not: it is a warning (`#checkEngineAndPlatform` in
//!   `build-ideal-tree.js`). With `engine-strict` in `.npmrc` it is an error,
//!   but not beside `devEngines`, for then npm passes over the `engines` of the
//!   project.
//!
//! Only the `.npmrc` beside the lockfile counts. Those of members are ignored,
//! and what a user or the environment sets is not in the repository. An
//! address can hold credentials: it is only compared.
//!
//! Settings are read only from lines that surely mean to npm what they mean
//! here. If there is one that does not, or the file cannot be read, nothing is
//! known of any setting ([`Npm::is_unclear`]): it is not taken for one that is
//! not there. The same for an address: one that npm would write in another way
//! is taken for none that is known ([`Place::of`]).
//!
//! `strict-allow-scripts` makes npm 11 and 12 refuse a package with a script for
//! its installation that nobody approved, and `strict-npmrc` makes npm 12 refuse
//! a setting it does not know. Neither what is approved nor what each version
//! knows is looked at.
//!
//! `omit`, and the older settings that say the same, make every version of npm
//! install less than the lockfile has ([`Omits`]), and so do some that are not
//! about a kind of dependency ([`Whole`]).
//!
//! `${X?}` is a variable that need not be there. npm 11 and 12 know that form,
//! and npm 10 takes it for text. What the project tells npm with one is asked of
//! each of them ([`Npm::says`]).

use std::collections::HashMap;

use serde_json::Value;

use super::super::EdgeKind;
use super::semver::Meaning;
use crate::work::step;

/// The first version of npm with other rules.
const NEW: u64 = 12;

/// The most entries of `devEngines.packageManager` that are looked at, as many
/// as candidates for a declaration ([`super::LockCaps::candidates`]).
const MAX_TOOLS: usize = 64;

/// The longest address that is taken apart, as long as the longest path in a
/// lockfile ([`super::LockCaps::key_bytes`]). Two of the settings are compared
/// for each package.
const MAX_ADDRESS: usize = 4 * 1024;

const NPMJS: Place<'static> = Place {
    scheme: "https",
    host: "registry.npmjs.org",
    path: "",
};

/// Where a package may be fetched from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Allow {
    All,
    /// Only what the project or a member asks for itself.
    Root,
    None,
}

/// The `.npmrc` beside a `package.json`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Npmrc<'t> {
    Absent,
    /// It is there: a link, too large, or not UTF-8. npm goes by it all the
    /// same.
    Unread,
    Text(&'t str),
}

impl<'t> Npmrc<'t> {
    /// npm passes over a byte order mark, as over any space.
    pub(crate) fn of(bytes: &'t [u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => Npmrc::Text(text.strip_prefix('\u{feff}').unwrap_or(text)),
            Err(_) => Npmrc::Unread,
        }
    }
}

/// A setting that is a list of `dev`, `optional` and `peer`. `key=` gives it
/// one value, which the next one replaces, and `key[]=` adds to it; after that
/// `key=` adds too. npm passes over any other value.
#[derive(Debug, Default)]
struct Kinds {
    is_list: bool,
    dev: bool,
    optional: bool,
    peer: bool,
    /// The environment decides on a value.
    unclear: bool,
    /// Its one value is `true`, or it has none. npm then installs nothing.
    is_true: bool,
}

impl Kinds {
    fn add(&mut self, to_list: bool, value: Option<&str>) {
        if to_list {
            self.is_list = true;
            self.is_true = false;
        } else if !self.is_list {
            *self = Kinds::default();
        }
        match value {
            Some("dev") => self.dev = true,
            Some("optional") => self.optional = true,
            Some("peer") => self.peer = true,
            Some("true") => self.is_true = !self.is_list,
            Some(_) => {}
            None => self.unclear = true,
        }
    }
}

/// A setting that is no list. npm goes by the value that it reads from the file,
/// before it checks that this is one that the setting can have.
#[derive(Debug, Clone, Copy, Default)]
enum Given<'t> {
    #[default]
    Nowhere,
    /// The last value. `None` within: the environment decides on it.
    One(Option<&'t str>),
    /// One line has `[]`. npm makes a list then of all values, also of those that
    /// follow without it. The first one, and whether there is no other.
    List(Option<&'t str>, bool),
}

impl<'t> Given<'t> {
    fn add(&mut self, to_list: bool, value: Option<&'t str>) {
        *self = match *self {
            Given::List(first, _) => Given::List(first, false),
            Given::One(first) if to_list => Given::List(first, false),
            _ if to_list => Given::List(value, true),
            _ => Given::One(value),
        };
    }

    /// The one value without blanks around it, which npm takes away here and not
    /// in a list.
    fn one(&self) -> Option<Option<&'t str>> {
        match self {
            Given::One(value) => Some(value.map(str::trim)),
            _ => None,
        }
    }

    fn is(&self, text: &str) -> bool {
        self.one() == Some(Some(text))
    }

    /// Whether npm can take it for yes: any text but these, also an empty one, and
    /// any list.
    fn can_be_on(&self) -> bool {
        match self.one() {
            Some(value) => !is_off(value),
            None => matches!(self, Given::List(..)),
        }
    }

    /// Whether npm surely does.
    fn is_on(&self) -> bool {
        self.can_be_on() && self.one() != Some(None)
    }
}

/// Whether npm takes a value for no, or for one that is not there.
fn is_off(value: Option<&str>) -> bool {
    matches!(value, Some("false" | "null" | "undefined"))
}

/// What npm does not install, though the lockfile has it: `buildOmitList` in
/// the definitions of `@npmcli/config`. Each form was tried with npm 10.9.11,
/// 11.21.3 and 12.2.3. A value that is not understood leaves out what it can,
/// and brings nothing back.
#[derive(Debug, Default)]
struct Omits<'t> {
    omit: Kinds,
    /// What is in both is installed.
    include: Kinds,
    production: Given<'t>,
    only: Given<'t>,
    optional: Given<'t>,
    also: Given<'t>,
    dev: Given<'t>,
}

impl<'t> Omits<'t> {
    /// The setting of this name, if it is one of these and no list.
    fn named(&mut self, key: &str) -> Option<&mut Given<'t>> {
        Some(match key {
            "production" => &mut self.production,
            "only" => &mut self.only,
            "optional" => &mut self.optional,
            "also" => &mut self.also,
            "dev" => &mut self.dev,
            _ => return None,
        })
    }

    fn dev(&self) -> bool {
        // npm joins the values of a list to compare them.
        let by_only = match self.only {
            Given::List(only, true) => can_be_production(only),
            _ => self.only.one().is_some_and(can_be_production),
        };
        let also = match self.also {
            Given::List(first, _) => Some(first),
            _ => self.also.one(),
        };
        let is_out = self.omit.dev || self.omit.unclear;
        let is_out = is_out || by_only || self.production.can_be_on();
        // `only` goes before a `production` that is no.
        let is_back = self.include.dev
            || (self.production.is("false") && !by_only)
            || also.flatten().is_some_and(|also| also.starts_with("dev"))
            || self.dev.is_on();
        is_out && !is_back
    }

    fn optional(&self) -> bool {
        let by_optional = matches!(self.optional.one(), Some(None | Some("false")));
        let is_back = self.include.optional || self.optional.is("true") || self.optional.is("");
        (self.omit.optional || self.omit.unclear || by_optional) && !is_back
    }

    fn peer(&self) -> bool {
        (self.omit.peer || self.omit.unclear) && !self.include.peer
    }

    /// Whether npm leaves everything out.
    fn all(&self) -> bool {
        self.omit.is_true || self.include.is_true
    }
}

fn can_be_production(only: Option<&str>) -> bool {
    matches!(only, None | Some("prod" | "production"))
}

/// Settings with which npm installs less, whatever is asked for in which way.
/// `location` counts only as `global`. Each was tried with npm 10.9.11, 11.21.3 and 12.2.3.
#[derive(Debug, Default)]
struct Whole<'t> {
    /// With any of these it installs nothing.
    dry_run: Given<'t>,
    package_lock_only: Given<'t>,
    global: Given<'t>,
    location: Given<'t>,
    usage: Given<'t>,
    /// Whether it installs for the members alone, or for the project alone.
    workspaces: Given<'t>,
    /// The members that it installs for.
    workspace: Given<'t>,
    include_workspace_root: Given<'t>,
    legacy_peer_deps: Given<'t>,
    install_links: Given<'t>,
}

impl<'t> Whole<'t> {
    fn named(&mut self, key: &str) -> Option<&mut Given<'t>> {
        Some(match key {
            "dry-run" => &mut self.dry_run,
            "package-lock-only" => &mut self.package_lock_only,
            "global" => &mut self.global,
            "location" => &mut self.location,
            "usage" => &mut self.usage,
            "workspaces" => &mut self.workspaces,
            "workspace" => &mut self.workspace,
            "include-workspace-root" => &mut self.include_workspace_root,
            "legacy-peer-deps" => &mut self.legacy_peer_deps,
            "install-links" => &mut self.install_links,
            _ => return None,
        })
    }

    /// Whether npm installs nothing.
    fn is_nothing(&self) -> bool {
        let settings = [
            &self.dry_run,
            &self.package_lock_only,
            &self.global,
            &self.usage,
        ];
        settings.iter().any(|s| s.can_be_on())
            || matches!(self.location.one(), Some(None | Some("global")))
    }

    /// Whether npm installs only for some of the project and its members. Without
    /// members it stops if it is told to install for them. Which ones `workspace`
    /// names is not looked at.
    fn leaves_out(&self, has_members: bool) -> bool {
        let with_root = &self.include_workspace_root;
        let with_root = with_root.is("true") || with_root.is("");
        !matches!(self.workspace, Given::Nowhere)
            || (self.workspaces.can_be_on()
                && !(self.workspaces.is_on() && with_root && has_members))
            || (self.workspaces.is("false") && has_members)
    }
}

/// What npm finds in the place of `${X?}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Optional {
    /// npm 11 and 12: the value of the variable, which is not known.
    Set,
    /// The same without the variable: as if the setting had no value.
    Unset,
    /// npm 10: this text.
    Text,
}

/// How far the versions of npm agree on a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Says {
    No,
    /// It is so for some of them.
    ByVersion,
    Yes,
}

/// What the `.npmrc` of a project sets.
#[derive(Debug, Default)]
pub(super) struct Settings<'t> {
    omits: Omits<'t>,
    whole: Whole<'t>,
    allow_git: Option<Allow>,
    allow_remote: Option<Allow>,
    engine_strict: bool,
    extension_file: bool,
    strict_scripts: bool,
    strict_npmrc: bool,
    /// Whether it is not sure what npm finds in the file. Then nothing else
    /// here counts.
    unclear: bool,
    /// `None` within: it is not known which one. Each address is taken apart
    /// here, once for all packages.
    registry: Option<Option<Place<'t>>>,
    /// The registries of scopes, by `@scope`.
    scopes: HashMap<&'t str, Option<Place<'t>>>,
    /// `replace-registry-host`.
    replaces: Option<Option<&'t str>>,
    /// The settings with a value with which a version of npm fails.
    fails: Vec<&'t str>,
}

impl<'t> Settings<'t> {
    fn read(text: &'t str, optional: Optional) -> Self {
        let mut out = Settings::default();
        for line in text.split(['\n', '\r']) {
            step(line.len() + 1);
            let line = line.trim_ascii();
            if line.is_empty() || line.starts_with([';', '#']) {
                continue;
            }
            let (key, value) = line.split_once('=').unwrap_or((line, "true"));
            let is_odd = is_json(value);
            let is_blank = optional == Optional::Unset && is_optional(value);
            let value = match plain(value) {
                None if is_optional(value) => match optional {
                    Optional::Set => None,
                    Optional::Unset => Some("undefined"),
                    Optional::Text => Some(unquoted(value)),
                },
                value => value,
            };
            // What follows a section is in it, but not if the line starts with
            // a space. JavaScript has other spaces than ASCII, and ends a line
            // at some of them.
            let is_clear = !line.starts_with('[') && line.bytes().all(is_printed);
            let Some(key) = plain(key).filter(|_| is_clear) else {
                out.unclear = true;
                return out;
            };
            let (name, to_list) = match key.strip_suffix("[]") {
                Some(name) => (name, true),
                None => (key, false),
            };
            let is_other = OTHERS.contains(&name) || name.ends_with(":registry");
            let is_read = is_other
                || matches!(name, "omit" | "include")
                || out.omits.named(name).is_some()
                || out.whole.named(name).is_some();
            // None of the others is a list, and npm does not pass over that:
            // `extension-file[]=` makes npm 12 refuse the lockfile.
            if (is_odd && is_read) || (to_list && is_other) {
                out.unclear = true;
                return out;
            }
            if let Some(given) = out.omits.named(name) {
                given.add(to_list, value);
                continue;
            }
            if let Some(given) = out.whole.named(name) {
                given.add(to_list, value);
                continue;
            }
            let value = value.map(str::trim);
            // Here a variable that is not there leaves an empty value.
            let given = if is_blank { Some("") } else { value };
            if let Some(fails) = fails_with(key, given) {
                // Of two the last one counts here as well.
                out.fails.retain(|other| *other != key);
                out.fails.extend(fails.then_some(key));
            }
            // Of two the last one counts. One that is not understood allows
            // nothing.
            let allow = || match value {
                Some("all") => Allow::All,
                Some("root") => Allow::Root,
                _ => Allow::None,
            };
            match key {
                "omit" | "omit[]" => out.omits.omit.add(to_list, value),
                "include" | "include[]" => out.omits.include.add(to_list, value),
                "allow-git" => out.allow_git = Some(allow()),
                "allow-remote" => out.allow_remote = Some(allow()),
                "engine-strict" => out.engine_strict = value == Some("true"),
                // Also one that is empty or not there: npm 12 refuses it.
                "extension-file" => out.extension_file = !matches!(value, Some("null" | "false")),
                "strict-allow-scripts" => out.strict_scripts = !is_off(value),
                "strict-npmrc" => out.strict_npmrc = !is_off(value),
                "registry" => out.registry = Some(value.and_then(Place::of)),
                "replace-registry-host" => out.replaces = Some(value),
                key => {
                    if let Some(scope) = key.strip_suffix(":registry") {
                        out.scopes.insert(scope, value.and_then(Place::of));
                    }
                }
            }
        }
        out.unclear = !out.fails.is_empty();
        out
    }

    /// Whether npm can leave out what is needed only by a dependency of this
    /// kind.
    fn omits(&self, kind: EdgeKind) -> bool {
        let omits = &self.omits;
        omits.all()
            || self.whole.is_nothing()
            || match kind {
                EdgeKind::Dev => omits.dev(),
                EdgeKind::Optional => omits.optional(),
                EdgeKind::Peer | EdgeKind::OptionalPeer => omits.peer(),
                EdgeKind::NotStated => omits.dev() || omits.optional() || omits.peer(),
                EdgeKind::Normal => false,
            }
    }

    /// Whether npm leaves out something that is asked for in one of these ways, or
    /// installs only for a part of a workspace, or stops because it finds none.
    pub(super) fn leaves_out(&self, kinds: &[EdgeKind], has_members: bool) -> bool {
        self.whole.leaves_out(has_members) || kinds.iter().any(|kind| self.omits(*kind))
    }

    /// Whether npm installs nothing, whatever is asked for.
    pub(super) fn installs_nothing(&self) -> bool {
        self.whole.is_nothing()
    }

    /// Whether npm only says how it is used, and looks at nothing else.
    pub(super) fn shows_usage(&self) -> bool {
        self.whole.usage.can_be_on()
    }

    /// Whether npm can take no peer for needed (`legacy-peer-deps`).
    pub(super) fn ignores_peers(&self) -> bool {
        self.whole.legacy_peer_deps.can_be_on()
    }

    /// Whether npm can copy a folder that is asked for by its path, and not link
    /// it (`install-links`).
    pub(super) fn copies_folders(&self) -> bool {
        self.whole.install_links.can_be_on()
    }
}

/// Whether a version of npm fails with this value, or can; `None` for a setting
/// that is not looked at here. Each was tried with npm 10.9.11, 11.21.3 and
/// 12.2.3, as were all other settings with an empty value, a word, `true`, `null`
/// and `${X?}`. `None` for the value: the environment decides on it.
fn fails_with(key: &str, value: Option<&str>) -> Option<bool> {
    Some(match key {
        // It takes these for no text.
        "cache" | "prefix" | "user-agent" => matches!(value, Some("true" | "false" | "null")),
        "logs-dir" => value == Some("true"),
        // It reads the current folder as a file.
        "cafile" => matches!(value, Some("" | "true")),
        "proxy" | "https-proxy" => value.is_some_and(|v| !is_proxy(v)),
        "before" => value.is_some_and(|v| !(is_off(value) || is_date(v))),
        "loglevel" => value.is_some_and(|v| !LEVELS.contains(&v)),
        "lockfile-version" => value.is_some_and(|v| {
            let number = v.parse::<f64>().ok();
            !matches!(v, "null" | "undefined")
                && !number.is_some_and(|n| [1.0, 2.0, 3.0].contains(&n))
        }),
        "searchexclude" => matches!(value, Some("true" | "false" | "null")),
        // npm 10 does not know these two.
        "min-release-age-exclude" => matches!(value, Some("true" | "false" | "null")),
        "min-release-age" => {
            value.is_some_and(|v| !matches!(v, "" | "true" | "false" | "null") && !is_days(v))
        }
        // Without a scheme it is no address.
        "registry" => value.is_some_and(|v| !v.contains(':')),
        // These have to be for one registry (`//host/:_authToken`).
        "_auth" | "_authToken" | "_password" | "username" => value != Some("") && !is_off(value),
        _ => return None,
    })
}

/// What `loglevel` can be.
const LEVELS: [&str; 8] = [
    "error", "http", "info", "notice", "silent", "silly", "verbose", "warn",
];

/// Whether npm can use an address as that of a proxy, or takes it for none.
fn is_proxy(value: &str) -> bool {
    let place = |scheme: &str| {
        let start = value.get(..scheme.len())?;
        let rest = value.get(scheme.len()..)?;
        start.eq_ignore_ascii_case(scheme).then_some(rest)
    };
    let host = place("http://").or_else(|| place("https://"));
    value.is_empty()
        || is_off(Some(value))
        || host.is_some_and(|h| !h.is_empty() && !h.contains([' ', '\t']))
}

/// Whether a value is a date in the form `2020-01-31`, with or without a time.
/// JavaScript reads other texts as one too, which are not looked at.
fn is_date(value: &str) -> bool {
    let (day, time) = value.split_once('T').unwrap_or((value, ""));
    // Numbers of two digits, up to these.
    let all = |text: &str, sign: char, most: &[u32]| {
        let parts: Vec<&str> = text.split(sign).collect();
        parts.len() == most.len()
            && parts.iter().zip(most).all(|(part, most)| {
                let digits = part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
                digits && part.parse().is_ok_and(|n: u32| n <= *most)
            })
    };
    let has_year = day
        .get(..4)
        .is_some_and(|y| y.bytes().all(|b| b.is_ascii_digit()));
    let rest = day.get(4..).and_then(|rest| rest.strip_prefix('-'));
    let day = rest.is_some_and(|rest| all(rest, '-', &[12, 31]) && !rest.contains("00"));
    if time.is_empty() {
        return has_year && day && !value.ends_with('T');
    }
    let (clock, zone) = match time.strip_suffix('Z') {
        Some(clock) => (clock, None),
        None => match time.split_once(['+', '-']) {
            Some((clock, zone)) => (clock, Some(zone)),
            None => (time, None),
        },
    };
    let (clock, part) = clock.split_once('.').unwrap_or((clock, "0"));
    let seconds = clock.len() > "00:00".len();
    let clock = all(clock, ':', if seconds { &[23, 59, 59] } else { &[23, 59] });
    let part = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    has_year && day && clock && part && zone.is_none_or(|z| all(z, ':', &[23, 59]))
}

/// A value without the quotes around all of it, which npm takes away.
fn unquoted(value: &str) -> &str {
    let value = value.trim();
    let inner = |quote: char| value.strip_prefix(quote)?.strip_suffix(quote);
    inner('"').or_else(|| inner('\'')).unwrap_or(value)
}

/// Whether JavaScript reads a text as a number that can be one of days. It has
/// `Infinity`, but not the names of Rust for it; and with one that is too large
/// npm has no date.
fn is_days(value: &str) -> bool {
    let whole = |sign: &str, base: u32| {
        let digits = value.strip_prefix(sign);
        digits.is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_digit(base)))
    };
    let plain = |b: u8| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-');
    let number = value.bytes().all(plain).then(|| value.parse::<f64>().ok());
    whole("0x", 16)
        || whole("0X", 16)
        || whole("0o", 8)
        || whole("0b", 2)
        || number.flatten().is_some_and(|n| n.abs() < 1e8)
}

/// Whether a value is a variable that need not be there, and nothing else.
fn is_optional(value: &str) -> bool {
    let name = unquoted(value).strip_prefix("${");
    let name = name.and_then(|v| v.strip_suffix("?}"));
    name.is_some_and(|name| !name.is_empty() && !name.contains(['$', '{', '}', '\\']))
}

fn is_printed(b: u8) -> bool {
    matches!(b, b'\t' | b' '..=b'~')
}

/// What else is read here, besides the registries of scopes.
const OTHERS: [&str; 25] = [
    "_auth",
    "_authToken",
    "_password",
    "allow-git",
    "allow-remote",
    "before",
    "cache",
    "cafile",
    "engine-strict",
    "extension-file",
    "https-proxy",
    "lockfile-version",
    "loglevel",
    "logs-dir",
    "min-release-age",
    "min-release-age-exclude",
    "prefix",
    "proxy",
    "registry",
    "replace-registry-host",
    "searchexclude",
    "strict-allow-scripts",
    "strict-npmrc",
    "user-agent",
    "username",
];

/// Whether npm can read a value as a number, a list or an object: what stands in
/// single quotes is read as JSON.
fn is_json(value: &str) -> bool {
    let value = value.trim();
    let quoted = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''));
    quoted.is_some_and(|text| {
        let text = text.trim_start();
        text.starts_with(['[', '{', '-']) || text.starts_with(|c: char| c.is_ascii_digit())
    })
}

/// A key or a value without its quotes and what is said after it. `None`: it
/// has a variable or something else that is not plain. With a tab in it npm
/// leaves the quotes as they are.
fn plain(text: &str) -> Option<&str> {
    let text = text.trim();
    let quoted = ['"', '\'']
        .iter()
        .find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q));
    let text = quoted.unwrap_or_else(|| text.split([';', '#']).next().unwrap_or(text).trim());
    let is_plain = !text.contains(['\\', '$', '"', '\'']);
    (is_plain && (quoted.is_none() || !text.contains('\t'))).then_some(text)
}

/// What a `package.json` says of the versions of npm.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Engines {
    has_dev_engines: bool,
    /// Whether `devEngines` stops npm 12 and later.
    by_dev_engines: bool,
    /// Whether `engines` leaves them out.
    by_engines: bool,
}

impl Engines {
    pub(crate) fn of(manifest: &Value) -> Self {
        let dev = manifest.get("devEngines");
        let engines = manifest.get("engines").and_then(|e| e.get("npm"));
        Engines {
            has_dev_engines: dev.is_some_and(|d| !matches!(d, Value::Null | Value::Bool(false))),
            by_dev_engines: dev
                .and_then(|d| d.get("packageManager"))
                .is_some_and(stops_new),
            by_engines: engines.and_then(Value::as_str).is_some_and(leaves_out_new),
        }
    }
}

/// Whether `devEngines.packageManager` stops npm 12: no entry agrees with it,
/// and the last one says that this is an error. Of too many none is looked at,
/// and npm 12 counts.
fn stops_new(wanted: &Value) -> bool {
    let all = match wanted {
        Value::Array(all) => all.as_slice(),
        one => std::slice::from_ref(one),
    };
    if all.len() > MAX_TOOLS {
        return false;
    }
    let on_fail = all.last().and_then(|last| last.get("onFail"));
    let is_error = match on_fail {
        None => true,
        Some(on_fail) => matches!(on_fail.as_str(), Some("error" | "download")),
    };
    let is_npm = |tool: &Value| tool.get("name").and_then(Value::as_str) == Some("npm");
    let leaves_out = |tool: &Value| {
        step(1);
        let version = tool.get("version").and_then(Value::as_str);
        is_npm(tool) && version.is_some_and(leaves_out_new)
    };
    is_error && !all.is_empty() && all.iter().all(leaves_out)
}

fn leaves_out_new(range: &str) -> bool {
    matches!(Meaning::of(range), Meaning::Range(range) if range.ends_before(NEW))
}

/// The rules of the versions of npm that can install a project.
#[derive(Debug, Default)]
pub(crate) struct Npm<'t> {
    settings: Settings<'t>,
    /// The other two ways to read them ([`Optional`]), if a value is a variable
    /// that need not be there.
    others: Vec<Settings<'t>>,
    /// Whether npm 12 and later are left out.
    pub(crate) is_older: bool,
}

/// A package that a lockfile has an address for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fetched<'t> {
    pub(super) address: &'t str,
    /// The name of its folder.
    pub(super) name: &'t str,
    /// Whether all who ask for it do so by a range or a tag.
    pub(super) by_range: bool,
    /// Whether the project or a member asks for it.
    pub(super) by_root: bool,
}

impl<'t> Npm<'t> {
    pub(crate) fn of(engines: Engines, npmrc: Npmrc<'t>) -> Self {
        let settings = match npmrc {
            Npmrc::Absent => Settings::default(),
            Npmrc::Unread => Settings {
                unclear: true,
                ..Settings::default()
            },
            Npmrc::Text(text) => Settings::read(text, Optional::Set),
        };
        let others = match npmrc {
            Npmrc::Text(text) if text.contains("?}") => [Optional::Unset, Optional::Text]
                .map(|optional| Settings::read(text, optional))
                .into(),
            _ => Vec::new(),
        };
        let by_engines = engines.by_engines && settings.engine_strict && !engines.has_dev_engines;
        Npm {
            is_older: engines.by_dev_engines || by_engines,
            settings,
            others,
        }
    }

    /// Whether something is so with the settings of the project, for all
    /// versions of npm or for some.
    pub(super) fn says(&self, is: impl Fn(&Settings<'t>) -> bool) -> Says {
        let mut others = self.others.iter().map(&is);
        match is(&self.settings) {
            first if others.any(|other| other != first) => Says::ByVersion,
            true => Says::Yes,
            false => Says::No,
        }
    }

    /// Whether `.npmrc` names a file with which npm 12 changes packages, or can
    /// name one.
    pub(crate) fn has_extension_file(&self) -> bool {
        self.settings.extension_file || self.is_unclear()
    }

    /// Whether there is a `.npmrc` of which it is not known what it sets.
    fn is_unclear(&self) -> bool {
        self.settings.unclear || self.others.iter().any(|s| s.unclear)
    }

    /// Whether a version of npm refuses to install, whatever the packages are.
    /// `has_scripts`: whether one of them has a script for its installation.
    pub(super) fn is_strict(&self, has_scripts: bool) -> bool {
        (self.settings.strict_scripts && has_scripts)
            || (self.settings.strict_npmrc && !self.is_older)
    }

    /// Whether every version of npm fetches a package.
    pub(super) fn fetches(&self, p: Fetched<'_>) -> bool {
        let is_allowed = |allow: Option<Allow>| match allow {
            Some(Allow::All) => true,
            Some(Allow::Root) => p.by_root,
            Some(Allow::None) => false,
            None => self.is_older,
        };
        let (git, remote) = (self.settings.allow_git, self.settings.allow_remote);
        match Way::of(p.address) {
            Way::Git => is_allowed(git),
            Way::Remote => is_allowed(remote) || (p.by_range && self.is_in_registry(p)),
            Way::Either => is_allowed(git) && is_allowed(remote),
        }
    }

    /// Whether npm takes an address for one of the registry that the package is
    /// from (`#isRegistryResolvedTarball` in `reify.js`). It puts the registry
    /// in use in the place of npm's own one, also for a scope that has another.
    fn is_in_registry(&self, p: Fetched<'_>) -> bool {
        let Some(address) = Place::of(p.address) else {
            return false;
        };
        let scope = p.name.split_once('/').map(|(scope, _)| scope);
        let own = scope.and_then(|scope| self.settings.scopes.get(scope).copied());
        let replaced = match self.settings.replaces {
            None | Some(Some("npmjs")) => address.host.eq_ignore_ascii_case("registry.npmjs.org"),
            Some(Some("always")) => true,
            // npm has the host of the address in lower case, and this as it is.
            Some(Some(host)) => {
                address.host.eq_ignore_ascii_case(host)
                    && !host.bytes().any(|b| b.is_ascii_uppercase())
            }
            Some(None) => false,
        };
        let registry = self.settings.registry.unwrap_or(Some(NPMJS));
        if replaced && own.is_none() {
            return true;
        }
        let Some(target) = own.unwrap_or(registry) else {
            return false;
        };
        if replaced {
            // The path of an address is kept below that of the registry.
            return registry.is_some_and(|r| r.is_same_host(&target) && target.is_above(r.path));
        }
        // An address that is the folder itself is not below it.
        let own = target.path.strip_suffix('/').unwrap_or(target.path);
        address.is_same_host(&target) && target.is_above(address.path) && address.path != own
    }
}

/// How npm fetches what is at an address, by the text of that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Git,
    Remote,
    /// Of a host of repositories, in a form that can be either.
    Either,
}

impl Way {
    fn of(address: &str) -> Self {
        let Some(place) = Place::of(address) else {
            // npm can read one that is not plain as either.
            let scheme = address.split(':').next().unwrap_or(address);
            let is_web = ["https", "http"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s));
            return match is_web || !is_plain(address) {
                true => Way::Either,
                false => Way::Git,
            };
        };
        let host = place.host.strip_prefix("www.").unwrap_or(place.host);
        let is = |name: &str| host.eq_ignore_ascii_case(name);
        if is("github.com") {
            // `owner/name` and `owner/name/tree/branch` are repositories.
            return match place.path.split('/').nth(2) {
                None | Some("" | "tree") => Way::Either,
                Some(_) => Way::Remote,
            };
        }
        let others = [
            "gitlab.com",
            "bitbucket.org",
            "gist.github.com",
            "git.sr.ht",
        ];
        match others.iter().any(|name| is(name)) {
            true => Way::Either,
            false => Way::Remote,
        }
    }
}

/// Whether an address has nothing that is written in another way before it is
/// used, such as a backslash, which stands for `/`.
fn is_plain(address: &str) -> bool {
    let is_kept = |b: u8| matches!(b, b'!'..=b'~') && b != b'\\';
    address.len() <= MAX_ADDRESS && address.bytes().all(is_kept)
}

/// The parts of an `https:` or `http:` address.
#[derive(Debug, Clone, Copy)]
struct Place<'t> {
    scheme: &'t str,
    /// With the port, if that is another one than the scheme has by itself,
    /// and without a user.
    host: &'t str,
    path: &'t str,
}

impl<'t> Place<'t> {
    /// `None` also for one that JavaScript's `URL` changes, but for upper case
    /// in the host: with `.` or `..` in the path, or with a host that is not
    /// plain.
    fn of(address: &'t str) -> Option<Self> {
        step(address.len().min(MAX_ADDRESS));
        if !is_plain(address) {
            return None;
        }
        let (scheme, rest) = address.split_once("://")?;
        if !["https", "http"].contains(&scheme) {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (host, path) = rest.split_at(end);
        let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
        let (name, port) = host.split_once(':').unwrap_or((host, "0"));
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
        let is_host = !name.is_empty() && name.bytes().all(is_name);
        let is_port = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
        // `%2e` is a dot as well.
        let is_dots = |part: &str| {
            let part = part.to_ascii_lowercase().replace("%2e", ".");
            [".", ".."].contains(&part.as_str())
        };
        if !is_host || !is_port || path.split(['/', '?', '#']).any(is_dots) {
            return None;
        }
        let own_port = if scheme == "https" { "443" } else { "80" };
        let is_own = port.trim_start_matches('0') == own_port;
        let host = if is_own { name } else { host };
        Some(Place {
            scheme,
            host,
            path: path.strip_prefix('/').unwrap_or(path),
        })
    }

    fn is_same_host(&self, other: &Place<'_>) -> bool {
        self.scheme == other.scheme && self.host.eq_ignore_ascii_case(other.host)
    }

    /// Whether a path lies in the folder that this one names.
    fn is_above(&self, path: &str) -> bool {
        let own = self.path.strip_suffix('/').unwrap_or(self.path);
        own.is_empty()
            || path
                .strip_prefix(own)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::steps_of;

    fn older(manifest: &str, npmrc: &str) -> bool {
        let manifest = serde_json::from_str(manifest).unwrap();
        Npm::of(Engines::of(&manifest), Npmrc::Text(npmrc)).is_older
    }

    /// Each was tried with npm 10.9.11, 11.21.3 and 12.2.3.
    #[test]
    fn only_what_npm_checks_settles_its_version() {
        let dev = |tools: &str| format!(r#"{{"devEngines":{{"packageManager":{tools}}}}}"#);
        assert!(!older(r#"{"packageManager":"npm@11.0.0"}"#, ""));
        for (tools, settled) in [
            (r#"{"name":"npm","version":"<12"}"#, true),
            (r#"{"name":"npm","version":"^10.9 || 11.x"}"#, true),
            (r#"{"name":"npm","version":"11.21.3"}"#, true),
            (
                r#"{"name":"npm","version":"<12","onFail":"download"}"#,
                true,
            ),
            (r#"{"name":"npm","version":"<12","onFail":"warn"}"#, false),
            (r#"{"name":"npm","version":"<12","onFail":"ignore"}"#, false),
            (
                r#"[{"name":"npm","version":"<12"},{"name":"npm","version":"11"}]"#,
                true,
            ),
            (r#"[{"name":"npm","version":"<12"},{"name":"npm"}]"#, false),
            (
                r#"[{"name":"npm","version":"<12"},{"name":"npm","version":"11","onFail":"warn"}]"#,
                false,
            ),
            (r#"{"name":"npm","version":"<=12"}"#, false),
            (r#"{"name":"npm","version":"<=11.99.0"}"#, true),
            (r#"{"name":"npm","version":"<=12.0.0"}"#, false),
            (r#"{"name":"npm","version":"12.0.0"}"#, false),
            (r#"{"name":"npm","version":">=10"}"#, false),
            (r#"{"name":"npm","version":"^11 || >=13"}"#, false),
            (r#"{"name":"npm"}"#, false),
            ("[]", false),
        ] {
            assert_eq!(older(&dev(tools), ""), settled, "{tools}");
        }
        let engines = r#"{"engines":{"npm":"<12"}}"#;
        assert!(!older(engines, ""));
        assert!(!older(engines, "engine-strict=false"));
        assert!(older(engines, "engine-strict=true"));
        assert!(older(engines, "engine-strict"));
        // npm passes over `engines` then.
        let both = r#"{"engines":{"npm":"<12"},"devEngines":{}}"#;
        assert!(!older(both, "engine-strict=true"));
    }

    /// npm looks at all of them, and here only so many are.
    #[test]
    fn too_many_entries_of_dev_engines_settle_nothing() {
        let of = |n: usize| {
            let one = r#"{"name":"npm","version":"<12"}"#;
            let all = vec![one; n].join(",");
            let manifest = format!(r#"{{"devEngines":{{"packageManager":[{all}]}}}}"#);
            let manifest = serde_json::from_str(&manifest).unwrap();
            let mut settled = false;
            let steps = steps_of(|| settled = Engines::of(&manifest).by_dev_engines);
            (settled, steps)
        };
        assert_eq!(of(MAX_TOOLS), (true, MAX_TOOLS as u64));
        assert_eq!(of(MAX_TOOLS + 1), (false, 0));
        assert_eq!(of(5000), (false, 0));
    }

    /// Each line is read once, and so is each address in it. What is set is
    /// looked up for a package, however many scopes there are, and compared
    /// with it up to a length.
    #[test]
    fn an_npmrc_takes_steps_as_it_is_long() {
        let text = |n: usize| -> String {
            let line = |i| format!("@s{i:05}:registry=https://h{i:05}.example/npm/\n");
            (0..n).map(line).collect()
        };
        let package = Fetched {
            address: "https://h00001.example/npm/@s00001/a/-/a-1.0.0.tgz",
            name: "@s00001/a",
            by_range: true,
            by_root: false,
        };
        let of = |n: usize| {
            let text = text(n);
            let read = steps_of(|| drop(Settings::read(&text, Optional::Set)));
            assert!(read < 2 * text.len() as u64, "{read}");
            let npm = Npm::of(Engines::default(), Npmrc::Text(&text));
            let fetched = steps_of(|| assert!(npm.fetches(package)));
            (read, fetched)
        };
        let (few, many) = (of(100), of(1600));
        // One more for what follows the last line.
        assert_eq!((16 * (few.0 - 1) + 1, few.1), many);
        // A long address is no address.
        let long = |n: usize| format!("https://h.example/{}", "a".repeat(n - 18));
        assert!(Place::of(&long(MAX_ADDRESS)).is_some());
        assert!(Place::of(&long(MAX_ADDRESS + 1)).is_none());
        let long = long(100 * MAX_ADDRESS);
        let steps = steps_of(|| assert!(Place::of(&long).is_none()));
        assert_eq!(steps, MAX_ADDRESS as u64);
    }

    /// npm finds other settings in such a file than are read here, or none. It
    /// is not taken for one that sets nothing. Tried with npm 12.2.3.
    #[test]
    fn a_line_that_npm_can_read_otherwise_leaves_all_settings_open() {
        let is_unclear = |text: &str| Settings::read(text, Optional::Set).unclear;
        for text in [
            // A section, or a key if there is a space before it.
            "[x]\nallow-git=all",
            " [x]\nextension-file=x.cjs",
            "[extension-file]",
            // A list of one.
            "extension-file[]=",
            "extension-file[] = x.cjs",
            "registry[]=https://other.example/",
            "@s:registry[]=https://other.example/",
            // The environment can make it any other key.
            "${X}-file=x.cjs",
            "extension\\-file=x.cjs",
            // JavaScript has these for spaces, or ends a line there.
            "\u{a0}extension-file=x.cjs",
            "\u{b}extension-file=x.cjs",
            "\u{85}allow-git=all",
            "allow-git=all\u{2028}",
            "\u{feff}extension-file=x.cjs",
        ] {
            assert!(is_unclear(text), "{text:?}");
            let npm = Npm::of(Engines::default(), Npmrc::Text(text));
            assert!(npm.has_extension_file(), "{text:?}");
        }
        for text in [
            "",
            "# f\u{fc}r npm\n; \u{2028}\n\t# x",
            "\tallow-git\t=\tall",
            // Lists of other settings, and what only the environment knows.
            "public-hoist-pattern[]=*x*\nomit[]=dev",
            "//registry.npmjs.org/:_authToken=${TOKEN}",
        ] {
            assert!(!is_unclear(text), "{text:?}");
        }
    }

    /// Each was tried with npm 10.9.11 and 12.2.3, but for those with a peer
    /// and those that the environment decides on.
    #[test]
    fn what_npm_leaves_out_goes_by_all_settings_for_it() {
        let of = |text: &str| {
            let npm = Npm::of(Engines::default(), Npmrc::Text(text));
            assert!(!npm.is_unclear(), "{text}");
            let kinds = [
                (EdgeKind::Dev, "dev"),
                (EdgeKind::Optional, "optional"),
                (EdgeKind::Peer, "peer"),
                (EdgeKind::Normal, "all"),
            ];
            let out = kinds.iter().filter(|(kind, _)| npm.settings.omits(*kind));
            let out: Vec<&str> = out.map(|(_, name)| *name).collect();
            assert_eq!(
                npm.settings.omits(EdgeKind::NotStated),
                !out.is_empty(),
                "{text}"
            );
            let peer = npm.settings.omits(EdgeKind::Peer);
            assert_eq!(npm.settings.omits(EdgeKind::OptionalPeer), peer, "{text}");
            out.join(" ")
        };
        let all = "dev optional peer all";
        for (text, out) in [
            ("", ""),
            ("omit=dev", "dev"),
            ("omit = \"dev\"", "dev"),
            ("omit=dev ; why", "dev"),
            ("omit[]=optional", "optional"),
            ("omit=peer", "peer"),
            ("omit[]=dev\nomit[]=optional", "dev optional"),
            // The last one counts, unless it is a list by then.
            ("omit=dev\nomit=optional", "optional"),
            ("omit=dev\nomit=bogus", ""),
            ("omit=dev\nomit=null", ""),
            ("omit=dev\nomit[]=optional", "dev optional"),
            ("omit[]=dev\nomit=optional", "dev optional"),
            ("omit[]=dev\nomit=null", "dev"),
            // None of these is a kind.
            ("omit=", ""),
            ("omit=Dev", ""),
            ("omit=dev,optional", ""),
            ("omit=false", ""),
            ("no-omit=dev", ""),
            // npm installs nothing at all then.
            ("omit", all),
            ("omit=true", all),
            ("omit=true\ninclude=dev", all),
            ("omit=dev\ninclude", all),
            ("omit[]=true", ""),
            ("omit=true\nomit[]=dev", "dev"),
            // What is in both is installed.
            ("omit=dev\ninclude=dev", ""),
            ("include[]=dev\nomit=dev", ""),
            ("omit=dev\ninclude=dev\ninclude=optional", "dev"),
            ("omit=dev\ninclude=null", "dev"),
            ("omit=dev\ninclude=${X}", "dev"),
            ("omit=peer\ninclude=peer", ""),
            ("production=true", "dev"),
            ("production", "dev"),
            ("production=", "dev"),
            ("production=0", "dev"),
            ("production=yes", "dev"),
            ("production=${X}", "dev"),
            ("production[]=false", "dev"),
            ("production=false", ""),
            ("production=null", ""),
            ("production=true\nproduction=null", ""),
            ("production=true\ninclude=dev", ""),
            ("omit=dev\nproduction=false", ""),
            ("omit=dev\nproduction=null", "dev"),
            ("omit=dev\nno-production=true", "dev"),
            ("only=prod", "dev"),
            ("only=production", "dev"),
            ("only[]=prod", "dev"),
            ("only[]=dev", ""),
            ("only=dev", ""),
            ("only", ""),
            ("only=prod\nonly=null", ""),
            ("only=prod\ninclude=dev", ""),
            ("optional=false", "optional"),
            ("optional=no", ""),
            ("optional", ""),
            ("optional=false\ninclude=optional", ""),
            ("optional=false\noptional=true", ""),
            ("omit=optional\noptional=true", ""),
            ("omit=optional\noptional=yes", "optional"),
            ("omit=dev\nalso=dev", ""),
            ("production=true\nalso=development", ""),
            ("omit=dev\nalso", "dev"),
            ("omit=dev\nalso=xdev", "dev"),
            ("omit=dev\ndev=true", ""),
            ("omit=dev\ndev=", ""),
            ("omit=dev\ndev=false", "dev"),
            ("dev=false", ""),
            // The environment can say any of them.
            ("omit=${X}", "dev optional peer"),
            ("omit=${X}\ninclude=dev", "optional peer"),
            ("only=${X}", "dev"),
            ("optional=${X}", "optional"),
        ] {
            assert_eq!(of(text), out, "{text:?}");
        }
    }

    /// Each was tried with npm 10.9.11, 11.21.3 and 12.2.3.
    #[test]
    fn a_value_counts_as_npm_reads_it() {
        let of = |text: &str| {
            let npm = Npm::of(Engines::default(), Npmrc::Text(text));
            let kinds = [
                (EdgeKind::Dev, "dev"),
                (EdgeKind::Optional, "optional"),
                (EdgeKind::Peer, "peer"),
                (EdgeKind::Normal, "all"),
            ];
            let out = kinds.iter().filter(|(kind, _)| npm.settings.omits(*kind));
            let out: Vec<&str> = out.map(|(_, name)| *name).collect();
            match npm.is_unclear() {
                true => "unclear".to_string(),
                false => out.join(" "),
            }
        };
        for (text, out) in [
            // `only` goes before `production`, and `undefined` is no value.
            ("only=prod\nproduction=false", "dev"),
            ("only=production\nproduction=false", "dev"),
            ("only=prod\nproduction=false\ndev=true", ""),
            ("only=dev\nomit=dev\nproduction=false", ""),
            ("only=${X}\nproduction=false", "dev"),
            ("omit=dev\ndev=undefined", "dev"),
            ("omit=dev\ndev=null", "dev"),
            ("omit=dev\ndev=${X}", "dev"),
            ("omit=dev\ndev=no", ""),
            ("production=undefined", ""),
            ("omit=dev\nproduction=undefined", "dev"),
            ("omit=undefined", ""),
            ("optional=undefined", ""),
            ("optional=null", ""),
            ("omit=optional\noptional=", ""),
            ("omit=optional\noptional", ""),
            // A list counts as yes, whatever is in it, and is neither `true`
            // nor `false`. It stays one.
            ("production[]=false\nproduction=false", "dev"),
            ("omit=dev\nproduction[]=false\nproduction=false", "dev"),
            ("omit=dev\ndev[]=false", ""),
            ("omit=dev\ndev[]=false\ndev=false", ""),
            ("optional[]=false", ""),
            ("optional[]=false\noptional=false", ""),
            ("omit=optional\noptional[]=true\noptional=true", "optional"),
            // npm joins a list to compare it.
            ("only[]=production", "dev"),
            ("only[]=prod\nonly[]=prod", ""),
            ("only=prod\nonly[]=prod", ""),
            ("omit=dev\nalso[]=dev", ""),
            ("omit=dev\nalso[]=dev\nalso[]=x", ""),
            ("omit=dev\nalso[]=x\nalso[]=dev", "dev"),
            ("omit=dev\nalso[]=${X}", "dev"),
            // The blanks within quotes go, but not in a list.
            ("omit=\" dev\"", "dev"),
            ("omit[]=\" dev\"", "dev"),
            ("only=\"prod \"", "dev"),
            ("omit=dev\ndev=\" false\"", "dev"),
            ("omit=dev\nalso[]=\" dev\"", "dev"),
            // With a tab it is no JSON, and keeps its quotes.
            ("omit=dev\ninclude=\"\tdev\"", "dev"),
            // In these quotes it is read as JSON: a number, a list, an object.
            ("omit='1'", "unclear"),
            ("omit=dev\ndev='0'", "unclear"),
            ("omit[]='{}'", "unclear"),
            ("allow-git='[]'", "unclear"),
            ("@s:registry='-1'", "unclear"),
            ("omit='dev'", "dev"),
            ("omit=dev\ndev='false'", "dev"),
            ("omit=\"1\"", ""),
            ("fetch-retries='5'", ""),
        ] {
            assert_eq!(of(text), out, "{text:?}");
        }
    }

    /// With these npm installs nothing, or not for all. Each was tried with npm
    /// 10.9.11, 11.21.3 and 12.2.3.
    #[test]
    fn settings_that_are_not_about_a_kind_leave_out_too() {
        let of = |text: &str| {
            let npm = Npm::of(Engines::default(), Npmrc::Text(text));
            assert!(!npm.is_unclear(), "{text}");
            let is_less = |has_members| npm.settings.leaves_out(&[], has_members);
            (
                npm.settings.omits(EdgeKind::Normal),
                is_less(false),
                is_less(true),
            )
        };
        let (none, all) = ((false, false, false), (true, false, false));
        for key in ["dry-run", "package-lock-only", "global", "usage"] {
            for value in ["", "=", "=true", "=yes", "=${X}", "[]=false"] {
                let text = format!("{key}{value}");
                assert_eq!(of(&text), all, "{text}");
            }
            for value in ["=false", "=null", "=undefined", "=true\n_=1"] {
                let text = format!("{key}{value}");
                let is_on = value.starts_with("=true");
                assert_eq!(of(&text), if is_on { all } else { none }, "{text}");
            }
            assert_eq!(of(&format!("{key}=true\n{key}=false")), none, "{key}");
            assert_eq!(of(&format!("no-{key}")), none, "{key}");
        }
        assert_eq!(of("location=global"), all);
        assert_eq!(of("location=${X}"), all);
        assert_eq!(of("location=global\nglobal=false"), all);
        for text in ["location=user", "location[]=global", "location"] {
            assert_eq!(of(text), none, "{text}");
        }
        // Without members there is nothing to install then.
        let (always, by_members) = ((false, true, true), (false, false, true));
        let by_none = (false, true, false);
        for (text, less) in [
            ("workspaces=true", always),
            ("workspaces", always),
            ("workspaces[]=false", always),
            ("workspaces=${X}", always),
            ("workspaces=false", by_members),
            ("workspaces=null", none),
            ("workspaces=undefined", none),
            ("workspaces=true\ninclude-workspace-root=true", by_none),
            ("workspaces=true\ninclude-workspace-root", by_none),
            ("workspaces=true\ninclude-workspace-root=false", always),
            ("workspaces=true\ninclude-workspace-root=${X}", always),
            ("workspaces=false\ninclude-workspace-root=true", by_members),
            ("include-workspace-root=true", none),
            ("workspace=a", always),
            ("workspace[]=a", always),
            ("workspace=", always),
            ("workspace=null", always),
            ("workspace=a\ninclude-workspace-root=true", always),
        ] {
            assert_eq!(of(text), less, "{text:?}");
        }
    }

    /// npm 10 does not know `${X?}` and takes it for text. For npm 11 and 12 it is
    /// the value of the variable, and without it as if the setting was not there.
    /// Each was tried with npm 10.9.11, 11.21.3 and 12.2.3, without the variable.
    #[test]
    fn a_variable_that_need_not_be_there_divides_the_versions() {
        let of = |text: &str, kind| {
            let npm = Npm::of(Engines::default(), Npmrc::Text(text));
            assert!(!npm.is_unclear(), "{text}");
            npm.says(|s| s.leaves_out(&[kind], false))
        };
        let (dev, normal) = (EdgeKind::Dev, EdgeKind::Normal);
        for (text, kind, says) in [
            ("usage=${X?}", normal, Says::ByVersion),
            ("dry-run=${X?}", normal, Says::ByVersion),
            ("package-lock-only=${X?}", normal, Says::ByVersion),
            ("production=${X?}", dev, Says::ByVersion),
            ("production=${X?}", normal, Says::No),
            // With the variable npm 11 and 12 can leave something out.
            ("omit=${X?}", dev, Says::ByVersion),
            ("location=${X?}", normal, Says::ByVersion),
            // The text brings back for npm 10 what the others leave out.
            ("omit=dev\ndev=${X?}", dev, Says::ByVersion),
            // The last one counts.
            ("usage=${X?}\nusage=true", normal, Says::Yes),
            ("usage=${X?}\nusage=false", normal, Says::No),
            ("usage=true\nusage=${X?}", normal, Says::ByVersion),
            // One of these is enough for all.
            ("usage=${X?}\ndry-run=true", normal, Says::Yes),
            // A text around it is not empty without it, and no other form is one.
            ("usage=a${X?}", normal, Says::Yes),
            ("usage=${X}", normal, Says::Yes),
            ("usage=${?}", normal, Says::Yes),
            ("usage=${X?}${Y?}", normal, Says::Yes),
            ("fetch-retries=${X?}", normal, Says::No),
        ] {
            assert_eq!(of(text, kind), says, "{text:?}");
        }
        let of = |text: &'static str| Npm::of(Engines::default(), Npmrc::Text(text));
        let copies = |text| of(text).says(Settings::copies_folders);
        assert_eq!(copies("install-links=${X?}"), Says::ByVersion);
        assert_eq!(copies("install-links=true"), Says::Yes);
        assert_eq!(copies(""), Says::No);
        let ignores = |text| of(text).says(Settings::ignores_peers);
        assert_eq!(ignores("legacy-peer-deps=${X?}"), Says::ByVersion);
    }

    /// A version of npm fails with each of these, and mostly all. Each was tried with npm 10.9.11,
    /// 11.21.3 and 12.2.3.
    #[test]
    fn a_value_that_npm_cannot_use_is_unclear() {
        let is_unclear = |text: &str| {
            let is_unclear = Npm::of(Engines::default(), Npmrc::Text(text)).is_unclear();
            assert_eq!(
                is_unclear,
                Npm::of(Engines::default(), Npmrc::Text(text)).has_extension_file()
            );
            is_unclear
        };
        for text in [
            "cache=false",
            "cache=null",
            "cache=true",
            "cache",
            "cache[]=x",
            "cache=x\ncache=false",
            "prefix=null",
            "prefix=false",
            "prefix=true",
            "prefix[]=x",
            "user-agent=null",
            "cafile=true",
            "logs-dir=true",
            "registry=true",
            "registry=null",
            "registry=",
            "registry=x",
            "registry",
            "registry=registry.npmjs.org/",
            // Without the variable, and for npm 10 always.
            "registry=${X?}",
            "_auth=x",
            "_authToken=${X}",
            "_password=x",
            "username=x",
            "cache=false\nprefix=x\nregistry=https://registry.npmjs.org/",
            // Nothing is no file, also when the variable is not there.
            "cafile=",
            "cafile=${X?}",
            "cafile=\"${X?}\"",
            "cafile='${X?}'",
            "cafile= \"${X?}\" ",
            // npm 10 takes the text for the address.
            "https-proxy=${X?}",
            "https-proxy=\"${X?}\"",
            "https-proxy='${X?}'",
            "https-proxy=x",
            "https-proxy=http://",
            "https-proxy=http://a b",
            "https-proxy=ftp://x",
            "proxy=${X?}",
            "proxy=true",
            "before=",
            "before=${X?}",
            "before=x",
            "before=true",
            "before",
            "before=2020-13-01",
            "before=2020-01-32",
            "before=2020-01-01T25:00:00Z",
            "before=2020-01-01T00:00:00Zx",
            "before=2020-01-01T10:00+99:00",
            // Something that JavaScript reads as a date, in one way or another.
            "before=Jan 1 2020",
            "loglevel=",
            "loglevel=${X?}",
            "loglevel=null",
            "loglevel=undefined",
            "loglevel=Info",
            "loglevel=timing",
            "loglevel[]=info",
            "lockfile-version=",
            "lockfile-version=${X?}",
            "lockfile-version=4",
            "lockfile-version=false",
            "lockfile-version=0x2",
            "searchexclude=null",
            "searchexclude=false",
            // For npm 11 and 12.
            "min-release-age=1d",
            "min-release-age=undefined",
            // Numbers for Rust, and none for JavaScript.
            "min-release-age=inf",
            "min-release-age=+inf",
            "min-release-age=infinity",
            "min-release-age=nan",
            "min-release-age=NaN",
            "min-release-age=0x",
            "min-release-age=Infinity",
            "min-release-age=1e999",
            "min-release-age-exclude=true",
        ] {
            assert!(is_unclear(text), "{text:?}");
        }
        for text in [
            "cache=x",
            "cache=",
            "cache=undefined",
            "cache=/tmp/x",
            "cache=${X}",
            "cache=${X?}",
            "cache=false\ncache=x",
            "prefix=x",
            "prefix=null\nprefix=x",
            "user-agent=x",
            "cafile=null",
            "cafile=x",
            "logs-dir=false",
            "registry=true\nregistry=https://registry.npmjs.org/",
            "registry=${X}",
            "_auth=",
            "_authToken=false",
            "//registry.npmjs.org/:_authToken=x",
            "@s:registry=true",
            "cafile=${X}",
            "cafile=\"${X}\"",
            "cafile=\"${X?}/a\"",
            "https-proxy=",
            "https-proxy=null",
            "https-proxy=${X}",
            "https-proxy=HTTP://127.0.0.1:9",
            "proxy=https://x",
            "proxy=x\nproxy=false",
            "noproxy=true",
            "before=null",
            "before=undefined",
            "before=${X}",
            "before=2020-01-01",
            "before=\"2020-01-01\"",
            "before=2020-01-01T10:59:59.123Z",
            "before=2020-01-01T10:59+02:00",
            "loglevel=silent",
            "loglevel=\"http\"",
            "loglevel=x\nloglevel=info",
            "lockfile-version=3",
            "lockfile-version=02",
            "lockfile-version=null",
            "searchexclude=",
            "searchexclude=x",
            "min-release-age=",
            "min-release-age=7",
            "min-release-age=-1",
            "min-release-age=1e3",
            "min-release-age=.5",
            "min-release-age=0x10",
            "min-release-age-exclude=x",
        ] {
            assert!(!is_unclear(text), "{text:?}");
        }
    }

    #[test]
    fn peers_and_copies_of_folders_go_by_yes_and_no() {
        for key in ["legacy-peer-deps", "install-links"] {
            let of = |text: String| {
                let npm = Npm::of(Engines::default(), Npmrc::Text(&text));
                match key {
                    "install-links" => npm.settings.copies_folders(),
                    _ => npm.settings.ignores_peers(),
                }
            };
            for value in ["", "=", "=true", "=0", "=yes", "=${X}", "[]=false"] {
                assert!(of(format!("{key}{value}")), "{key}{value}");
            }
            for value in ["=false", "=null", "=undefined", "=true\nx=1\n"] {
                let text = format!("{key}{value}");
                assert_eq!(of(text), value.starts_with("=true"), "{key}{value}");
            }
            assert!(!of(format!("{key}=true\n{key}=false")));
            // npm reads a name with `_` only in the environment.
            assert!(!of(key.replace('-', "_")));
            assert!(!of(String::new()));
        }
    }

    #[test]
    fn strict_settings_make_a_version_of_npm_refuse() {
        let is_strict = |text: &str, engines: &str, has_scripts: bool| {
            let engines = serde_json::from_str(engines).unwrap();
            Npm::of(Engines::of(&engines), Npmrc::Text(text)).is_strict(has_scripts)
        };
        let older = r#"{"devEngines":{"packageManager":{"name":"npm","version":"<12"}}}"#;
        for (text, scripts, by_any, by_older) in [
            ("", true, false, false),
            ("strict-allow-scripts=true", true, true, true),
            ("strict-allow-scripts", true, true, true),
            ("strict-allow-scripts=true", false, false, false),
            ("strict-allow-scripts=false", true, false, false),
            ("strict-npmrc=true", false, true, false),
            // npm takes any other text for yes, and the environment is not
            // known.
            ("strict-allow-scripts=yes", true, true, true),
            ("strict-allow-scripts=${X}", true, true, true),
            ("strict-npmrc=yes", false, true, false),
            ("strict-npmrc=${X}", false, true, false),
            ("strict-npmrc=false", false, false, false),
            ("strict-allow-scripts=null", true, false, false),
            ("strict-allow-scripts=undefined", true, false, false),
            ("strict-npmrc=null", false, false, false),
            ("strict-npmrc=undefined", false, false, false),
        ] {
            assert_eq!(is_strict(text, "{}", scripts), by_any, "{text}");
            assert_eq!(is_strict(text, older, scripts), by_older, "{text}");
        }
    }

    /// What JavaScript's `URL` changes before npm compares it is not known to be
    /// in the registry.
    #[test]
    fn an_address_that_is_not_plain_is_in_no_registry() {
        let is_in = |npmrc: &str, address: &str| {
            Npm::of(Engines::default(), Npmrc::Text(npmrc)).fetches(Fetched {
                address,
                name: "a",
                by_range: true,
                by_root: false,
            })
        };
        let other = "registry=https://other.example/npm/";
        for address in [
            "https://other.example/npm/a/-/a-1.0.0.tgz",
            "https://u:p@other.example/npm/a..b/a-1.0.0.tgz",
        ] {
            assert!(is_in(other, address), "{address}");
        }
        for address in [
            "https://other.example/npm/../a/-/a-1.0.0.tgz",
            "https://other.example/npm/%2e%2E/a/-/a-1.0.0.tgz",
            "https://other.example/npm/./a/-/a-1.0.0.tgz",
            "https://other.example/npm/x\\..\\..\\a-1.0.0.tgz",
            "https://m.example\\@other.example/npm/a-1.0.0.tgz",
            "https://other.example/npm/\ta-1.0.0.tgz",
            "https://other.example:/npm/a-1.0.0.tgz",
            // The folder itself.
            "https://other.example/npm",
        ] {
            assert!(!is_in(other, address), "{address}");
        }
        let above = "registry=https://h.example/x/..";
        assert!(!is_in(above, "https://h.example/x/../a.tgz"));
        assert!(!is_in(
            "registry=https://h%2eexample/",
            "https://h%2eexample/a.tgz"
        ));
        assert!(!is_in("registry=https:///npm/", "https:///npm/a.tgz"));
        for host in ["h.example:", "h.example:x"] {
            let registry = format!("registry=https://{host}/");
            assert!(
                !is_in(&registry, &format!("https://{host}/a.tgz")),
                "{host}"
            );
        }
    }

    /// The host of a repository can be asked for it in two ways, and both have
    /// to be allowed.
    #[test]
    fn what_can_be_fetched_in_two_ways_needs_both() {
        let of = |npmrc: &str| {
            Npm::of(Engines::default(), Npmrc::Text(npmrc)).fetches(Fetched {
                address: "https://github.com/o/r",
                name: "r",
                by_range: false,
                by_root: false,
            })
        };
        assert!(!of("allow-git=all"));
        assert!(!of("allow-remote=all"));
        assert!(of("allow-git=all\nallow-remote=all"));
    }

    #[test]
    fn an_npmrc_is_read_as_npm_does() {
        for (text, allow) in [
            ("allow-git=all", Some(Allow::All)),
            (" allow-git = \"all\" ", Some(Allow::All)),
            ("'allow-git'='all'", Some(Allow::All)),
            ("allow-git=all ; why", Some(Allow::All)),
            ("allow-git=all # why\r\n", Some(Allow::All)),
            ("allow-git=root", Some(Allow::Root)),
            ("allow-git=none\nallow-git=all", Some(Allow::All)),
            ("allow-git=all\nallow-git=none", Some(Allow::None)),
            ("allow-git=${GIT}", Some(Allow::None)),
            ("allow-git", Some(Allow::None)),
            ("# allow-git=all", None),
            ("; allow-git=all", None),
            ("allow_git=all", None),
            ("Allow-Git=all", None),
            ("allow-git : all", None),
        ] {
            assert_eq!(
                Settings::read(text, Optional::Set).allow_git,
                allow,
                "{text}"
            );
        }
        for (text, has) in [
            ("extension-file=x.cjs", true),
            ("extension-file=", true),
            ("extension-file", true),
            ("extension-file=null", false),
            ("extension-file=false", false),
            ("", false),
        ] {
            assert_eq!(
                Settings::read(text, Optional::Set).extension_file,
                has,
                "{text}"
            );
        }
    }

    /// What npm 12 fetches of a package that is asked for by a range.
    #[test]
    fn an_address_has_to_be_in_the_registry_in_use() {
        let npmjs = "https://registry.npmjs.org/@s/a/-/a-1.0.0.tgz";
        let other = "https://other.example/npm/@s/a/-/a-1.0.0.tgz";
        for (npmrc, address, fetched) in [
            ("", npmjs, true),
            ("", "http://registry.npmjs.org/@s/a/-/a-1.0.0.tgz", true),
            ("", other, false),
            ("registry=https://other.example/npm/", other, true),
            ("registry=https://other.example/npm", other, true),
            ("registry=https://user@OTHER.example/", other, true),
            ("registry=https://other.example/n", other, false),
            // The port that the scheme has by itself.
            ("registry=https://other.example:443/npm/", other, true),
            ("registry=https://other.example:0443/npm/", other, true),
            ("registry=https://other.example:80/npm/", other, false),
            ("registry=https://other.example:4430/npm/", other, false),
            ("registry=http://other.example:443/npm/", other, false),
            ("@s:registry=https://other.example:443/npm/", other, true),
            (
                "registry=https://other.example/npm/",
                "https://other.example:443/npm/@s/a/-/a-1.0.0.tgz",
                true,
            ),
            (
                "registry=http://other.example/npm/",
                "http://other.example:80/npm/@s/a/-/a-1.0.0.tgz",
                true,
            ),
            (
                "",
                "https://registry.npmjs.org:443/@s/a/-/a-1.0.0.tgz",
                true,
            ),
            ("registry=http://other.example/npm/", other, false),
            ("registry=https://other.example/npm/", npmjs, true),
            ("registry=${REGISTRY}", npmjs, true),
            ("registry=${REGISTRY}", other, false),
            ("@s:registry=https://other.example/npm/", other, true),
            ("@s:registry=https://other.example/npm/", npmjs, false),
            ("@s:registry=https://registry.npmjs.org", npmjs, true),
            ("@t:registry=https://other.example/npm/", npmjs, true),
            ("@t:registry=https://other.example/npm/", other, false),
            ("replace-registry-host=always", other, true),
            ("replace-registry-host=other.example", other, true),
            // npm compares it with a host in lower case.
            ("replace-registry-host=OTHER.example", other, false),
            // The registry in use takes the place of npm's own one, and the
            // address is then held to that of the scope.
            (
                "registry=https://m.example/npm/\n@s:registry=https://m.example/npm/",
                npmjs,
                true,
            ),
            (
                "registry=https://m.example/npm/\n@s:registry=https://m.example/",
                npmjs,
                true,
            ),
            (
                "registry=https://m.example/npm/\n@s:registry=https://m.example/own/",
                npmjs,
                false,
            ),
            (
                "registry=https://m.example/npm/\n@s:registry=https://o.example/npm/",
                npmjs,
                false,
            ),
            ("replace-registry-host=never", other, false),
            ("replace-registry-host=never", npmjs, true),
            ("allow-remote=all", other, true),
            ("allow-git=all", other, false),
        ] {
            let of = |by_range| {
                Npm::of(Engines::default(), Npmrc::Text(npmrc)).fetches(Fetched {
                    address,
                    name: "@s/a",
                    by_range,
                    by_root: false,
                })
            };
            assert_eq!(of(true), fetched, "{npmrc} {address}");
            // Asked for by its address it is from no registry.
            assert_eq!(of(false), npmrc == "allow-remote=all", "{npmrc} {address}");
        }
    }

    #[test]
    fn an_address_is_fetched_as_npm_reads_it() {
        let long = format!("https://h.example/{}", "a".repeat(MAX_ADDRESS));
        for (address, way) in [
            (&long[..], Way::Either),
            ("HTTPS://host.example/o/r.tgz", Way::Either),
            ("https://host.example/o/../r.tgz", Way::Either),
            ("host.example\\o:r", Way::Either),
            ("git+ssh://git@github.com/o/r.git#0123", Way::Git),
            ("git+https://host.example/o/r.git", Way::Git),
            ("git@host.example:o/r.git", Way::Git),
            ("github:o/r", Way::Git),
            ("https://github.com/o/r", Way::Either),
            ("https://github.com:443/o/r", Way::Either),
            ("https://github.com/o/r/tree/main", Way::Either),
            ("https://github.com/o/r/archive/x.tar.gz", Way::Remote),
            (
                "https://github.com/o/r/releases/download/v1/a.tgz",
                Way::Remote,
            ),
            ("https://codeload.github.com/o/r/tar.gz/x", Way::Remote),
            ("https://gitlab.com/o/r", Way::Either),
            ("https://host.example/o/r.git", Way::Remote),
        ] {
            assert_eq!(Way::of(address), way, "{address}");
        }
    }
}
