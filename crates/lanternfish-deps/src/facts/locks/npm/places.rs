//! Where the packages of a lockfile are installed, and the walk by which a
//! package finds another one.
//!
//! Keys are read once, into numbered folders and numbered names. A step of
//! a walk then looks up a pair of numbers, and visits only folders that have
//! packages installed in them.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use crate::facts::locks::LockCaps;

/// A numbered folder. The root is [`ROOT`].
pub(super) type Folder = u32;

pub(super) const ROOT: Folder = 0;

/// What the lockfile says about a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    /// Nothing: it is only part of the path of another one.
    Empty,
    /// It holds the entry with this ordinal.
    Entry(u32),
    /// An entry that was skipped. A walk ends here all the same: going on
    /// would find a package that the tool does not use.
    Skipped,
    /// A link to a folder that has no entry.
    BrokenLink,
}

/// Where a walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landing {
    /// At a folder of that name; never [`Slot::Empty`].
    At(Slot),
    /// No folder on the way has the name.
    Nowhere,
    /// More levels than [`LockCaps::walk_levels`].
    TooDeep,
    /// All walks together used up [`LockCaps::walk_lookups`].
    OutOfLookups,
}

#[derive(Debug, Clone, Copy)]
struct Place {
    /// The folder a walk goes to next; `None` at the root and at `..`.
    up: Option<Folder>,
    /// This folder, or the nearest one that a walk reaches from it, that
    /// has packages installed in it. Set by [`Places::finish`].
    nearest: Option<Folder>,
    has_packages: bool,
    /// Whether it is installed in the folder above it, in `node_modules`.
    is_package: bool,
    /// Whether the package in it brings a lockfile of its own.
    locks_below: bool,
    /// Whether it is installed below such a package. Set by
    /// [`Places::finish`].
    is_locked_above: bool,
    /// Whether it is the root, or installed in it or below a package that is.
    /// Set by [`Places::finish`].
    is_below_root: bool,
    slot: Slot,
}

/// One step of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step<'t> {
    /// `..`
    Up,
    /// A plain folder.
    Folder(&'t str),
    /// `node_modules/<name>`
    Package(&'t str),
}

#[derive(Debug)]
pub(super) struct Places<'t> {
    names: HashMap<&'t str, u32>,
    folders: HashMap<(Folder, u32), Folder>,
    packages: HashMap<(Folder, u32), Folder>,
    places: Vec<Place>,
    pub(super) lookups: usize,
}

/// The steps of a key of `packages`. `None` when it is not a path that npm
/// writes: absolute, or with `.`, an empty part, `..` after another part,
/// or `node_modules` without a name.
fn steps(path: &str) -> Option<Vec<Step<'_>>> {
    let mut out: Vec<Step<'_>> = Vec::new();
    let mut parts = path.split('/').scan(0usize, |at, part| {
        let start = *at;
        *at += part.len() + 1;
        Some((start, part))
    });
    if path.is_empty() {
        return Some(out);
    }
    let plain = |p: &str| !matches!(p, "" | "." | ".." | "node_modules");
    while let Some((_, part)) = parts.next() {
        let step = match part {
            ".." if out.last().is_none_or(|s| *s == Step::Up) => Step::Up,
            "node_modules" => {
                let (start, first) = parts.next().filter(|(_, p)| plain(p))?;
                if first.starts_with('@') {
                    let (last, second) = parts.next().filter(|(_, p)| plain(p))?;
                    Step::Package(path.get(start..last + second.len())?)
                } else {
                    Step::Package(first)
                }
            }
            // A drive letter: a path that is not below the root at all.
            _ if out.is_empty() && part.ends_with(':') => return None,
            _ if plain(part) => Step::Folder(part),
            _ => return None,
        };
        out.push(step);
    }
    Some(out)
}

impl<'t> Places<'t> {
    /// The root folder alone.
    pub(super) fn new() -> Self {
        Places {
            names: HashMap::new(),
            folders: HashMap::new(),
            packages: HashMap::new(),
            places: vec![Place {
                up: None,
                nearest: None,
                has_packages: false,
                is_package: false,
                locks_below: false,
                is_locked_above: false,
                is_below_root: true,
                slot: Slot::Empty,
            }],
            lookups: 0,
        }
    }

    fn name(&mut self, name: &'t str) -> u32 {
        let next = self.names.len() as u32;
        *self.names.entry(name).or_insert(next)
    }

    fn step(&mut self, from: Folder, step: Step<'t>) -> Folder {
        let (text, package) = match step {
            Step::Up => ("..", false),
            Step::Folder(f) => (f, false),
            Step::Package(p) => (p, true),
        };
        let key = (from, self.name(text));
        let next = self.places.len() as Folder;
        let map = if package {
            &mut self.packages
        } else {
            &mut self.folders
        };
        match map.entry(key) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) => {
                e.insert(next);
                if package {
                    self.places[from as usize].has_packages = true;
                }
                self.places.push(Place {
                    // `..` is above the root, not below it: a walk that
                    // starts out there never comes to the root's packages.
                    up: (step != Step::Up).then_some(from),
                    nearest: None,
                    has_packages: false,
                    is_package: package,
                    locks_below: false,
                    is_locked_above: false,
                    is_below_root: false,
                    slot: Slot::Empty,
                });
                next
            }
        }
    }

    /// The folder with this path, made if it is new, and the package name
    /// if the path ends in `node_modules/<name>`.
    pub(super) fn add(&mut self, path: &'t str) -> Option<(Folder, Option<&'t str>)> {
        let steps = steps(path)?;
        let folder = steps.iter().fold(ROOT, |at, s| self.step(at, *s));
        let name = match steps.last() {
            Some(Step::Package(p)) => Some(*p),
            _ => None,
        };
        Some((folder, name))
    }

    /// The folder of package `name` installed in `folder`, made if new.
    pub(super) fn add_package(&mut self, folder: Folder, name: &'t str) -> Folder {
        self.step(folder, Step::Package(name))
    }

    /// The folder with this path, if there is one.
    pub(super) fn find(&self, path: &str) -> Option<Folder> {
        steps(path)?.iter().try_fold(ROOT, |at, s| {
            let (text, map) = match s {
                Step::Up => ("..", &self.folders),
                Step::Folder(f) => (*f, &self.folders),
                Step::Package(p) => (*p, &self.packages),
            };
            map.get(&(at, *self.names.get(text)?)).copied()
        })
    }

    pub(super) fn slot(&self, folder: Folder) -> Slot {
        self.places[folder as usize].slot
    }

    pub(super) fn set(&mut self, folder: Folder, slot: Slot) {
        self.places[folder as usize].slot = slot;
    }

    /// The package in this folder brings a lockfile of its own.
    pub(super) fn set_locks_below(&mut self, folder: Folder) {
        self.places[folder as usize].locks_below = true;
    }

    /// Whether a package above this folder brings a lockfile that decides
    /// what is in it.
    pub(super) fn is_locked_above(&self, folder: Folder) -> bool {
        self.places[folder as usize].is_locked_above
    }

    /// Whether this is the root, or the folder of a package that is installed
    /// in it or below another one that is: not in another folder.
    pub(super) fn is_below_root(&self, folder: Folder) -> bool {
        self.places[folder as usize].is_below_root
    }

    /// Each folder of an installed package with the folder that it is installed
    /// in, that of the latter first.
    pub(super) fn installed(&self) -> impl Iterator<Item = (Folder, Folder)> {
        let all = self.places.iter().enumerate();
        all.filter(|(_, p)| p.is_package)
            .filter_map(|(i, p)| Some((i as Folder, p.up?)))
    }

    /// Whether `folder` is that of a package installed in `above`, with no
    /// other one between them.
    pub(super) fn is_directly_in(&self, folder: Folder, above: Folder) -> bool {
        let p = &self.places[folder as usize];
        p.is_package && p.up == Some(above)
    }

    /// Call once every folder is there, before the first walk.
    pub(super) fn finish(&mut self) {
        // A folder is made after the one above it.
        for i in 0..self.places.len() {
            let p = self.places[i];
            self.places[i].nearest = if p.has_packages {
                Some(i as Folder)
            } else {
                p.up.and_then(|u| self.places[u as usize].nearest)
            };
            let above = p.up.filter(|_| p.is_package);
            let above = above.map(|u| self.places[u as usize]);
            self.places[i].is_locked_above =
                above.is_some_and(|a| a.locks_below || a.is_locked_above);
            self.places[i].is_below_root =
                i == ROOT as usize || above.is_some_and(|a| a.is_below_root);
        }
    }

    /// Where a package in `from` finds `name`: installed in its own folder,
    /// or else in the nearest one above that has it.
    pub(super) fn walk(&mut self, from: Folder, name: &str, caps: &LockCaps) -> Landing {
        self.walk_from(self.places[from as usize].nearest, name, caps)
    }

    /// Where a walk goes on to that passes over the package in this folder:
    /// the next one of that name further up.
    pub(super) fn walk_above(&mut self, package: Folder, name: &str, caps: &LockCaps) -> Landing {
        let up = |folder: Folder| self.places[folder as usize].up;
        let start = up(package).and_then(up);
        self.walk_from(
            start.and_then(|u| self.places[u as usize].nearest),
            name,
            caps,
        )
    }

    fn walk_from(&mut self, start: Option<Folder>, name: &str, caps: &LockCaps) -> Landing {
        let Some(&name) = self.names.get(name) else {
            return Landing::Nowhere;
        };
        let mut levels = 0;
        let mut at = start;
        while let Some(folder) = at {
            if levels == caps.walk_levels {
                return Landing::TooDeep;
            }
            if self.lookups >= caps.walk_lookups {
                return Landing::OutOfLookups;
            }
            levels += 1;
            self.lookups += 1;
            if let Some(found) = self.packages.get(&(folder, name)) {
                match self.slot(*found) {
                    Slot::Empty => {}
                    slot => return Landing::At(slot),
                }
            }
            at = self.places[folder as usize]
                .up
                .and_then(|u| self.places[u as usize].nearest);
        }
        Landing::Nowhere
    }
}
