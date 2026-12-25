//! Which entries of a `package-lock.json` the modules of a snapshot start
//! from, and whether what is declared still agrees with it.
//!
//! # What must hold for `read`
//!
//! The lockfile is one tree for all packages of the repository that it holds.
//! A change in one of them can add a package below another one, or move it to
//! another version. So `npm ci` accepts a lockfile for all of them or for none.
//! It takes the `package.json` files of the repository as they are now, follows
//! every dependency from one entry to the next, and refuses the file if it has
//! to put something in place. These are the conditions that npm 10, 11 and 12 check
//! for that. A module is read only if **each** was checked and holds:
//!
//! 1. The file has version 2 or 3. All of its entries were read, and each link
//!    leads to one ([`Join::is_whole`]).
//! 2. It is known which packages are members, and every `package.json` that has
//!    a say was read in full: that of the project, of each member, and of each
//!    folder that a `file:` address leads to, also outside the project and
//!    through others ([`Join::package`], [`Join::edges`]).
//! 3. The name of each member is linked to its folder in the `node_modules` of
//!    the project ([`Join::place`]).
//! 4. The entry of each of these packages repeats what the package declares, all
//!    of it and nothing else. A range can have changed if the version that is
//!    there is in the new one too ([`listed`]).
//! 5. Whatever a package needs has an entry where Node looks for it: its
//!    dependencies, optional ones and peers that are not optional, and those for
//!    development of a package of the repository. If one is missing for anyone,
//!    npm refuses the file for all ([`Join::is_whole`], [`Join::best`]). It
//!    passes over what a package brings along, and over what a folder outside
//!    the project needs: whoever reaches such a gap is not read.
//! 6. Each has the version that is asked for, or is from the address or the
//!    folder that is asked for, whoever asks ([`Join::edges`], [`on_member`]).
//! 7. No peer is in the folder of the package that asks for it, unless that
//!    brought it along ([`Join::edges`]).
//! 8. The `overrides` of the project agree with all that, and none is for what a
//!    package of the repository asks for with another text, or for a folder that
//!    one below the project asks for by its path ([`Join::overrules`],
//!    [`Join::rules`]).
//!
//! One more is not a reason to refuse for npm, which installs what is at the
//! address of an entry, whatever version that states:
//!
//! 9. No address names another package or version than its entry, and those of
//!    all that the module reaches name both ([`super::address`]).
//!
//!    Two packages do not have one checksum, and none has a checksum without an
//!    address: npm refuses the file if that is of another version. What came in
//!    the archive of another package has a name that is asked for.
//! 10. The project has nothing with which npm 12 changes packages, and the file
//!     has no mark of that: npm 12 refuses it then. No member that has
//!     `bundleDependencies` has a copy in its own folder: `npm ci` leaves those
//!     out ([`Join::in_bundling_members`]).
//!
//! 11. Every version of npm reads the file and fetches what it has. npm 12 does
//!     not read `npm-shrinkwrap.json`, and by default refuses what is from git or
//!     from an address outside the registry in use ([`Join::fetched`],
//!     [`super::config`]). This one has a reason of its own.
//!
//! And two that `npm ci` does not check, but without which the list changes when
//! npm locks again:
//!
//! 12. The module reaches nothing that is there for optional peers alone or is
//!     marked as `extraneous`. npm 11 drops such a copy and npm 10 keeps it. Who
//!     does not reach it keeps its packages ([`Join::for_optional_peers`]).
//! 13. Something leads to every entry ([`Join::reached`]).
//!
//! Whatever is not checked, or not surely understood, gives `partial` with the
//! reason `declaration_not_compared`. Only a module that declares nothing is
//! read whatever the others say: it has nothing indirect.
//!
//! What can decide on the content, by npm's documentation:
//!
//! | Declared | |
//! |---|---|
//! | `dependencies`, `devDependencies`, `optionalDependencies` | compared |
//! | `peerDependencies` | compared; partial if one is not installed: only some versions of npm do that, and it can be told not to |
//! | `peerDependenciesMeta` | compared |
//! | a peer, of any package, that is installed in a version it does not ask for | partial |
//! | a peer, of any package that is not of the repository, that is installed in the folder of who asks for it | partial: npm accepts none there, but writes it if it was told to leave peers alone |
//! | a package that is there for optional peers alone, or for what those brought in; one that is marked as `extraneous` | partial for the modules that reach it: npm 11 takes some of them away that npm 10 keeps |
//! | an optional peer, of any package, that is not installed, while another package needs one of that name that is not there either | partial for the modules that reach who states it: npm can add it once it finds one |
//! | a peer, of any package, that has to be there and is not installed | partial. Version 1 does not state peers, so a module that reaches a package through it is partial at best |
//! | a package that the lockfile lacks or that was skipped, and another one needs | partial for all: npm refuses the lockfile. The modules that reach who needs it say that it is missing. Also what a folder outside the project needs, for its development too: npm leaves that out and accepts the lockfile, so it is partial only for who reaches the folder |
//! | an optional dependency, of any package, that has no entry | partial for all: npm 11 refuses the lockfile. The modules that reach who states it say so: npm lists one for every platform, and can lose it |
//! | an optional dependency of a package of the repository that has no entry | partial: npm leaves it out if no version fits |
//! | a version that is not what a package asks for | partial, and out of date if the project or a member needs it: npm keeps what an override left that is gone. A copy in the folder of a member is out of date only if one further up does not fit either: npm can keep it otherwise, however often it locks. Not out of date if the address of the package has another version in it: then the version was changed by hand, and npm goes by the address. The same for what that package names in its `bundleDependencies` and what is below a package with a lockfile of its own: `npm ls` calls it invalid, but for a peer in the folder of who asks for it. What a package brings along has to be below it |
//! | a package that nothing leads to, from any package of the repository | partial: it is not known who needs it. In version 1 it can be a peer |
//! | a range, `npm:name@range` | compared with the version locked, as npm reads it ([`super::semver`]). Only `*` and an empty text take a pre-release that they do not name |
//! | a tag | compared by its text, if npm surely takes it for one; partial for version 1, which does not repeat it, and if it leads to a git repository or to a package of the repository |
//! | a git or `https:` address | compared by its text, and with where the package that it leads to is from |
//! | a package from an address, that another one asks for by a range | its version is compared; partial if it is not known, as in version 1 |
//! | an address of a registry package (`resolved`) with another name or version than the entry | partial for all, and the entries of the lockfile too: npm installs what is at the address. With the `integrity` of the version that is stated it refuses that, or installs the stated one if its cache has it |
//! | such an address in a form that is not known | partial for the modules that reach the package: nothing confirms the version |
//! | `integrity` | what it belongs to cannot be told without the archive. If it is wrong `npm ci` refuses the lockfile. So partial for all if an entry of a registry has one and no address, or if two packages have the same one. Beside an address of the version stated it is taken for right |
//! | a package that came in the archive of another one, under a name that nobody asks for | partial for the modules that reach it. That its version is another one than in the archive does not show |
//! | `packageExtensions`, `patchedDependencies`, `.npm-extension.cjs` and `.npm-extension.mjs` | npm 12 goes by them, and notes them in a lockfile of version 4, which is not read. It refuses versions 2 and 3 if the root has `packageExtensions`, whatever is in it, or one of the files, and if the root or a member has `patchedDependencies` with something in it: partial for all. The first and the files it ignores in a member. The same for the marks of these in a lockfile |
//! | `extension-file` in the `.npmrc` beside the lockfile | npm 12 refuses versions 2 and 3 then, whether the file is there or not: partial for all |
//! | `allow-git`, `allow-remote`, `registry`, `@scope:registry`, `replace-registry-host` in the same `.npmrc` | whether npm 12 fetches what is from git or from an address outside the registry: partial for all with a reason of its own if not |
//! | a `.npmrc` there that cannot be read (a link, too large, not UTF-8), or has a line that npm can take for something else | partial for all, as if it named an `extension-file` |
//! | `strict-allow-scripts` in it | npm 11 and 12 refuse a package with an install script that is not approved: partial for all with the same reason if any entry has such a script, approved or not. A folder that is asked for by its path counts by its own `package.json`, also for `prepare`, and for a `binding.gyp` that npm builds by itself |
//! | `omit`, `include`, `production`, `only`, `optional`, `also`, `dev` in it | npm installs less than the lockfile has: partial for all with a reason of its own if something is asked for in a way that is left out |
//! | `dry-run`, `package-lock-only`, `global`, `location`, `usage`, `workspaces`, `workspace` in it | npm installs nothing, or for a part of the workspace: partial for all with the same reason, also if npm 12 would not fetch a package |
//! | `legacy-peer-deps` in it | npm 11 and 12 leave out what is there for peers alone, and npm 10 does if the project has peers of its own, or with `install-links` a folder that it copies: partial for all if there is such a package, with that reason if every version leaves it out, and else with that for the versions of npm |
//! | `install-links` in it | npm copies a folder that is asked for by its path, without what it needs for its development. npm 11 and 12 keep the link of the lockfile, and install all, if the path starts with `./` or `../` and stays in the project. Partial for all if a folder has such a dependency: with that reason if every version copies it, and else with that for the versions of npm. The same if it needs another version than the project and the lockfile has that in the folder: `npm ci` refuses the lockfile for a copy, so it is not compared if every version makes one. And with the reason for the versions of npm if it asks for another folder, which npm 10 does not find from the copy |
//! | `${X?}` for one of these | npm 11 and 12 take it for a variable that need not be there, npm 10 for text: partial for all with the reason for the versions of npm if they do not install the same |
//! | a value with which a version of npm fails: `true`, `false` or `null` for `cache`, `prefix`, `user-agent`, `searchexclude` or `min-release-age-exclude`, `true` for `logs-dir`, `true` or nothing for `cafile`, a `loglevel` that is none, a `lockfile-version` other than 1 to 3, a `before` that is not written `2020-01-31` or so, a `min-release-age` that is no number, a `proxy` or `https-proxy` without `http://` or `https://`, a `registry` that is no address, an `_auth`, `_authToken`, `_password` or `username` that is not for one registry | partial for all |
//! | `strict-npmrc` in it | npm 12 refuses a setting that it does not know: partial for all with that reason |
//! | `npm-shrinkwrap.json` | npm 12 does not read it: partial for all with that reason, unless the same bytes are in a `package-lock.json` beside it |
//! | `devEngines.packageManager`, and `engines.npm` with `engine-strict` in `.npmrc` | if they leave out npm 12, what only that refuses does not count: see [`super::config`] |
//! | a folder that was a member or was asked for by its path, and is not any more | out of date, but partial if something still asks for its name, for then npm keeps it, or if it is marked as `extraneous`: npm 10 keeps that entry and npm 11 does not |
//! | `file:` to a folder | compared, and its own `package.json`; partial if that was not read or has changed, and for version 1 |
//! | `file:` to an archive, or a folder that was installed as a copy | partial: what it holds is not read |
//! | `workspaces` | compared: each member has to have an entry and a link under its name. Partial and not out of date for one that npm can have left out: in a folder that starts with a dot, beside a glob with `!`, or one that something can do without; and if a glob leads out of the project; also for a glob with `{`, `[`, `(` or a backslash that can name a package below, and if a member can be a symbolic link |
//! | a `package.json` above that was not read | partial: it can be the root |
//! | `overrides` of the root | one rule for a name and for all who ask for it: compared, whoever asks has to get what it says, else partial. What is installed in the folder of a member has to get what it asks for as well: npm 10 passes no override on to it |
//! | an override for what a package of the repository asks for itself, or for a member, with another text | partial: npm refuses it for the project |
//! | an override with the name of a folder that a package below the project asks for by its path, whatever it gives | partial: npm 11 then looks for that path from the project |
//! | any other rule for a name: more than one, below a package, for a range of versions (`x@1`), or one that gives another package or an address | which one is in force for whom is not worked out: read only if what is installed is what each of them says and what is asked for as well, else partial |
//! | an override with an empty text or `*`, or with rules for others only | gives nothing by itself, but takes a package out of a wider rule: counts as one of several |
//! | an override for a package that another one brings along, or that a package of the repository asks for itself or names in its `bundleDependencies`, or for a peer | npm can pass over it: read only if it agrees with both, else partial |
//! | an override that was taken away | seen by a version that is not in the range asked for: partial |
//! | `overrides` of another package, `resolutions` | npm does not read them |
//! | `name` | compared for members; a folder is found by its path |
//! | `version` | compared where another package of the repository asks for it; partial if one of a registry does |
//! | `bundleDependencies` of a package of the repository | does not decide on what a lockfile holds, but for `overrides`: see there. What is in the folder of a member that has some is partial for who reaches it: `npm ci` does not install that. A name that is in no section counts as declared for version 1 only |
//! | other `engines`, `os`, `cpu`, `devEngines` for the runtime | do not decide on what a lockfile holds |
//! | `packageManager`, `devEngines.packageManager` | another tool than npm: this lockfile is not in force |
//!
//! Nothing else in `.npmrc` counts. What a user, the environment or the command
//! line sets is not in the repository: npm can install less with that, so there
//! can be packages too many and none too few.

use std::cell::{OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::rc::Rc;

use super::super::join::{
    MISSING, NOT_COMPARED, Place, Ranges, STALE, before_comparing, leading_to,
};
use super::super::{LockModule, LockOccurrence, LockStart, StartKind, StartsReason, StartsState};
use super::address::Repository;
use super::config::{Fetched, Npm, Says, Settings};
use super::*;
use crate::globs::{UsedUp, Work};
use crate::js::{Spec, classify_spec, name_and_range, npm_alias};
use crate::model::ModuleIdx;
use crate::parser::{SourceFile, basename};

#[cfg(test)]
mod tests;

/// A package needs a peer, and there is none.
const NO_PEER: StartsState = StartsState::Partial(StartsReason::PeerNotInstalled);

/// A package is there, and nothing leads to it.
const NOT_REACHED: StartsState = StartsState::Partial(StartsReason::PackageNotReached);

/// An optional dependency has no entry.
const NO_OPTIONAL: StartsState = StartsState::Partial(StartsReason::OptionalNotRecorded);

/// The address of a package does not confirm its version.
const NOT_CONFIRMED: StartsState = StartsState::Partial(StartsReason::VersionNotConfirmed);

/// Some versions of npm install from the lockfile and others do not.
const BY_VERSION: StartsState = StartsState::Partial(StartsReason::DependsOnNpmVersion);

/// The project tells npm to install less than the lockfile has.
const OMITTED: StartsState = StartsState::Partial(StartsReason::OmittedBySettings);

/// The lockfile does not say which peers a package needs.
const NO_WORD_OF_PEERS: StartsState = StartsState::Partial(StartsReason::PeersNotRecorded);

/// One declaration of a `package.json`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Declared<'m> {
    /// The section, as an edge from a local package.
    pub(crate) kind: EdgeKind,
    /// The key, which can be an alias.
    pub(crate) name: &'m str,
    /// The range or address as written.
    pub(crate) spec: &'m str,
    /// Whether it is a peer that is marked as optional.
    pub(crate) optional_peer: bool,
}

/// A package of this repository.
#[derive(Debug, Clone)]
pub(crate) struct Package<'m> {
    /// Its folder, relative to that of the lockfile; `""` for the same.
    pub(crate) dir: String,
    pub(crate) name: Option<&'m str>,
    pub(crate) version: Option<&'m str>,
    /// Whether the manifest was read in full.
    pub(crate) in_full: bool,
    /// Whether it has `bundleDependencies`.
    pub(crate) bundles: bool,
    /// Whether it has something to run where it is installed from its folder.
    pub(crate) has_scripts: bool,
    pub(crate) declared: Vec<Declared<'m>>,
    /// What only `bundleDependencies` names. npm 6, which writes version 1
    /// files, takes it for declared; later versions do not install it.
    pub(crate) only_bundled: Vec<Declared<'m>>,
}

impl Package<'_> {
    /// Its name. One without goes by that of its folder.
    fn called(&self) -> &str {
        self.name.unwrap_or_else(|| name_of(&self.dir))
    }
}

/// The name that npm gives to a package without one: that of its folder, with
/// the scope if that is a folder too.
fn name_of(dir: &str) -> &str {
    let above = dir.rsplit_once('/').map_or("", |(above, _)| above);
    match above.rsplit('/').next() {
        Some(scope) if scope.starts_with('@') => &dir[above.len() - scope.len()..],
        _ => basename(dir),
    }
}

/// A module that a lockfile is in force for: the project in its folder or a
/// member of that workspace.
#[derive(Debug)]
pub(crate) struct Manifest<'m> {
    pub(crate) module: ModuleIdx,
    pub(crate) package: Package<'m>,
    /// Whether it is sure that this lockfile is the one in force.
    pub(crate) in_force: bool,
}

/// One rule of `overrides`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Override {
    /// The name asked for.
    pub(crate) name: String,
    pub(crate) gives: Gives,
    /// Whether it is for all who ask for the name.
    pub(crate) for_all: bool,
    /// The name of the package below which it holds, if there is one.
    pub(crate) below: Option<Rc<str>>,
}

/// What a rule gives instead of what is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gives {
    /// Nothing else: what is asked for stays.
    Nothing,
    Unclear,
    /// This range or address. Many rules can share one text, and many can
    /// stand below one package.
    Text(Rc<str>),
}

/// What else decides on what a lockfile holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rest<'m> {
    pub(crate) overrides: &'m [Override],
    /// Whether the members of the workspace are known.
    pub(crate) members_known: bool,
    /// Whether the project has `packageExtensions`, `patchedDependencies` or a
    /// `.npm-extension` file, which npm 12 goes by and older versions do not
    /// know. npm 12 has a version of the lockfile of its own for that, and
    /// refuses the ones that are read here.
    pub(crate) is_changed: bool,
    /// Whether npm 12 does not read this file, and older versions do.
    pub(crate) only_older: bool,
    /// What the project says of the npm that installs it.
    pub(crate) npm: &'m Npm<'m>,
    /// The steps that all lockfiles of a snapshot share. Comparing the
    /// overrides takes some.
    pub(crate) work: &'m RefCell<Work>,
}

/// Read a lockfile and join it with the modules it is in force for. `other`
/// gives the package in another folder, relative to that of the lockfile;
/// `None` if there is none that was read.
pub(crate) fn occurrence<'m>(
    file: &SourceFile,
    manifests: &[Manifest<'m>],
    rest: Rest<'m>,
    other: impl Fn(&str) -> Option<Package<'m>>,
    limits: &Limits,
    caps: &LockCaps,
) -> LockOccurrence {
    let (graph, modules) = read_beside(&file.bytes, limits, caps, |graph, beside| {
        let Some(beside) = beside else {
            return manifests.iter().map(not_read).collect();
        };
        let mut packages: Vec<Package<'m>> = manifests.iter().map(|m| m.package.clone()).collect();
        let known: HashSet<&str> = packages.iter().map(|p| p.dir.as_str()).collect();
        let mut keys: Vec<&str> = beside.own.values().map(|o| o.key).collect();
        keys.sort_unstable();
        keys.retain(|k| !known.contains(k));
        let is_changed = rest.is_changed || beside.is_changed;
        let mut state = match rest.members_known && !is_changed {
            true => StartsState::Read,
            false => NOT_COMPARED,
        };
        if rest.only_older && rest.npm.says(Settings::shows_usage) != Says::Yes {
            state = state.first(BY_VERSION);
        }
        // Of one that was not read, [`Join::edges`] says so.
        packages.extend(keys.into_iter().filter_map(other));
        if beside.written.is_some() {
            for p in &mut packages {
                p.declared.append(&mut p.only_bundled);
            }
        }
        let declared: usize = packages.iter().map(|p| p.declared.len()).sum();
        let size = declared + graph.entries.len() + beside.asked.len();
        let entries: Vec<Option<u32>> = packages.iter().map(|p| entry(beside, p)).collect();
        let by_entry = entries.iter().zip(&packages);
        let paths = |p: &Package<'_>| -> Vec<String> {
            let declared = p.declared.iter();
            declared
                .filter_map(|d| match asked_by(d.spec) {
                    Spec::Path(_, path) => Some(led_to(&p.dir, path)),
                    _ => None,
                })
                .collect()
        };
        let in_workspace = |i: usize| i < manifests.len();
        let members = by_entry.enumerate();
        let members = members.filter_map(|(i, (n, p))| Some(((*n)?, (p, in_workspace(i)))));
        let mut join = Join {
            graph,
            members: members.collect(),
            linked: packages.iter().flat_map(paths).collect(),
            doubts: Doubts::of(beside, &packages),
            needed: OnceCell::new(),
            entries,
            packages: &packages,
            beside,
            ranges: Ranges::new(Ecosystem::Npm, size, caps),
            caps,
        };
        let mut found: Vec<LockModule> = Vec::new();
        for (i, p) in packages.iter().enumerate() {
            let m = manifests.get(i);
            let mut module = join.package(i, m.map_or(ModuleIdx(0), |m| m.module));
            if m.is_some_and(|m| !m.in_force) {
                // It may be a member or not.
                state = state.first(NOT_COMPARED);
                found.push(module);
                continue;
            }
            let is_folder = i >= manifests.len();
            let placed = join.place(i, !is_folder, rest.members_known);
            if module.state == StartsState::NoOwnEntry && placed == NOT_COMPARED {
                module.state = NOT_COMPARED;
            }
            state = state.first(match module.state {
                // It says nothing of a package in another folder.
                _ if !p.dir.is_empty() && join.beside.written.is_some() => NOT_COMPARED,
                StartsState::Read => StartsState::Read,
                // Whether npm goes by what is in such a folder now depends on
                // more than the lockfile.
                StartsState::Partial(StartsReason::StaleLockfile) if is_folder => NOT_COMPARED,
                StartsState::NoOwnEntry | StartsState::Partial(StartsReason::StaleLockfile) => {
                    STALE
                }
                NO_PEER => NO_PEER,
                // Whoever reaches that says so: see [`Join::best`]. All others
                // go by [`Join::is_whole`].
                MISSING => StartsState::Read,
                _ => NOT_COMPARED,
            });
            state = state.first(placed);
            if m.is_some() {
                found.push(module);
            }
        }
        // npm can refuse the whole file for that: the checksum of one of the two
        // is there, and which one npm has seen decides.
        let addresses = &join.beside.addresses;
        let is_another = addresses.iter().any(|a| a.tells == Tells::Another);
        if is_another || join.beside.has_wrong_checksum || join.beside.has_lone_checksum {
            state = state.first(NOT_CONFIRMED);
        }
        state = state.first(join.edges(rest));
        // npm looks into the folder, whatever the lockfile says of it. What a
        // member runs needs nobody's leave.
        join.beside.has_scripts |= packages[manifests.len()..].iter().any(|p| p.has_scripts);
        state = state.first(join.fetched(rest.npm));
        let folders = &packages[manifests.len()..];
        let has_members = manifests.iter().any(|m| !m.package.dir.is_empty());
        let starts = found.iter().flat_map(|m| &m.starts);
        // What every version leaves out goes before what some do.
        state = state.first(match join.omitted(rest.npm, has_members) {
            OMITTED => OMITTED,
            by_version_or_read => by_version_or_read
                .first(join.copied(rest.npm, manifests.len()))
                .first(join.without_peers(rest.npm, !folders.is_empty(), starts.clone())),
        });
        state = state.first(join.reached(starts.map(|s| s.entry).collect()));
        let best = join.best();
        let is_whole = join.is_whole();
        for ((out, m), p) in found.iter_mut().zip(manifests).zip(&packages) {
            if !m.in_force {
                out.state = before_comparing(m.package.in_full, false, true).first(NOT_COMPARED);
                out.starts.clear();
            } else if !p.declared.is_empty() {
                let own = out.starts.iter().map(|s| best[s.entry as usize]);
                out.state = own.fold(out.state.first(state), StartsState::first);
                if matches!(out.state, StartsState::Read | BY_VERSION | OMITTED) && !is_whole {
                    out.state = NOT_COMPARED;
                }
            }
        }
        found
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
}

/// A module of a lockfile whose entries were not read.
fn not_read(m: &Manifest<'_>) -> LockModule {
    // The version of the file is not known.
    let declares = !(m.package.declared.is_empty() && m.package.only_bundled.is_empty());
    let state = before_comparing(m.package.in_full, declares, false);
    LockModule {
        module: m.module,
        state: match m.in_force {
            true => state,
            false => state.first(NOT_COMPARED),
        },
        starts: Vec::new(),
    }
}

/// The entry of a package of this repository.
fn entry(beside: &Beside<'_>, p: &Package<'_>) -> Option<u32> {
    match beside.places.slot(beside.places.find(&p.dir)?) {
        Slot::Entry(n) => Some(n),
        _ => None,
    }
}

struct Join<'t, 'b> {
    graph: &'t LockGraph,
    beside: &'t mut Beside<'b>,
    /// All packages of this repository that the lockfile holds or should.
    packages: &'t [Package<'t>],
    /// The entry of each.
    entries: Vec<Option<u32>>,
    /// The packages by their entry.
    members: Members<'t>,
    /// The folders that a declaration leads to by their path, relative to
    /// that of the lockfile.
    linked: HashSet<String>,
    doubts: Doubts<'t>,
    /// For each entry whether [`Join::is_needed`], once that was asked.
    needed: OnceCell<Vec<bool>>,
    ranges: Ranges<'t>,
    caps: &'t LockCaps,
}

/// What tells that npm can count other folders as members than we do, or have
/// left one out: see [`Join::can_be_left_out`].
struct Doubts<'t> {
    /// Whether the project's globs leave a folder out, as the lockfile has
    /// them.
    leaves_out: bool,
    /// Whether they name a folder outside the project, which we count for none.
    lead_outside: bool,
    /// What a package of the repository asks for and can do without.
    names: HashSet<&'t str>,
    folders: HashSet<String>,
}

impl<'t> Doubts<'t> {
    fn of(beside: &Beside<'_>, packages: &'t [Package<'t>]) -> Self {
        let root = beside.own.get(&ROOT).map(|root| root.fields);
        let globs = match root.and_then(|root| root.get("workspaces")) {
            Some(Value::Object(o)) => o.get("packages"),
            globs => globs,
        };
        let has = |start: &str| match globs {
            Some(Value::Texts(globs)) => globs.iter().any(|g| g.starts_with(start)),
            _ => false,
        };
        let mut out = Doubts {
            leaves_out: has("!"),
            lead_outside: has("../"),
            names: HashSet::new(),
            folders: HashSet::new(),
        };
        for p in packages {
            for d in p.declared.iter().filter(|d| d.kind == EdgeKind::Optional) {
                match asked_by(d.spec) {
                    Spec::Path(_, path) => {
                        out.folders.insert(led_to(&p.dir, path));
                    }
                    _ => {
                        out.names.insert(d.name);
                    }
                }
            }
        }
        out
    }
}

/// The packages of this repository by their entry in the lockfile, as their
/// own manifests are now, and whether each is the root or in its workspace.
type Members<'m> = HashMap<u32, (&'m Package<'m>, bool)>;

impl<'t, 'b> Join<'t, 'b> {
    /// What package `i` says by itself.
    fn package(&mut self, i: usize, module: ModuleIdx) -> LockModule {
        let p = &self.packages[i];
        let mut out = LockModule {
            module,
            state: before_comparing(p.in_full, !p.declared.is_empty(), true),
            starts: Vec::new(),
        };
        let (graph, ranges, caps) = (self.graph, &mut self.ranges, self.caps);
        if self.beside.written.is_some() {
            nested(p, graph, self.beside, ranges, caps, &mut out);
        } else {
            listed(p, graph, self.beside, &self.members, ranges, caps, &mut out);
        }
        out
    }

    /// Whether package `i` is where the lockfile has it, under its name.
    fn place(&self, i: usize, is_module: bool, members_known: bool) -> StartsState {
        let p = &self.packages[i];
        if self.beside.written.is_some() || p.dir.is_empty() {
            return StartsState::Read;
        }
        let name = p.called();
        let Some(n) = self.entries[i] else {
            // A new member, which can take the place of another package.
            return if self.can_be_left_out(p) {
                NOT_COMPARED
            } else {
                STALE
            };
        };
        if !is_module && members_known && !self.linked.contains(&p.dir) {
            // A folder that was a member or was asked for by its path, and is
            // not any more. npm keeps it for whoever asks for its name, and npm
            // 10 leaves one behind that nothing needs, with a mark.
            let is_kept = self.beside.extraneous.contains(&n)
                || (self.doubts.lead_outside && is_outside(&p.dir))
                || self.is_needed(n);
            return if is_kept { NOT_COMPARED } else { STALE };
        }
        if !is_module {
            // A folder is found by its path, whatever its name.
            return StartsState::Read;
        }
        let entry = self.graph.entries.get(n as usize);
        let locked = entry.map_or("", |e| e.name.as_str());
        let locked = if locked.is_empty() {
            name_of(&p.dir)
        } else {
            locked
        };
        if normalize_name(Ecosystem::Npm, name) != normalize_name(Ecosystem::Npm, locked) {
            return STALE;
        }
        // The project asks for each member by its folder. That is not one of
        // the edges, so the link is looked at here. A folder that something
        // asks for by its path has an entry also if npm counts it for none.
        let places = &self.beside.places;
        let link = places.find(&format!("node_modules/{name}"));
        match link.map(|link| places.slot(link)) {
            Some(Slot::Entry(to)) if to == n => StartsState::Read,
            _ if self.can_be_left_out(p) => NOT_COMPARED,
            _ => STALE,
        }
    }

    /// Whether npm can have left a member out of the lockfile, so that there
    /// is nothing to bring up to date. Its globs do not lead to a folder that
    /// starts with a dot, and what one with `!` leaves out is left out also if
    /// a later one names it, where we count it. An entry that was not read and
    /// a member that something can do without say nothing either.
    fn can_be_left_out(&self, p: &Package<'_>) -> bool {
        let places = &self.beside.places;
        let is_skipped = places
            .find(&p.dir)
            .is_some_and(|f| matches!(places.slot(f), Slot::Skipped | Slot::BrokenLink));
        let is_hidden = p
            .dir
            .split('/')
            .any(|part| part.starts_with('.') && part != "..");
        is_skipped
            || is_hidden
            || self.doubts.leaves_out
            || self.doubts.folders.contains(&p.dir)
            || self.doubts.names.contains(p.called())
    }

    /// Whether the project or a member leads to an entry, by whatever kind of
    /// dependency.
    fn is_needed(&self, n: u32) -> bool {
        let needed = self.needed.get_or_init(|| {
            let edges = self.graph.edges.iter().map(|e| (e.child, e.parent));
            let own = self.members.iter().filter(|(_, (_, is_in))| *is_in);
            leading_to(self.graph.entries.len(), edges, own.map(|(n, _)| *n))
        });
        needed[n as usize]
    }

    /// Whether each entry is one that a module leads to: `starts` are where
    /// they start. One that none leads to is there for a reason that the
    /// lockfile does not state, so whoever needs it lacks it. A folder that is
    /// no module is reached by its path, or it is not compared.
    fn reached(&self, starts: Vec<u32>) -> StartsState {
        if self.graph.status().edges_state() == LockState::NotRead {
            // The lockfile's own row says that nothing is known.
            return StartsState::Read;
        }
        // The other way round: from those that are needed to who needs them.
        let edges = self.graph.edges.iter().map(|e| (e.child, e.parent));
        let found = leading_to(self.graph.entries.len(), edges, starts);
        match found.iter().all(|f| *f) {
            true => StartsState::Read,
            false => NOT_REACHED,
        }
    }

    /// Whether the lockfile has all that npm looks for in it, whoever needs it.
    /// If not, npm refuses the file for all that share it, and what it adds
    /// can move what the others get. A module that reaches the gap says what is
    /// missing: see [`Join::best`].
    fn is_whole(&self) -> bool {
        self.graph.skipped == 0 && !self.beside.is_refused
    }

    /// The best state of a module that starts at each entry, by what the
    /// lockfile lacks or does not say of all that is reached from there.
    fn best(&self) -> Vec<StartsState> {
        let n = self.graph.entries.len();
        let of_all = if self.graph.status().edges_state() == LockState::NotRead || self.beside.lost
        {
            NOT_COMPARED
        } else if self.beside.written.is_some() {
            NO_WORD_OF_PEERS
        } else {
            StartsState::Read
        };
        let mut out = vec![of_all; n];
        for (gaps, state) in [
            (&self.in_bundling_members(), NOT_COMPARED),
            (&self.for_optional_peers(), NOT_COMPARED),
            (&self.beside.extraneous, NOT_COMPARED),
            (&self.beside.gaps, MISSING),
            (&self.beside.unconfirmed, NOT_CONFIRMED),
            (&self.beside.peer_can_come, NO_PEER),
            (&self.beside.without_optional, NO_OPTIONAL),
        ] {
            if gaps.is_empty() {
                continue;
            }
            let edges = self.graph.edges.iter().map(|e| (e.parent, e.child));
            let lacks = leading_to(n, edges, gaps.iter().copied());
            for (best, _) in out.iter_mut().zip(lacks).filter(|(_, lacks)| *lacks) {
                *best = best.first(state);
            }
        }
        out
    }

    /// Whether every version of npm fetches all that the lockfile has. If not,
    /// `npm ci` fails for all that share it.
    fn fetched(&self, npm: &Npm<'_>) -> StartsState {
        if npm.says(Settings::shows_usage) == Says::Yes {
            return StartsState::Read;
        }
        if npm.is_strict(self.beside.has_scripts) {
            return BY_VERSION;
        }
        // It asks for no archive then.
        if npm.says(Settings::installs_nothing) == Says::Yes {
            return StartsState::Read;
        }
        let entries = &self.graph.entries;
        // By which name each is asked for, and whether the project or a member
        // does.
        let mut asked: Vec<(Option<&str>, bool)> = vec![(None, false); entries.len()];
        for a in &self.beside.asked {
            let (name, by_root) = &mut asked[a.child as usize];
            *name = Some(a.name);
            *by_root |= self.members.get(&a.parent).is_some_and(|(_, is_in)| *is_in);
        }
        let mut all = entries.iter().zip(&self.beside.addresses).zip(asked);
        let is_fetched = all.all(|((e, address), (name, by_root))| {
            let (Some(address), false) = (address.text, e.source == EntrySource::Local) else {
                return true;
            };
            npm.fetches(Fetched {
                address,
                name: name.unwrap_or(&e.name),
                // One that is asked for by its address is not from a registry:
                // see [`Reader::address`]. Version 1 does not state what the
                // project asks for.
                by_range: e.source == EntrySource::Registry,
                by_root,
            })
        });
        match is_fetched {
            true => StartsState::Read,
            false => BY_VERSION,
        }
    }

    /// Whether npm installs all that the lockfile has. It can leave out only
    /// what something asks for in the way that is left out. That other packages
    /// need the same one, so that it is installed, is not looked at. Version 1
    /// does not state in which way.
    fn omitted(&self, npm: &Npm<'_>, has_members: bool) -> StartsState {
        const ALL: [EdgeKind; 6] = [
            EdgeKind::Normal,
            EdgeKind::Dev,
            EdgeKind::Optional,
            EdgeKind::Peer,
            EdgeKind::OptionalPeer,
            EdgeKind::NotStated,
        ];
        let edges = self.graph.edges.iter().map(|e| e.kind);
        let not_stated = self.beside.written.iter().map(|_| EdgeKind::NotStated);
        let asked: Vec<EdgeKind> = edges.chain(not_stated).collect();
        let kinds: Vec<EdgeKind> = ALL.into_iter().filter(|k| asked.contains(k)).collect();
        // Some install nothing, and others leave out something else.
        if npm.says(Settings::installs_nothing) == Says::ByVersion {
            return BY_VERSION;
        }
        match npm.says(|s| s.leaves_out(&kinds, has_members)) {
            Says::Yes => OMITTED,
            Says::ByVersion => BY_VERSION,
            Says::No => StartsState::Read,
        }
    }

    /// Whether npm installs what is there for peers alone. With `legacy-peer-deps`
    /// npm 11 and 12 leave that out. npm 10 goes by the marks of the lockfile,
    /// and finds those out again only if the tree is not that of the lockfile: the
    /// project has peers, or it copies a folder that the lockfile has as a link.
    /// `starts`: where the modules start.
    fn without_peers<'s>(
        &self,
        npm: &Npm<'_>,
        has_folders: bool,
        starts: impl Iterator<Item = &'s LockStart>,
    ) -> StartsState {
        let ignored = npm.says(Settings::ignores_peers);
        if ignored == Says::No {
            return StartsState::Read;
        }
        let is_peer = |kind| matches!(kind, EdgeKind::Peer | EdgeKind::OptionalPeer);
        let edges = self.graph.edges.iter().filter(|e| !is_peer(e.kind));
        let edges = edges.map(|e| (e.child, e.parent));
        let starts = starts.filter(|s| s.kind != StartKind::Direct(EdgeKind::Peer));
        let needed = leading_to(self.graph.entries.len(), edges, starts.map(|s| s.entry));
        if needed.iter().all(|is| *is) {
            return StartsState::Read;
        }
        let mut own = self.packages.iter().filter(|p| p.dir.is_empty());
        let has_peers = own.any(|p| p.declared.iter().any(|d| d.kind == EdgeKind::Peer));
        let copies = has_folders && npm.says(Settings::copies_folders) == Says::Yes;
        match ignored == Says::Yes && (has_peers || copies) {
            true => OMITTED,
            false => BY_VERSION,
        }
    }

    /// Whether every version of npm installs what the folders need that are asked
    /// for by their path and are no members: the packages from `first` on. With
    /// `install-links` npm copies them into `node_modules`, and leaves out what
    /// they need for their development. npm 11 and 12 keep the link if the path
    /// starts with `./` or `../` and stays in the project ([`Self::links`]).
    ///
    /// What the lockfile has installed in the folder itself is not found from the
    /// copy: `npm ci` refuses the lockfile. The same if the copy has a peer that
    /// who asks for it has in another version ([`Self::clashes`]). And npm 10 looks for a folder that a
    /// copy asks for from where the copy is.
    fn copied(&self, npm: &Npm<'_>, first: usize) -> StartsState {
        let copies = npm.says(Settings::copies_folders);
        let folders = self.packages.iter().zip(&self.entries).skip(first);
        let mut state = StartsState::Read;
        if copies == Says::No || first >= self.packages.len() {
            return state;
        }
        let asked = self.asked_for_folders();
        let mut refused = self.needs_own_copy();
        refused.extend(self.clashes(&asked));
        for (p, entry) in folders {
            let by = match copies == Says::Yes && self.links(&p.dir, &asked) == Some(false) {
                true => [OMITTED, NOT_COMPARED],
                false => [BY_VERSION, BY_VERSION],
            };
            let needs = |is: &dyn Fn(&Declared<'_>) -> bool| p.declared.iter().any(is);
            if needs(&|d| d.kind == EdgeKind::Dev) {
                state = state.first(by[0]);
            }
            if entry.is_some_and(|n| refused.contains(&n)) {
                state = state.first(by[1]);
            }
            // It finds one that the project asks for as well: that is there too.
            let is_lost = |d: &Declared<'_>| match asked_by(d.spec) {
                Spec::Path(_, path) => {
                    let mut who = asked.get(&led_to(&p.dir, path)).into_iter().flatten();
                    !who.any(|(i, _)| self.packages[*i].dir.is_empty())
                }
                _ => false,
            };
            if needs(&|d| d.kind != EdgeKind::Dev && is_lost(d)) {
                state = state.first(BY_VERSION);
            }
        }
        state
    }

    /// Who asks for which folder, and whether npm 11 and 12 can keep a link for
    /// that: by the folder, the place of who asks in `packages`.
    fn asked_for_folders(&self) -> HashMap<String, Vec<(usize, bool)>> {
        let mut out: HashMap<String, Vec<(usize, bool)>> = HashMap::new();
        for (i, p) in self.packages.iter().enumerate() {
            for d in &p.declared {
                let Spec::Path(_, path) = asked_by(d.spec) else {
                    continue;
                };
                let to = led_to(&p.dir, path);
                let is_near = ["file:./", "file:../"]
                    .iter()
                    .any(|s| d.spec.starts_with(s));
                let is_inside = to.split('/').next() != Some("..");
                out.entry(to).or_default().push((i, is_near && is_inside));
            }
        }
        out
    }

    /// Whether npm 11 and 12 link a folder with `install-links`. `None`: it rests
    /// on who comes first. The project does; without it all members have to agree.
    fn links(&self, dir: &str, asked: &HashMap<String, Vec<(usize, bool)>>) -> Option<bool> {
        let asked = asked.get(dir)?;
        let of_project = |(i, _): &&(usize, bool)| self.packages[*i].dir.is_empty();
        if let Some((_, links)) = asked.iter().find(of_project) {
            return Some(*links);
        }
        let entry = |i: usize| self.entries[i];
        let is_member = |i: usize| {
            let known = entry(i).and_then(|n| self.members.get(&n));
            known.is_some_and(|(_, is_in)| *is_in)
        };
        let (_, first) = asked.first()?;
        let agree = asked.iter().all(|(i, l)| l == first && is_member(*i));
        agree.then_some(*first)
    }

    /// The folders with a peer that a member or a folder that asks for them has in
    /// another version. From the folder itself that does not show, but the copy is
    /// beside what who asks for it has.
    fn clashes(&self, asked: &HashMap<String, Vec<(usize, bool)>>) -> Vec<u32> {
        /// The most pairs of a peer and of who asks for its folder. Beyond them
        /// each folder counts as one that clashes.
        const MAX_PAIRS: usize = 100_000;
        let name = |n: u32| self.graph.entries[n as usize].name.as_str();
        let mut has: HashMap<(u32, &str), Option<u32>> = HashMap::new();
        for e in &self.graph.edges {
            let one = has
                .entry((e.parent, name(e.child)))
                .or_insert(Some(e.child));
            *one = one.filter(|child| *child == e.child);
        }
        let by_entry = self.entries.iter().zip(self.packages);
        let folders: HashMap<u32, &Vec<(usize, bool)>> = by_entry
            .filter_map(|(n, p)| Some(((*n)?, asked.get(&p.dir)?)))
            .collect();
        let mut pairs = 0;
        let mut out = Vec::new();
        for e in self.graph.edges.iter().filter(|e| e.kind == EdgeKind::Peer) {
            let Some(who) = folders.get(&e.parent) else {
                continue;
            };
            pairs += who.len();
            let is_other = |(i, _): &(usize, bool)| {
                let own = self.entries[*i].and_then(|n| has.get(&(n, name(e.child))));
                own.is_some_and(|own| *own != Some(e.child))
            };
            if pairs > MAX_PAIRS || who.iter().any(is_other) {
                out.push(e.parent);
            }
        }
        out
    }

    /// The packages of the repository that need, not for their development alone,
    /// what is installed in their own folder.
    fn needs_own_copy(&self) -> HashSet<u32> {
        let places = &self.beside.places;
        let mut within: HashMap<u32, Folder> = HashMap::new();
        for (folder, above) in places.installed() {
            if let Slot::Entry(n) = places.slot(folder) {
                within.insert(n, above);
            }
        }
        let of: HashMap<u32, Folder> = (self.entries.iter().zip(self.packages))
            .filter_map(|(n, p)| Some(((*n)?, places.find(&p.dir)?)))
            .collect();
        let edges = self.graph.edges.iter().filter(|e| e.kind != EdgeKind::Dev);
        let own = edges.filter(|e| {
            let folder = of.get(&e.parent);
            folder.is_some() && folder == within.get(&e.child)
        });
        own.map(|e| e.parent).collect()
    }

    /// What is installed in the folder of a package of the repository that names
    /// packages it brings along, and is not the project. npm takes such a copy
    /// for one that came with the package, and `npm ci` does not install it.
    fn in_bundling_members(&self) -> HashSet<u32> {
        let places = &self.beside.places;
        let bundling = self.packages.iter();
        let bundling = bundling.filter(|p| p.bundles && !p.dir.is_empty());
        let mut within: HashSet<Folder> = bundling.filter_map(|p| places.find(&p.dir)).collect();
        let mut out = HashSet::new();
        if within.is_empty() {
            return out;
        }
        for (folder, above) in places.installed() {
            if within.contains(&above) {
                within.insert(folder);
                if let Slot::Entry(n) = places.slot(folder) {
                    out.insert(n);
                }
            }
        }
        out
    }

    /// The entries that are there for optional peers alone, or for what those
    /// brought in. npm 11 takes some of them away that npm 10 keeps. Whoever
    /// needs one counts only if the project or a member leads to it by other
    /// dependencies: not a chain or a circle that starts at an optional peer,
    /// and not a folder of the repository that only an optional peer names.
    fn for_optional_peers(&self) -> HashSet<u32> {
        let mut edges = self.graph.edges.iter();
        if !edges.any(|e| e.kind == EdgeKind::OptionalPeer) {
            return HashSet::new();
        }
        let edges = self.graph.edges.iter();
        let edges = edges.filter(|e| e.kind != EdgeKind::OptionalPeer);
        let edges = edges.map(|e| (e.child, e.parent));
        let own = self.members.iter().filter(|(_, (_, is_in))| *is_in);
        let own = own.map(|(n, _)| *n);
        let needed = leading_to(self.graph.entries.len(), edges, own);
        let all = (0u32..).zip(needed);
        all.filter(|(_, is)| !is).map(|(n, _)| n).collect()
    }

    /// Whether a rule is for something that a package of this repository asks
    /// for itself, and has another text. npm refuses that for the project, and
    /// does not always go by it for a member.
    fn overrules(&self, rest: Rest<'t>) -> Result<bool, UsedUp> {
        let mut work = rest.work.borrow_mut();
        // The text for each name; `None` if there is more than one.
        let mut asked: HashMap<&str, Option<&str>> = HashMap::new();
        for d in self.packages.iter().flat_map(|p| &p.declared) {
            let text = asked.entry(d.name).or_insert(Some(d.spec));
            *text = text.filter(|t| *t == d.spec);
        }
        // npm 11 takes a path below the project for one from the project itself
        // as soon as there is a rule for the name, whatever that says.
        let below = self.packages.iter().filter(|p| !p.dir.is_empty());
        let by_path = below.flat_map(|p| &p.declared);
        let by_path = by_path.filter(|d| matches!(asked_by(d.spec), Spec::Path(..)));
        let by_path: HashSet<&str> = by_path.map(|d| d.name).collect();
        // The project asks for its members too, by their folders.
        let in_workspace = self.members.values().filter(|(_, is_in)| *is_in);
        let members = in_workspace.filter(|(p, _)| !p.dir.is_empty());
        asked.extend(members.map(|(p, _)| (p.called(), None)));
        let own: HashSet<&str> = self.packages.iter().map(Package::called).collect();
        // Many rules share one text or stand below one name: each is looked at
        // once.
        let mut same: HashMap<(&str, Place<'_>), bool> = HashMap::new();
        let mut is_own: HashMap<Place<'_>, bool> = HashMap::new();
        for rule in rest.overrides {
            if by_path.contains(rule.name.as_str()) {
                return Ok(true);
            }
            let Some(asked) = asked.get(rule.name.as_str()) else {
                continue;
            };
            let is_same = match (&rule.gives, asked) {
                (Gives::Nothing, _) => true,
                (Gives::Text(text), Some(asked)) if text.len() == asked.len() => {
                    match same.entry((&rule.name, Place(text))) {
                        Entry::Occupied(known) => *known.get(),
                        Entry::Vacant(new) => {
                            work.spend(text.len() / 64)?;
                            *new.insert(**text == **asked)
                        }
                    }
                }
                _ => false,
            };
            if is_same {
                continue;
            }
            let Some(below) = rule.below.as_deref() else {
                return Ok(true);
            };
            let is_own = match is_own.entry(Place(below)) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(new) => {
                    work.spend(below.len() / 64)?;
                    *new.insert(own.contains(below))
                }
            };
            if is_own {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The overrides by the name that they are for. Not one that stands below
    /// a package that is not there: it says nothing.
    fn rules(&self, rest: Rest<'t>) -> Result<Rules<'t>, UsedUp> {
        let mut work = rest.work.borrow_mut();
        let mut out = Rules {
            by_name: HashMap::new(),
            asked: HashMap::new(),
        };
        if rest.overrides.is_empty() {
            return Ok(out);
        }
        let asked_for: HashSet<&str> = self.beside.asked.iter().map(|a| a.name).collect();
        let mut there = asked_for.clone();
        let own = self.members.values();
        there.extend(own.map(|(p, _)| p.called()));
        // Version 1 does not state what the project asks for.
        let declared = self.packages.iter().flat_map(|p| &p.declared);
        there.extend(declared.map(|d| d.name));
        there.extend(self.graph.entries.iter().map(|e| e.name.as_str()));
        // Many rules stand below one name, and many give one text. Each text
        // is read once, and those that say the same are one rule.
        let mut holds: HashMap<Place<'_>, bool> = HashMap::new();
        let mut places: HashMap<Place<'_>, usize> = HashMap::new();
        let mut texts: HashMap<&str, usize> = HashMap::new();
        let mut seen: HashSet<(&str, usize, bool)> = HashSet::new();
        for rule in rest.overrides {
            work.spend(1)?;
            if !asked_for.contains(rule.name.as_str()) {
                continue;
            }
            if let Some(below) = rule.below.as_deref() {
                let holds = match holds.get(&Place(below)) {
                    Some(known) => *known,
                    None => {
                        work.spend(below.len() / 64)?;
                        let is_there = there.contains(below);
                        holds.insert(Place(below), is_there);
                        is_there
                    }
                };
                if !holds {
                    continue;
                }
            }
            let gives = match &rule.gives {
                Gives::Nothing => 0,
                Gives::Unclear => 1,
                Gives::Text(text) => match places.get(&Place(text)) {
                    Some(known) => *known,
                    None => {
                        work.spend(text.len() / 64)?;
                        let next = 2 + texts.len();
                        let n = *texts.entry(text).or_insert(next);
                        places.insert(Place(text), n);
                        n
                    }
                },
            };
            if seen.insert((&rule.name, gives, rule.for_all)) {
                out.by_name.entry(&rule.name).or_default().push(rule);
            }
        }
        // Where no rule gives anything there is none.
        out.by_name
            .retain(|_, all| all.iter().any(|r| r.gives != Gives::Nothing));
        Ok(out)
    }

    /// What the dependencies of all entries say: of the packages that were
    /// not read, and of the overrides.
    fn edges(&mut self, rest: Rest<'t>) -> StartsState {
        let mut state = StartsState::Read;
        let is_own = |n: u32| self.members.contains_key(&n);
        for (n, e) in self.graph.entries.iter().enumerate() {
            // An archive or a copy of a folder, or in version 1 a folder.
            if e.source == EntrySource::Local && !is_own(n as u32) {
                state = NOT_COMPARED;
            }
        }
        // Of its own packages the manifests say it: see [`listed`].
        if self.beside.without_peer.iter().any(|n| !is_own(*n)) {
            state = state.first(NO_PEER);
        }
        if !matches!(self.overrules(rest), Ok(false)) {
            state = state.first(NOT_COMPARED);
        }
        let mut rules = self.rules(rest);
        // The text of a rule is read once, however many it is held to.
        let mut texts: HashMap<Place<'t>, Text<'t>> = HashMap::new();
        // Of several sections with one name the last one decides.
        let mut decides: HashMap<(u32, &str), u8> = HashMap::new();
        for a in &self.beside.asked {
            let last = decides.entry((a.parent, a.name)).or_default();
            *last = (*last).max(order(a.kind));
        }
        // If a package of the repository brings others along the marks do not
        // tell what came with whom: version 1 then leaves some out, and it can
        // have come to do that since the lockfile was written.
        let bundles = self.packages.iter().any(|p| p.bundles);
        for a in &self.beside.asked {
            let is_peer = matches!(a.kind, EdgeKind::Peer | EdgeKind::OptionalPeer);
            if decides.get(&(a.parent, a.name)) != Some(&order(a.kind)) {
                continue;
            }
            let child = &self.graph.entries[a.child as usize];
            let to = self.members.get(&a.child);
            if let (Some((p, _)), false) = (to, is_own(a.parent)) {
                // It takes the member only if its version is what it asks for.
                if p.version.unwrap_or_default() != child.version {
                    state = state.first(NOT_COMPARED);
                }
            }
            // npm finds no peer in the folder of who asks for it, and looks for
            // another place. That can move what others get.
            let folder = |n: u32| self.beside.folders[n as usize];
            let is_in_its_own = is_peer
                && !is_own(a.parent)
                && self
                    .beside
                    .places
                    .is_directly_in(folder(a.child), folder(a.parent));
            if is_in_its_own && !a.as_it_is {
                state = state.first(NOT_COMPARED);
            }
            let by_rules = rules.as_mut().map(|rules| {
                let of = rules.by_name.get(a.name).map_or(&[][..], Vec::as_slice);
                if of.len() > self.caps.candidates {
                    return Err(UsedUp);
                }
                // Whoever else asks the same gets the same answer.
                if let Some(known) = rules.asked.get(&(a.name, a.child)) {
                    return Ok((of, *known));
                }
                let mut work = rest.work.borrow_mut();
                let mut found = Fit::Inside;
                for rule in of {
                    work.spend(steps_of(rule))?;
                    let text = match &rule.gives {
                        Gives::Nothing => continue,
                        Gives::Unclear => None,
                        Gives::Text(spec) => {
                            let known = texts.entry(Place(spec));
                            Some(&*known.or_insert_with(|| Text::of(spec)))
                        }
                    };
                    found = match (found, under(text, a.name, child, &mut self.ranges)) {
                        (Fit::Inside, fit) => fit,
                        (found, _) => found,
                    };
                }
                rules.asked.insert((a.name, a.child), found);
                Ok((of, found))
            });
            let Ok(Ok((of, by_rules))) = by_rules else {
                state = state.first(NOT_COMPARED);
                continue;
            };
            let by_local = self.graph.entries[a.parent as usize].source == EntrySource::Local;
            // Only one rule can be in force, and it is. But npm 10 passes none on
            // to what is installed in the folder of a member.
            let is_ruled = matches!(of, [rule] if rule.for_all)
                && !(bundles || a.came_along || a.as_it_is || is_peer || by_local)
                && self.beside.places.is_below_root(folder(a.parent));
            if is_ruled {
                state = state.first(match by_rules {
                    Fit::Inside => StartsState::Read,
                    // The lockfile does not say which overrides it was made
                    // with, and npm does not hold it to all that are new.
                    Fit::Outside | Fit::Tag | Fit::Unknown => NOT_COMPARED,
                });
                continue;
            }
            // Any of them can be, or none: then all have to agree.
            if by_rules != Fit::Inside {
                state = state.first(NOT_COMPARED);
            }
            // npm leaves what a package brought along as it is when it locks
            // again, but `npm ls` calls a version invalid there too that is not
            // what is asked for. Only of a peer in the folder of who asks for it
            // npm does not look at the version. And the root has every member,
            // whatever it asks for; of the others the manifests say it: see
            // [`on_member`].
            let is_path = || matches!(asked_by(a.spec), Spec::Path(..));
            if is_in_its_own || (is_own(a.parent) && to.is_some() && !is_path()) {
                continue;
            }
            let text = Text::of(a.spec);
            let address = &self.beside.addresses[a.child as usize];
            let found = match &text {
                Text::Other => is_from(a, child, address, &self.members, &mut self.ranges),
                text => fit(a.name, text, child, address.text, &mut self.ranges),
            };
            // Of what the project or a member needs, npm looks for one that
            // fits when it reads the lockfile. For all others it depends: an
            // override that is gone can have left it so, and npm keeps that.
            let is_needed =
                matches!(a.kind, EdgeKind::Normal | EdgeKind::Dev) && !(bundles || a.is_in_bundle);
            let by_module = self.members.get(&a.parent).is_some_and(|(_, is_in)| *is_in);
            state = state.first(match found {
                Fit::Inside | Fit::Tag => StartsState::Read,
                Fit::Outside if is_needed && by_module && of.is_empty() => {
                    // It puts that as far up as it can. A copy in the folder
                    // of a member stays then, and hides it, each time that npm
                    // locks. Only if one further up does not fit either, one of
                    // the two has to move.
                    let own = folder(a.child);
                    let places = &mut self.beside.places;
                    let is_kept = !places.is_directly_in(own, ROOT)
                        && match places.walk_above(own, a.name, self.caps) {
                            Landing::At(Slot::Entry(n)) => {
                                let e = &self.graph.entries[n as usize];
                                fit(a.name, &text, e, None, &mut self.ranges) != Fit::Outside
                            }
                            _ => true,
                        };
                    if is_kept || !self.beside.addresses[a.child as usize].has_version {
                        NOT_COMPARED
                    } else {
                        STALE
                    }
                }
                Fit::Outside | Fit::Unknown => NOT_COMPARED,
            });
        }
        state
    }
}

/// Whether an entry is from the address that is asked for.
fn is_from<'t>(
    a: &Asked<'t>,
    child: &'t LockEntry,
    address: &Address<'_>,
    members: &Members<'t>,
    ranges: &mut Ranges<'t>,
) -> Fit {
    let agrees = match (asked_by(a.spec), address.text) {
        (Spec::Path(_, path), _) => {
            let own = |n: u32| members.get(&n).map(|(p, _)| p.dir.as_str());
            match (own(a.parent), own(a.child)) {
                (Some(from), Some(to)) => led_to(from, path) == to,
                _ => false,
            }
        }
        (Spec::Url(url), Some(address)) if url == address => true,
        (Spec::Git(_) | Spec::Url(_), Some(_)) => {
            let range = a.spec.split_once("#semver:").map(|(_, range)| range);
            child.source == EntrySource::Git
                && address.repository().is_some_and(|r| is_repository_of(a.spec, r))
                // Here `*` leaves pre-releases out as well.
                && range.is_none_or(|range| ranges.satisfied(range, &child.version) == Some(true))
        }
        _ => false,
    };
    if agrees { Fit::Inside } else { Fit::Unknown }
}

/// The overrides that say something of what the lockfile holds.
struct Rules<'t> {
    /// By the name that is asked for, each once.
    by_name: HashMap<&'t str, Vec<&'t Override>>,
    /// How each entry that a name leads to lies to all rules for that name.
    asked: HashMap<(&'t str, u32), Fit>,
}

/// The steps for holding an entry to a rule: a long text takes more.
fn steps_of(rule: &Override) -> usize {
    match &rule.gives {
        Gives::Text(text) => 1 + text.len() / 64,
        Gives::Nothing | Gives::Unclear => 1,
    }
}

/// How an entry that was taken for a name lies to what a rule gives.
fn under<'t>(
    text: Option<&Text<'t>>,
    name: &str,
    child: &'t LockEntry,
    ranges: &mut Ranges<'t>,
) -> Fit {
    match text {
        Some(text @ Text::Range(_))
            if child.source == EntrySource::Registry && same_name(name, child) =>
        {
            fit(name, text, child, None, ranges)
        }
        // Another package in its place, or an address. npm does not always
        // find it again when it reads the lockfile.
        _ => Fit::Unknown,
    }
}

/// What is asked for, as far as a version can be held to it.
enum Text<'t> {
    Range(Asks<'t>),
    /// Another package by its name, and the range of that.
    Alias(&'t str, Asks<'t>),
    Other,
}

impl<'t> Text<'t> {
    fn of(spec: &'t str) -> Self {
        #[cfg(test)]
        tests::TEXTS_READ.with(|n| n.set(n.get() + 1));
        match asked_by(spec) {
            Spec::Range(range) => Text::Range(Asks::of(range)),
            Spec::Npm(_) => match Alias::of(spec) {
                Alias::Package(name, range) => Text::Alias(name, Asks::of(range)),
                Alias::NotKnown | Alias::Refused => Text::Other,
            },
            _ => Text::Other,
        }
    }
}

/// How an entry lies to what is asked for, if that is a range. npm goes by the
/// version, wherever the package is from.
fn fit<'t>(
    name: &str,
    text: &Text<'t>,
    e: &'t LockEntry,
    address: Option<&str>,
    ranges: &mut Ranges<'t>,
) -> Fit {
    let (name, asks) = match text {
        Text::Range(asks) => (name, asks),
        Text::Alias(name, asks) => (*name, asks),
        Text::Other => return Fit::Unknown,
    };
    let is_fetched = |address: &str| {
        ["https://", "http://"]
            .iter()
            .any(|s| address.starts_with(s))
    };
    let fit = match asks.fit(ranges, &e.version) {
        // It has to have an address, and none of a repository or a folder.
        Fit::Tag => match e.source {
            EntrySource::Registry | EntrySource::Other if address.is_some_and(is_fetched) => {
                Fit::Tag
            }
            _ => Fit::Unknown,
        },
        fit => fit,
    };
    match (e.source, fit) {
        // Also if another package stands there under that name.
        (_, Fit::Inside) if matches!(text, Text::Range(_)) => fit,
        (EntrySource::Registry, Fit::Inside | Fit::Tag) if !same_name(name, e) => Fit::Unknown,
        (_, fit) => fit,
    }
}

/// Where a path leads from a folder, both relative to that of the lockfile.
fn led_to(dir: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in dir.split('/').chain(path.trim().split('/')) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The names that each kind of declaration has.
fn names<'m>(m: &Package<'m>, of: impl Fn(EdgeKind) -> bool) -> HashSet<&'m str> {
    m.declared
        .iter()
        .filter(|d| of(d.kind))
        .map(|d| d.name)
        .collect()
}

/// The order in which npm reads the sections of a package. The last one that
/// has a name decides.
fn order(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Peer => 0,
        EdgeKind::OptionalPeer => 1,
        EdgeKind::Normal => 2,
        EdgeKind::Optional => 3,
        _ => 4,
    }
}

/// Whether another declaration of the same name decides instead: see
/// [`order`].
struct Decided<'m> {
    dev: HashSet<&'m str>,
    optional: HashSet<&'m str>,
    not_peer: HashSet<&'m str>,
}

impl<'m> Decided<'m> {
    fn of(m: &Package<'m>) -> Self {
        Decided {
            dev: names(m, |k| k == EdgeKind::Dev),
            optional: names(m, |k| k == EdgeKind::Optional),
            not_peer: names(m, |k| k != EdgeKind::Peer),
        }
    }

    fn elsewhere(&self, d: &Declared<'_>) -> bool {
        match d.kind {
            EdgeKind::Normal => self.optional.contains(d.name) || self.dev.contains(d.name),
            EdgeKind::Optional => self.dev.contains(d.name),
            EdgeKind::Peer => self.not_peer.contains(d.name),
            _ => false,
        }
    }
}

// ------------------------------------------------------ versions 2 and 3

/// The module has an entry, which repeats the sections of its manifest.
fn listed<'t>(
    m: &Package<'t>,
    graph: &'t LockGraph,
    beside: &mut Beside<'_>,
    members: &Members<'t>,
    ranges: &mut Ranges<'t>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let folder = beside.places.find(&m.dir);
    let own = folder.and_then(|f| match beside.places.slot(f) {
        Slot::Entry(n) => Some((f, n, beside.own.get(&f)?.fields)),
        _ => None,
    });
    let Some((folder, n, fields)) = own else {
        if !m.declared.is_empty() {
            out.state = out.state.first(StartsState::NoOwnEntry);
        }
        return;
    };
    out.starts.push(LockStart {
        entry: n,
        kind: StartKind::Own,
    });
    let mut sections: HashMap<EdgeKind, HashMap<&str, &str>> = HashMap::new();
    for (key, kind) in SECTIONS {
        if let Some(Value::Object(o)) = fields.get(key) {
            let texts = o.members.iter().filter_map(|d| match &d.value {
                Value::Text(spec) => Some((d.key.as_ref(), spec.as_ref())),
                _ => None,
            });
            sections.insert(kind, texts.collect());
        }
    }
    let mut were_optional: HashSet<&str> = HashSet::new();
    if let Some(Value::Object(metas)) = fields.get("peerDependenciesMeta") {
        let marked = metas.members.iter().filter(|m| match &m.value {
            Value::Object(meta) => truth(meta, "optional") == Some(true),
            _ => false,
        });
        were_optional.extend(marked.map(|m| m.key.as_ref()));
    }
    let was_optional = |name: &str| were_optional.contains(name);
    // What is listed and not declared any more leads to packages that npm
    // would take away.
    let declared: HashSet<(EdgeKind, &str)> = m.declared.iter().map(|d| (d.kind, d.name)).collect();
    let is_gone = |(kind, names): (&EdgeKind, &HashMap<&str, &str>)| {
        names.keys().any(|name| !declared.contains(&(*kind, *name)))
    };
    if sections.iter().any(is_gone) {
        out.state = out.state.first(STALE);
    }
    let is_outside = is_outside(&m.dir);
    let decided = Decided::of(m);
    for d in &m.declared {
        if decided.elsewhere(d) {
            continue;
        }
        let Some(locked) = sections.get(&d.kind).and_then(|s| s.get(d.name)) else {
            out.state = out.state.first(STALE);
            continue;
        };
        let found = match beside.places.walk(folder, d.name, caps) {
            Landing::At(Slot::Entry(n)) => graph.entries.get(n as usize).map(|e| (n, e)),
            Landing::Nowhere => None,
            // There is one, and it was not read or leads nowhere.
            Landing::At(_) => {
                out.state = out.state.first(MISSING);
                continue;
            }
            Landing::TooDeep | Landing::OutOfLookups => {
                out.state = out.state.first(NOT_COMPARED);
                continue;
            }
        };
        if d.optional_peer && found.is_some() && !was_optional(d.name) {
            // npm takes it away if nothing else needs it.
            out.state = out.state.first(STALE);
            continue;
        }
        let state = match found {
            // It was not asked for by its path, so the workspace has it.
            Some((n, e))
                if e.source == EntrySource::Local
                    && !matches!(asked_by(locked), Spec::Path(..)) =>
            {
                let member = members.get(&n);
                let by_root = m.dir.is_empty() && member.is_some_and(|(_, is_in)| *is_in);
                on_member(d, locked, e, member.map(|(p, _)| *p), by_root, ranges)
            }
            // The same text: whatever npm took for it then, it takes now.
            Some(_) if *locked == d.spec => StartsState::Read,
            Some((_, e)) => moved(d, e, ranges),
            None if d.optional_peer && *locked == d.spec => StartsState::Read,
            // npm may have been told not to install peers. But one that was
            // left out as optional and no longer is one was not.
            None if d.kind == EdgeKind::Peer && *locked == d.spec && !was_optional(d.name) => {
                NO_PEER
            }
            // npm installs nothing for a folder outside the project.
            None if is_outside && *locked == d.spec => StartsState::Read,
            // npm leaves it out if no version fits.
            None if d.kind == EdgeKind::Optional => NOT_COMPARED,
            None => STALE,
        };
        out.state = out.state.first(state);
    }
}

/// A declaration whose text is not the one the lockfile repeats. It agrees
/// only if what is installed is what the new text asks for as well.
fn moved<'t>(d: &Declared<'t>, e: &'t LockEntry, ranges: &mut Ranges<'t>) -> StartsState {
    let (name, range) = match asked_by(d.spec) {
        Spec::Range(range) => (d.name, range),
        Spec::Npm(_) => match Alias::of(d.spec) {
            Alias::Package(name, range) => (name, range),
            Alias::NotKnown => return NOT_COMPARED,
            Alias::Refused => return STALE,
        },
        // An address, and not the one that was locked.
        _ => return STALE,
    };
    match e.source {
        EntrySource::Registry if same_name(name, e) => match in_range(ranges, range, &e.version) {
            // A tag: it says nothing of a version, and it is new.
            Fit::Tag | Fit::Outside => STALE,
            Fit::Inside => StartsState::Read,
            Fit::Unknown => NOT_COMPARED,
        },
        _ => STALE,
    }
}

/// A declaration that leads to a member of the workspace. npm takes the
/// member only if its version and name are what is asked for, and a package
/// of the registry otherwise. That goes by the member's own manifest: a
/// release raises a member and its users together, and the lockfile can
/// still have the old version.
fn on_member<'t>(
    d: &Declared<'t>,
    locked: &str,
    e: &LockEntry,
    member: Option<&Package<'t>>,
    by_root: bool,
    ranges: &mut Ranges<'t>,
) -> StartsState {
    let Some(member) = member else {
        return NOT_COMPARED;
    };
    // One without a name is found by the name of its folder.
    let own_name = member.called();
    if own_name != d.name {
        // npm goes by the name of the link, and that of the member is held to
        // the lockfile in [`Join::place`].
        return NOT_COMPARED;
    }
    // The root has every member, whatever it declares under that name.
    let same_text = locked == d.spec;
    let same_version = member.version.unwrap_or_default() == e.version;
    if by_root {
        return StartsState::Read;
    }
    // If nothing has moved npm wrote it so, for a peer for example.
    let is_new = match same_text && same_version {
        true => NOT_COMPARED,
        false => STALE,
    };
    let (name, range) = match asked_by(d.spec) {
        Spec::Range(range) => (d.name, range),
        Spec::Npm(_) => match Alias::of(d.spec) {
            Alias::Package(name, range) => (name, range),
            Alias::NotKnown => return NOT_COMPARED,
            Alias::Refused => return is_new,
        },
        _ => return is_new,
    };
    if name != own_name {
        return is_new;
    }
    match in_range(ranges, range, member.version.unwrap_or_default()) {
        Fit::Inside => StartsState::Read,
        Fit::Tag | Fit::Outside => is_new,
        Fit::Unknown => NOT_COMPARED,
    }
}

// -------------------------------------------------------------- version 1

/// The file does not list what the project needs. Each declaration has to
/// be found among the packages at the top, and be what is installed there.
fn nested<'t>(
    m: &Package<'t>,
    graph: &'t LockGraph,
    beside: &mut Beside<'_>,
    ranges: &mut Ranges<'t>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let decided = Decided::of(m);
    for d in &m.declared {
        // It is needed for both then, and only what it asks for is passed over.
        let is_dev_too = d.kind != EdgeKind::Dev && decided.dev.contains(d.name);
        if decided.elsewhere(d) && !is_dev_too {
            continue;
        }
        // The file is about the project in its folder and no other one.
        if !m.dir.is_empty() {
            out.state = out.state.first(NOT_COMPARED);
            continue;
        }
        let n = match beside.places.walk(ROOT, d.name, caps) {
            Landing::At(Slot::Entry(n)) => n,
            Landing::At(_) => {
                out.state = out.state.first(MISSING);
                continue;
            }
            Landing::Nowhere => {
                if d.optional_peer {
                    continue;
                }
                out.state = out.state.first(match d.kind {
                    // npm of that time installs none, a later one does.
                    EdgeKind::Peer => NO_PEER,
                    // It leaves one out if no version fits.
                    EdgeKind::Optional => NOT_COMPARED,
                    _ => STALE,
                });
                continue;
            }
            Landing::TooDeep | Landing::OutOfLookups => {
                out.state = out.state.first(NOT_COMPARED);
                continue;
            }
        };
        if !d.optional_peer {
            out.starts.push(LockStart {
                entry: n,
                kind: StartKind::Direct(d.kind),
            });
        }
        if is_dev_too {
            continue;
        }
        let written = beside.written.as_ref().and_then(|w| w.get(n as usize));
        let state = match (graph.entries.get(n as usize), written) {
            (Some(e), Some(w)) => match installed(d, e, w.version, w.from, ranges) {
                STALE if !beside.addresses[n as usize].has_version => NOT_COMPARED,
                state => state,
            },
            _ => NOT_COMPARED,
        };
        out.state = out.state.first(match state {
            // Another package brought it in. npm looks for one that fits
            // both, unless it is told to leave peers alone.
            STALE if d.kind == EdgeKind::Peer => NOT_COMPARED,
            // The file does not say that it was asked for.
            STALE if d.kind == EdgeKind::Optional => NOT_COMPARED,
            state => state,
        });
    }
}

/// Whether a version 1 entry, with its `version` and `from`, is what a
/// declaration asks for.
fn installed<'t>(
    d: &Declared<'t>,
    e: &'t LockEntry,
    version: &str,
    from: Option<&str>,
    ranges: &mut Ranges<'t>,
) -> StartsState {
    let agrees = |yes: bool| if yes { StartsState::Read } else { STALE };
    let spec = d.spec;
    let (name, range) = match asked_by(spec) {
        Spec::Range(range) => (d.name, range),
        Spec::Npm(_) => match Alias::of(spec) {
            Alias::Package(name, range) => (name, range),
            Alias::NotKnown | Alias::Refused => return NOT_COMPARED,
        },
        Spec::Url(url) => return agrees(url == version),
        Spec::Path(_, path) => {
            return agrees(
                version
                    .strip_prefix("file:")
                    .is_some_and(|locked| plain_path(locked) == plain_path(path)),
            );
        }
        Spec::Git(_) if e.source != EntrySource::Git => return STALE,
        Spec::Git(_) => {
            return match from {
                None => NOT_COMPARED,
                Some(from) => {
                    let bare = from
                        .strip_prefix(d.name)
                        .and_then(|f| f.strip_prefix('@'))
                        .unwrap_or(from);
                    agrees(same_repository(spec, bare))
                }
            };
        }
        // Not npm's.
        Spec::Workspace(_) | Spec::Catalog(_) | Spec::Other(_) => return NOT_COMPARED,
    };
    if e.source == EntrySource::Local {
        // The root has every member of its workspace, whatever it asks for,
        // and the file does not say which folder is one.
        return NOT_COMPARED;
    }
    if e.source != EntrySource::Registry || !same_name(name, e) {
        return STALE;
    }
    match in_range(ranges, range, &e.version) {
        Fit::Inside => StartsState::Read,
        Fit::Outside => STALE,
        // A version 1 file does not say which tag was asked for.
        Fit::Tag | Fit::Unknown => NOT_COMPARED,
    }
}

/// Whether two git addresses are the same one, with the same `#...`.
fn same_repository(a: &str, b: &str) -> bool {
    let (one, other) = (Repository::of(a), Repository::of(b));
    a == b || (one.at == other.at && one.is_same(&other))
}

/// Whether what was fetched from `address` is from the repository that is
/// asked for, and at the commit if one is named. npm takes any other branch
/// or tag for the one that it was.
fn is_repository_of(spec: &str, address: &Repository<'_>) -> bool {
    let (place, at) = match spec.split_once('#') {
        Some((place, at)) => (place, Some(at)),
        // `https://github.com/owner/name/tree/branch`
        None => match spec.split_once("/tree/") {
            Some((place, at)) => (place, Some(at)),
            None => (spec, None),
        },
    };
    let is_commit = |at: &&str| at.len() >= 40 && at.bytes().all(|b| b.is_ascii_hexdigit());
    Repository::of(place).is_same(address)
        && at.filter(is_commit).is_none_or(|at| Some(at) == address.at)
}

/// Whether a path is absolute, and its parts without those that say nothing.
fn plain_path(path: &str) -> (bool, Vec<&str>) {
    let path = path.trim();
    let parts = path.split('/').filter(|p| !matches!(*p, "" | "."));
    (path.starts_with('/'), parts.collect())
}

// ------------------------------------------------------------------ both

const SECTIONS: [(&str, EdgeKind); 4] = [
    ("dependencies", EdgeKind::Normal),
    ("optionalDependencies", EdgeKind::Optional),
    ("peerDependencies", EdgeKind::Peer),
    ("devDependencies", EdgeKind::Dev),
];

fn same_name(name: &str, e: &LockEntry) -> bool {
    normalize_name(Ecosystem::Npm, name) == e.name
}

/// How a locked version lies to a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Inside,
    Outside,
    /// The text is a tag, like `latest`.
    Tag,
    /// A range or a version that our reader of ranges does not take.
    Unknown,
}

/// The text of a range or a tag.
enum Asks<'t> {
    /// Every version, also a pre-release. Only `*` and an empty text are
    /// that: `x` and a blank are ranges, and those leave pre-releases out.
    Any,
    Text(&'t str),
}

impl<'t> Asks<'t> {
    fn of(text: &'t str) -> Self {
        match text.is_empty() || text.trim() == "*" {
            true => Asks::Any,
            false => Asks::Text(text),
        }
    }

    fn fit(&self, ranges: &mut Ranges<'t>, version: &'t str) -> Fit {
        match self {
            Asks::Any => Fit::Inside,
            Asks::Text(text) if ranges.is_tag(text) => Fit::Tag,
            Asks::Text(text) => match ranges.satisfied(text, version) {
                Some(true) => Fit::Inside,
                Some(false) => Fit::Outside,
                None => Fit::Unknown,
            },
        }
    }
}

fn in_range<'t>(ranges: &mut Ranges<'t>, range: &'t str, version: &'t str) -> Fit {
    Asks::of(range).fit(ranges, version)
}

/// What a text of a `package.json` or a lockfile asks for. npm takes the
/// blanks around a range away and no others.
fn asked_by(spec: &str) -> Spec<'_> {
    match classify_spec(spec) {
        found @ (Spec::Range(_) | Spec::Npm(_)) => found,
        found if spec.trim().len() == spec.len() => found,
        _ => Spec::Other(""),
    }
}

/// What an `npm:` text asks for.
enum Alias<'t> {
    /// The package, as the rows have it, and the text of its range or tag as
    /// written: a blank is another range than nothing at all.
    Package(&'t str, &'t str),
    /// npm reads the range, but it has a form of which the rows say that they
    /// do not know it, such as `npm:a@==1`.
    NotKnown,
    /// npm refuses it.
    Refused,
}

impl<'t> Alias<'t> {
    fn of(spec: &'t str) -> Self {
        let target = spec.strip_prefix("npm:").unwrap_or(spec);
        if let Some((name, _)) = npm_alias(spec) {
            return match target.strip_prefix(name) {
                Some("") => Alias::Package(name, ""),
                Some(rest) => match rest.strip_prefix('@') {
                    Some(range) => Alias::Package(name, range),
                    // A blank after the name.
                    None => Alias::Refused,
                },
                None => Alias::Refused,
            };
        }
        match name_and_range(target).map(|(_, range)| semver::Meaning::of(range)) {
            Some(semver::Meaning::Range(_) | semver::Meaning::Tag) => Alias::NotKnown,
            Some(semver::Meaning::Unclear) | None => Alias::Refused,
        }
    }
}
