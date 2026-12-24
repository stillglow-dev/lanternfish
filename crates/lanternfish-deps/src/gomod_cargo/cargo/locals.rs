//! The packages of the repository that a `Cargo.lock` has to hold, and what
//! each of them asks for there.
//!
//! Cargo locks the members of a workspace with all their features and all
//! their sections. From there it goes on to every package that is reached by
//! a path, also outside the workspace. Of those it takes neither what is for
//! development nor an optional dependency that no feature turns on. What
//! `[patch]` brings in is held only if something uses it.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{
    Belongs, Kind, Man, Spec, UsedUp, Value, Way, Ways, Work, dep_tables, has_known_types,
    has_only_tables, join, package_version, spec_of,
};

/// The steps for a package that one more lockfile has to hold, and for each of
/// its dependencies: they are looked up there, and compared.
const DEP_STEPS: usize = 24;

/// What a dependency leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum To {
    /// Out of what the snapshot has: a registry or a git repository.
    Elsewhere,
    /// The package of this manifest.
    Here(usize),
    /// A folder whose manifest was not read, or which is not a package.
    Unread,
}

/// One dependency of a manifest, with what it inherits filled in.
#[derive(Debug)]
struct Dep<'t> {
    dev: bool,
    optional: bool,
    to: To,
    /// Those of the workspace's entry and those of the package.
    features: [&'t [Value]; 2],
    default_features: bool,
    name: &'t str,
    wants: Wants<'t>,
}

#[derive(Debug, Clone, Copy)]
enum Wants<'t> {
    /// A range, and where the crate comes from unless `to` says it.
    Crate(Option<&'t str>, join::From<'t>),
    Unclear,
    Nothing,
}

/// What a manifest says of its dependencies and features, read once however
/// many lockfiles have to hold the package.
#[derive(Debug)]
pub(super) struct Asks<'t> {
    in_full: bool,
    deps: Vec<Dep<'t>>,
    by_key: HashMap<&'t str, Vec<usize>>,
    features: HashMap<&'t str, &'t [Value]>,
    /// The optional ones that a feature names as `dep:name`. They are no
    /// features themselves.
    with_dep: HashSet<&'t str>,
    /// Whether what it depends on goes by the features that are turned on.
    has_choices: bool,
    /// Whether it matters in which workspace it is: for what it inherits, and
    /// for what is locked of members only.
    asks_workspace: bool,
    /// Whether it asks for itself, for its own tests.
    tests_itself: bool,
}

impl Asks<'_> {
    /// Whether each feature turns on something that is there. Cargo does not
    /// read the manifest otherwise.
    fn features_are_valid(&self) -> bool {
        let is_optional = |key: &str| {
            let all = self.by_key.get(key);
            all.is_some_and(|all| all.iter().any(|n| self.deps[*n].optional))
        };
        let is_valid = |v: &Value| match v {
            Value::Str(s) => match (s.strip_prefix("dep:"), s.split_once('/')) {
                (Some(key), _) => is_optional(key),
                (None, Some((key, _))) => self
                    .by_key
                    .contains_key(key.strip_suffix('?').unwrap_or(key)),
                (None, None) => {
                    self.features.contains_key(s.as_str())
                        || (is_optional(s) && !self.with_dep.contains(s.as_str()))
                }
            },
            _ => false,
        };
        self.features.values().copied().flatten().all(is_valid)
    }
}

fn asks<'t>(
    ways: &mut Ways<'_, 't>,
    i: usize,
    cut: &HashSet<String>,
    work: &mut Work,
) -> Result<Rc<Asks<'t>>, UsedUp> {
    if let Some(known) = ways.asks.get(&i) {
        return Ok(known.clone());
    }
    let mans = ways.mans;
    let man = &mans[i];
    let mut out = Asks {
        in_full: !cut.contains(&man.file.path) && has_only_tables(man.table),
        deps: Vec::new(),
        by_key: HashMap::new(),
        features: HashMap::new(),
        with_dep: HashSet::new(),
        has_choices: false,
        asks_workspace: man.package.is_some_and(|p| p.table("version").is_some()),
        tests_itself: false,
    };
    for (kind, deps) in dep_tables(man.table) {
        for e in deps.entries() {
            work.spend(1)?;
            let dep = dep(ways, i, kind, &e.key, &e.value, work)?;
            // The crate itself, for its own tests. All that it needs is
            // asked for here anyway.
            if dep.dev && dep.to == To::Here(i) {
                out.tests_itself = true;
                continue;
            }
            out.has_choices |= dep.optional;
            let inherits = spec_of(&e.value).is_some_and(|s| s.workspace);
            out.asks_workspace |= inherits || dep.dev || dep.optional;
            out.by_key.entry(&e.key).or_default().push(out.deps.len());
            out.deps.push(dep);
        }
    }
    match man.table.get("features") {
        None => {}
        Some(Value::Table(all)) => {
            for e in all.entries() {
                let Value::Array(turns_on) = &e.value else {
                    out.in_full = false;
                    continue;
                };
                work.spend(1 + turns_on.len())?;
                out.features.insert(&e.key, turns_on);
                let asks = |v: &Value| matches!(v, Value::Str(s) if s.contains('/'));
                out.has_choices |= turns_on.iter().any(asks);
                let named = |v: &'t Value| match v {
                    Value::Str(s) => s.strip_prefix("dep:"),
                    _ => None,
                };
                out.with_dep.extend(turns_on.iter().filter_map(named));
            }
        }
        Some(_) => out.in_full = false,
    }
    out.in_full &= out.features_are_valid();
    let out = Rc::new(out);
    ways.asks.insert(i, out.clone());
    Ok(out)
}

fn dep<'t>(
    ways: &mut Ways<'_, 't>,
    i: usize,
    kind: Kind,
    key: &'t str,
    value: &'t Value,
    work: &mut Work,
) -> Result<Dep<'t>, UsedUp> {
    let mans: &[Man<'t>] = ways.mans;
    let man = &mans[i];
    let own = spec_of(value);
    let mut out = Dep {
        dev: kind == Kind::Dev,
        optional: own.is_some_and(|s| s.optional),
        to: To::Elsewhere,
        features: [&[], own.map_or(&[], |s| s.features)],
        default_features: own.and_then(|s| s.default_features).unwrap_or(true),
        name: key,
        wants: Wants::Unclear,
    };
    let inherits = own.is_some_and(|s| s.workspace);
    let stated = if inherits {
        let root = man.root.map_or(man, |r| &mans[r]);
        let all = root.workspace.and_then(|w| w.table("dependencies"));
        let Some(stated) = all.and_then(|w| w.get(key)) else {
            out.wants = Wants::Nothing;
            return Ok(out);
        };
        stated
    } else {
        value
    };
    let clear = has_known_types(value) && has_known_types(stated);
    let Some(spec) = spec_of(stated).filter(|_| clear) else {
        return Ok(out);
    };
    if inherits {
        out.features[0] = spec.features;
        // The package can turn them on again, and cannot turn them off.
        out.default_features = own.and_then(|s| s.default_features) == Some(true)
            || spec.default_features.unwrap_or(true);
    }
    out.name = spec.package.unwrap_or(key);
    if let Some(path) = spec.path {
        let way = match man.root {
            Some(root) if inherits => ways.follow_inherited(root, path, work)?,
            _ => ways.follow(i, path, work)?,
        };
        out.to = package_at(mans, way);
    }
    out.wants = Wants::Crate(spec.version, from(&spec));
    Ok(out)
}

fn package_at(mans: &[Man<'_>], way: Option<Way<'_>>) -> To {
    match way {
        Some(Way::To(j)) if mans[j].name.is_some() => To::Here(j),
        _ => To::Unread,
    }
}

/// Where a crate comes from that is not in a folder.
fn from<'t>(spec: &Spec<'t>) -> join::From<'t> {
    let at = [
        ("branch", spec.branch),
        ("tag", spec.tag),
        ("rev", spec.rev),
    ];
    match spec.git {
        Some(url) => join::From::Git {
            url,
            at: at.iter().find_map(|(k, v)| Some((*k, (*v)?))),
        },
        None => join::From::Registry(match (spec.registry_index, spec.registry) {
            (Some(url), _) => join::Index::At(url),
            (None, None | Some("crates-io")) => join::Index::CratesIo,
            (None, Some(_)) => join::Index::Named,
        }),
    }
}

/// A package on the way.
#[derive(Debug)]
struct Reached<'t> {
    asks: Rc<Asks<'t>>,
    held: join::Held,
    /// All its features and sections count.
    member: bool,
    /// Whether all that decides on its entry can be compared.
    known: bool,
    active: Vec<bool>,
    features: HashSet<&'t str>,
}

/// The packages that one lockfile has to hold.
struct Search<'w, 'm, 't> {
    ways: &'w mut Ways<'m, 't>,
    cut: &'w HashSet<String>,
    work: &'w mut Work,
    held: join::Held,
    /// Those that are locked with all their features and sections.
    members: HashSet<usize>,
    reached: HashMap<usize, Reached<'t>>,
    order: Vec<usize>,
    /// Packages, and features of packages, that are asked for and not gone
    /// into yet.
    next: Vec<(usize, Option<&'t str>)>,
    /// Lists of features that were asked of a package: many packages can
    /// inherit one.
    asked: HashSet<(*const Value, usize)>,
}

impl<'t> Search<'_, '_, 't> {
    fn reach(&mut self, i: usize) -> Result<(), UsedUp> {
        if self.reached.contains_key(&i) {
            return Ok(());
        }
        let asks = asks(self.ways, i, self.cut, self.work)?;
        self.work.spend(DEP_STEPS * (1 + asks.deps.len()))?;
        let belongs = self.ways.mans[i].belongs;
        let member = self.members.contains(&i);
        self.reached.insert(
            i,
            Reached {
                member,
                held: self.held,
                // Cargo refuses a member that is no package.
                known: asks.in_full
                    && self.ways.mans[i].module.is_some()
                    && match belongs {
                        Belongs::Known => true,
                        Belongs::Unclear => !asks.asks_workspace,
                        Belongs::Nowhere => false,
                    },
                active: vec![false; asks.deps.len()],
                features: HashSet::new(),
                asks: asks.clone(),
            },
        );
        self.order.push(i);
        for (n, dep) in asks.deps.iter().enumerate() {
            if member || !(dep.dev || dep.optional) {
                self.activate(i, n)?;
            }
        }
        if member {
            // In order: with too few steps the search ends on the way.
            let mut features: Vec<&str> = asks.features.keys().copied().collect();
            features.sort_unstable();
            self.next.extend(features.into_iter().map(|f| (i, Some(f))));
        }
        Ok(())
    }

    /// Something that decides on the entry of `i` cannot be compared.
    fn doubt(&mut self, i: usize) {
        if let Some(r) = self.reached.get_mut(&i) {
            r.known = false;
        }
    }

    fn activate(&mut self, i: usize, n: usize) -> Result<(), UsedUp> {
        let Some(r) = self.reached.get_mut(&i) else {
            return Ok(());
        };
        if std::mem::replace(&mut r.active[n], true) {
            return Ok(());
        }
        let asks = r.asks.clone();
        let dep = &asks.deps[n];
        if let To::Here(j) = dep.to {
            let default = dep.default_features.then_some("default");
            self.next.push((j, default));
        } else if dep.to == To::Unread {
            self.doubt(i);
        }
        for features in dep.features {
            self.ask(i, dep.to, features)?;
        }
        Ok(())
    }

    /// `i` asks for these features of a dependency.
    fn ask(&mut self, i: usize, to: To, features: &'t [Value]) -> Result<(), UsedUp> {
        if features.is_empty() {
            return Ok(());
        }
        let To::Here(j) = to else {
            // Which packages they bring in is not in the lockfile, and the
            // join says so of every crate from elsewhere.
            self.work.spend(features.len())?;
            if features.iter().any(|f| !matches!(f, Value::Str(_))) {
                self.doubt(i);
            }
            return Ok(());
        };
        if !self.asked.insert((features.as_ptr(), j)) {
            return Ok(());
        }
        self.work.spend(features.len())?;
        for f in features {
            match f {
                Value::Str(f) => self.next.push((j, Some(f))),
                _ => self.doubt(i),
            }
        }
        Ok(())
    }

    /// Go into all that is asked for.
    fn follow(&mut self) -> Result<(), UsedUp> {
        while let Some((i, feature)) = self.next.pop() {
            self.work.spend(1)?;
            self.reach(i)?;
            let (Some(feature), Some(r)) = (feature, self.reached.get_mut(&i)) else {
                continue;
            };
            if !r.features.insert(feature) {
                continue;
            }
            let asks = r.asks.clone();
            if let Some(turns_on) = asks.features.get(feature) {
                self.work.spend(turns_on.len())?;
                for v in *turns_on {
                    match v {
                        Value::Str(s) => self.turn_on(i, &asks, s)?,
                        _ => self.doubt(i),
                    }
                }
            } else if feature != "default" {
                // An optional dependency is a feature as well.
                let is_optional = |n: &usize| asks.deps[*n].optional;
                let own = asks.by_key.get(feature);
                if own.is_some_and(|all| all.iter().any(is_optional))
                    && !asks.with_dep.contains(feature)
                {
                    self.activate_key(i, &asks, feature)?;
                } else {
                    self.doubt(i);
                }
            }
        }
        Ok(())
    }

    /// One entry of a feature: `other`, `dep:name`, `name/feature` or
    /// `name?/feature`.
    fn turn_on(&mut self, i: usize, asks: &Asks<'t>, entry: &'t str) -> Result<(), UsedUp> {
        if let Some(key) = entry.strip_prefix("dep:") {
            return self.activate_key(i, asks, key);
        }
        let Some((key, feature)) = entry.split_once('/') else {
            self.next.push((i, Some(entry)));
            return Ok(());
        };
        // Cargo locks a weak one as if it were on.
        let (key, weak) = match key.strip_suffix('?') {
            Some(key) => (key, true),
            None => (key, false),
        };
        self.activate_key(i, asks, key)?;
        if !weak && asks.features.contains_key(key) {
            self.next.push((i, Some(key)));
        }
        for n in asks.by_key.get(key).map_or(&[][..], Vec::as_slice) {
            self.work.spend(1)?;
            match asks.deps[*n].to {
                To::Here(j) => self.next.push((j, Some(feature))),
                To::Elsewhere => {}
                To::Unread => self.doubt(i),
            }
        }
        Ok(())
    }

    fn activate_key(&mut self, i: usize, asks: &Asks<'t>, key: &str) -> Result<(), UsedUp> {
        let Some(all) = asks.by_key.get(key) else {
            self.doubt(i);
            return Ok(());
        };
        let member = self.members.contains(&i);
        for n in all {
            self.work.spend(1)?;
            if member || !asks.deps[*n].dev {
                self.activate(i, *n)?;
            }
        }
        Ok(())
    }
}

/// What a lockfile has to hold of the repository.
pub(super) struct Locals<'t> {
    pub(super) packages: Vec<join::Package<'t>>,
    /// The place of each manifest among them.
    pub(super) at: HashMap<usize, usize>,
    pub(super) patches: Vec<join::Patch<'t>>,
    /// Whether nothing else decides on what the lockfile holds.
    pub(super) all_known: bool,
}

/// The packages that the lockfile of `members` has to hold. `root`: the
/// manifest beside it, whose `[patch]` counts. `unsure`: packages that may
/// be members or not; what they ask for is compared for them alone.
pub(super) fn locals<'t>(
    ways: &mut Ways<'_, 't>,
    root: Option<usize>,
    members: &[usize],
    unsure: &[usize],
    cut: &HashSet<String>,
    work: &mut Work,
) -> Locals<'t> {
    let mans: &[Man<'t>] = ways.mans;
    let mut search = Search {
        ways,
        cut,
        work,
        held: join::Held::Always,
        members: members.iter().chain(unsure).copied().collect(),
        reached: HashMap::new(),
        order: Vec::new(),
        next: Vec::new(),
        asked: HashSet::new(),
    };
    let mut patches = Vec::new();
    let found = search
        .members(members)
        .and_then(|()| search.patches(root, &mut patches))
        .and_then(|()| search.unsure(unsure));
    let mut out = Locals {
        all_known: found.is_ok(),
        packages: Vec::new(),
        at: HashMap::new(),
        patches: Vec::new(),
    };
    let (reached, order) = (search.reached, search.order);
    for i in &order {
        out.at.insert(*i, out.at.len());
    }
    for i in &order {
        out.packages.push(package(mans, *i, &reached[i], &out.at));
    }
    for i in members.iter().chain(unsure) {
        // The steps were used up before it.
        if !out.at.contains_key(i) {
            out.at.insert(*i, out.packages.len());
            out.packages.push(join::Package {
                name: mans[*i].name,
                version: package_version(mans, *i),
                in_full: !cut.contains(&mans[*i].file.path) && has_only_tables(mans[*i].table),
                known: false,
                has_choices: false,
                tests_itself: false,
                held: join::Held::Unsure,
                declares: dep_tables(mans[*i].table)
                    .iter()
                    .any(|(_, t)| !t.entries().is_empty()),
                declared: Vec::new(),
            });
        }
    }
    for (name, of, spec, to) in patches {
        out.patches.push(join::Patch {
            name,
            of,
            range: spec.version,
            by: match to {
                To::Here(j) => out
                    .at
                    .get(&j)
                    .map_or(join::By::Unread, |p| join::By::Path(*p)),
                To::Unread => join::By::Unread,
                To::Elsewhere => join::By::Other(from(&spec)),
            },
        });
    }
    out
}

type Patches<'t> = Vec<(&'t str, &'t str, Spec<'t>, To)>;

impl<'t> Search<'_, '_, 't> {
    fn members(&mut self, members: &[usize]) -> Result<(), UsedUp> {
        for i in members {
            self.reach(*i)?;
        }
        self.follow()
    }

    fn patches(&mut self, root: Option<usize>, out: &mut Patches<'t>) -> Result<(), UsedUp> {
        self.held = join::Held::IfUsed;
        let mans: &[Man<'t>] = self.ways.mans;
        let Some((root, patch)) = root.and_then(|r| Some((r, mans[r].table.get("patch")?))) else {
            return Ok(());
        };
        let unread = |key: &'t str, of: &'t str| (key, of, Spec::default(), To::Unread);
        let Value::Table(sources) = patch else {
            out.push(unread("", ""));
            return Ok(());
        };
        for source in sources.entries() {
            let Value::Table(crates) = &source.value else {
                out.push(unread("", &source.key));
                continue;
            };
            for e in crates.entries() {
                self.work.spend(1)?;
                let clear = has_known_types(&e.value);
                let Some(spec) = spec_of(&e.value).filter(|_| clear) else {
                    out.push(unread(&e.key, &source.key));
                    continue;
                };
                let mut to = To::Elsewhere;
                if let Some(path) = spec.path {
                    to = package_at(mans, self.ways.follow(root, path, self.work)?);
                }
                if let To::Here(j) = to {
                    self.reach(j)?;
                    self.next.push((j, Some("default")));
                }
                out.push((spec.package.unwrap_or(&e.key), &source.key, spec, to));
            }
        }
        self.follow()
    }

    fn unsure(&mut self, unsure: &[usize]) -> Result<(), UsedUp> {
        self.held = join::Held::Unsure;
        for i in unsure {
            self.reach(*i)?;
        }
        self.follow()
    }
}

fn package<'t>(
    mans: &[Man<'t>],
    i: usize,
    r: &Reached<'t>,
    at: &HashMap<usize, usize>,
) -> join::Package<'t> {
    let active = r.asks.deps.iter().zip(&r.active).filter(|(_, on)| **on);
    join::Package {
        name: mans[i].name,
        version: package_version(mans, i),
        in_full: r.asks.in_full,
        known: r.known,
        has_choices: r.asks.has_choices && !r.member,
        held: r.held,
        declares: !r.asks.deps.is_empty(),
        // Of others Cargo does not lock what is for development.
        tests_itself: r.asks.tests_itself && r.member,
        declared: active
            .map(|(dep, _)| join::Declared {
                name: dep.name,
                wants: match dep.wants {
                    Wants::Nothing => join::Wants::Nothing,
                    Wants::Unclear => join::Wants::Unclear,
                    Wants::Crate(range, from) => join::Wants::Crate {
                        range,
                        from: match dep.to {
                            To::Elsewhere => from,
                            To::Unread => join::From::Path(None),
                            To::Here(j) => join::From::Path(at.get(&j).copied()),
                        },
                    },
                },
            })
            .collect(),
    }
}
