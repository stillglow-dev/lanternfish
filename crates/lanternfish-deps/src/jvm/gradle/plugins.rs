//! The convention scripts by the ids that they have as plugins.
//!
//! Two builds in one repository can each have one of the same id. A script uses that
//! of its own build: the one that stands in the same build logic, then that of the
//! `buildSrc` of the build, then that of a build which the settings include. When none
//! of these is there, or several are, it is not known which one it is.

use std::collections::{HashMap, HashSet};

use super::{Gradle, basename, dirname, join, under};
use crate::work::step;

#[derive(Debug, Default)]
pub(in crate::jvm) struct Conventions {
    /// By id: the folder of the build logic, and the script.
    all: HashMap<String, Vec<(String, usize)>>,
    /// The ids without what the name of a class cannot have.
    classes: HashSet<String>,
}

impl Conventions {
    /// Add the script number `script` at `path`, which is a plugin by the name `id`.
    pub(in crate::jvm) fn add(&mut self, id: String, path: &str, script: usize) {
        let logic = path.split("/src/main/").next();
        let logic = logic.filter(|l| l.len() < path.len()).unwrap_or("");
        self.classes.insert(super::loose(&id));
        let all = self.all.entry(id).or_default();
        all.push((logic.to_string(), script));
    }

    /// Whether some build has one by the name `id`.
    pub(super) fn has(&self, id: &str) -> bool {
        self.all.contains_key(id)
    }

    /// Whether one of them can be the class `name`, see [`super::loose`].
    pub(super) fn has_class(&self, name: &str) -> bool {
        self.classes.contains(name)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = &str> {
        self.all.keys().map(String::as_str)
    }

    /// Every script, once for each of its names.
    pub(in crate::jvm) fn scripts(&self) -> impl Iterator<Item = usize> {
        self.all.values().flatten().map(|x| x.1)
    }
}

/// What [`Conventions::near`] asks a build.
pub(in crate::jvm) trait Builds {
    /// The root of the build that the folder `dir` is in.
    fn root_at(&self, dir: &str) -> String;
    /// The paths of the builds that the settings of `root` include, as written.
    fn included_by(&self, root: &str) -> &[String];
}

impl Builds for Gradle<'_> {
    fn root_at(&self, dir: &str) -> String {
        self.build_root(dir)
    }

    fn included_by(&self, root: &str) -> &[String] {
        self.settings_facts(root)
            .map_or(&[][..], |f| &f.include_builds)
    }
}

impl Conventions {
    /// The convention script that `id` is in a script in the folder `dir`. `Err`: there
    /// are some, and it is not known which one it is.
    pub(in crate::jvm) fn near(
        &self,
        dir: &str,
        id: &str,
        builds: &impl Builds,
    ) -> Result<Option<usize>, ()> {
        let all = match self.all.get(id).map(Vec::as_slice) {
            None => return Ok(None),
            Some([one]) => return Ok(Some(one.1)),
            Some(all) => all,
        };
        step(all.len());
        let one = |test: &dyn Fn(&str) -> bool| -> Option<Result<Option<usize>, ()>> {
            let mut hits = all.iter().filter(|x| test(&x.0));
            let first = hits.next()?;
            Some(match hits.next() {
                None => Ok(Some(first.1)),
                Some(_) => Err(()),
            })
        };
        // A script of the build logic itself.
        let own = one(&|l| under(dir, l) && (l.is_empty() || dir.len() > l.len()) && !l.is_empty());
        if let Some(own) = own {
            return own;
        }
        let root = builds.root_at(dir);
        let src = |l: &str| basename(l) == "buildSrc" && dirname(l) == root;
        if let Some(src) = one(&src) {
            return src;
        }
        let included = builds.included_by(&root).iter();
        let included: Vec<String> = included.filter_map(|b| join(&root, b)).collect();
        let near = |l: &str| basename(l) != "buildSrc" && included.iter().any(|b| under(l, b));
        one(&near).unwrap_or(Err(()))
    }

    /// The one that was found last with the name `id`.
    pub(in crate::jvm) fn last(&self, id: &str) -> Option<usize> {
        self.all.get(id)?.last().map(|x| x.1)
    }
}

impl Gradle<'_> {
    /// See [`Conventions::near`].
    pub(super) fn convention_near(&self, dir: &str, id: &str) -> Result<Option<usize>, ()> {
        self.conventions.near(dir, id, self)
    }

    /// The same for the script number `script`, when that is known.
    pub(super) fn convention_of(&self, script: usize, id: &str) -> Option<usize> {
        let dir = self.scripts.get(script).map(|s| dirname(&s.file.path))?;
        self.convention_near(dir, id).ok().flatten()
    }
}
