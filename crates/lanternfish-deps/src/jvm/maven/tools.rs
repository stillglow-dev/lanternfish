//! What a Maven build itself runs with, when more than one place says it: the
//! dependencies of a plugin, the annotation processors that it is configured
//! with, and the build extensions.
//!
//! Measured with Maven 3.8.8, 3.9.11 and 4.0.0-rc-5:
//!
//! - A plugin that a POM has twice is one for Maven 3, with the dependencies
//!   of both; of two for one package the last counts. Maven 4 takes no such
//!   POM, unless the two name the plugin in two ways: then it does the same.
//! - What a profile has replaces that of its POM.
//! - `<plugins>` stands above `<pluginManagement>`, also when it is the
//!   `<plugins>` of a parent and the `<pluginManagement>` of a child.
//! - Otherwise a child replaces what a parent writes alike. What is written in
//!   another way is there beside it, and so are two for one package in one
//!   list. The plugin then gets one of them. Maven 3 can also leave both
//!   where `<plugins>` and `<pluginManagement>` write a name alike that has a
//!   property.
//! - Of two lists of annotation processors one counts, as a whole. Item by item
//!   the one of the child replaces that of the parent, whatever their names are,
//!   unless one of the two says otherwise (`combine.children="append"`): the
//!   attribute of the parent counts for the child, and then all of both are
//!   there. A parent that is not here can have it.
//! - When `<plugins>` names one plugin in two ways, each of the two gets what
//!   `<pluginManagement>` has before they are made one.

use std::collections::{HashMap, HashSet};

use crate::jvm::{can_stand_for, xml};
use crate::work::step;

/// Where something stands that the build runs with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOf {
    /// The group and the artifact of the plugin, as they are written. `None`
    /// for a build extension.
    pub plugin: Option<(String, String)>,
    /// Which `<plugin>` of its list that is.
    pub nth: usize,
    /// In `<pluginManagement>`.
    pub managed: bool,
    /// An annotation processor.
    pub path: bool,
    /// One whose list nothing says to merge in another way.
    pub whole: bool,
}

impl ToolOf {
    /// Whether its list says itself that what a parent has is there too, or may
    /// be.
    pub(crate) fn is_merged(&self) -> bool {
        self.path && !self.whole
    }
}

/// The elements of `<project>` or `<profile>` that name what the build runs
/// with: the `<dependencies>` of a plugin, the annotation processors that the
/// compiler plugin is configured with, both in `<pluginManagement>` too, and
/// the `<build><extensions>`. None has a default group or takes a version
/// from `dependencyManagement`.
pub(crate) fn build_classpath(section: &xml::Element) -> Vec<(&xml::Element, ToolOf)> {
    let mut out: Vec<(&xml::Element, ToolOf)> = Vec::new();
    for (at, managed) in [
        (&["build", "plugins"][..], false),
        (&["build", "pluginManagement", "plugins"], true),
    ] {
        let plugins = section.path(at).into_iter();
        let plugins = plugins.flat_map(|ps| ps.children_named("plugin"));
        for (nth, p) in plugins.enumerate() {
            let text = |s: &str| p.text_of(s).map(str::to_string);
            let group = text("groupId").unwrap_or_else(|| "org.apache.maven.plugins".into());
            let of = |path: bool| ToolOf {
                plugin: Some((group.clone(), text("artifactId").unwrap_or_default())),
                nth,
                managed,
                path,
                whole: false,
            };
            if let Some(ds) = p.child("dependencies") {
                let all = ds.children_named("dependency");
                out.extend(all.map(|d| (d, of(false))));
            }
            let executions = p.child("executions").into_iter();
            let executions = executions.flat_map(|x| x.children_named("execution"));
            for c in std::iter::once(p)
                .chain(executions)
                .filter_map(|x| x.path(&["configuration", "annotationProcessorPaths"]))
            {
                out.extend(c.children.iter().map(|d| {
                    let whole = !c.combined && !d.combined;
                    (d, ToolOf { whole, ..of(true) })
                }));
            }
        }
    }
    if let Some(xs) = section.path(&["build", "extensions"]) {
        let all = xs.children_named("extension");
        out.extend(all.map(|x| (x, ToolOf::default())));
    }
    out
}

/// One such file, with its properties.
#[derive(Debug)]
pub(crate) struct Used<'d> {
    pub(crate) of: &'d ToolOf,
    /// The plugin, and the file for it: [`file_of`] with the name before it.
    pub(crate) plugin: String,
    pub(crate) file: String,
    /// See [`files_of`].
    pub(crate) second: Option<String>,
    /// All of its name as it is written.
    pub(crate) raw: String,
    pub(crate) version: Option<&'d str>,
    /// How far up its POM is, the module first.
    pub(crate) link: usize,
    /// The profile that it is in, and whether that can be active.
    pub(crate) profile: Option<usize>,
    pub(crate) auto: bool,
    /// Its name, or that of the plugin, is not known: `plugin` and `file` have
    /// the text as it is written.
    pub(crate) vague: bool,
}

/// Most entries for one file, or processors of one plugin, that are compared,
/// and most entries whose name is not known.
const MAX_SAME: usize = 32;

impl Used<'_> {
    /// The files that it can be. All processors of a plugin are one list.
    fn files(&self) -> impl Iterator<Item = &str> {
        let second = self.second.as_deref().filter(|_| !self.of.path);
        let first = if self.of.path { "" } else { self.file.as_str() };
        std::iter::once(first).chain(second)
    }

    /// Whether both are processors that are there together. `merged`: a list
    /// for the plugin says so, which then counts for all of them.
    fn merges_with(&self, y: &Used<'_>, merged: bool) -> bool {
        self.of.path && y.of.path && (merged || self.element() == y.element())
    }

    /// The `<plugin>` that it is in.
    fn element(&self) -> (usize, Option<usize>, bool, usize) {
        (self.link, self.profile, self.of.managed, self.of.nth)
    }

    /// Whether `y` can count in the place of `self`, which the module has.
    /// `twice`: the module names the plugin in two ways; `merged`: see
    /// [`Self::merges_with`].
    fn yields_to(&self, y: &Used<'_>, twice: bool, merged: bool) -> bool {
        let path = self.of.path;
        // Each in one list, or in two that are put together: see `clashes`.
        if self.merges_with(y, merged) {
            return y.profile.is_none() || y.auto || y.profile == self.profile;
        }
        // Both are there.
        let computed = self.of.managed != y.of.managed && self.raw.contains("${");
        let beside = !path && (self.raw != y.raw || computed);
        if self.element() == y.element() {
            return !path;
        }
        // One that nothing makes active.
        if y.profile.is_some() && !y.auto && y.profile != self.profile {
            return false;
        }
        twice || beside || self.replaced_by(y)
    }

    /// Whether `y`, in another place, stands above `self` when both are written
    /// alike.
    fn replaced_by(&self, y: &Used<'_>) -> bool {
        let later = match (self.profile, y.profile) {
            _ if y.link > 0 => false,
            (None, _) => true,
            (Some(_), None) => false,
            (Some(i), Some(j)) => i <= j,
        };
        match (self.of.managed, y.of.managed) {
            (true, false) => true,
            (false, true) => false,
            _ => later,
        }
    }
}

/// By place in `all`: which of those of the module can have another version
/// than they say, and the first link up to which that is so. `all`: the
/// nearest POM first. `twice`: the plugins of the module that `<plugins>` names
/// in two ways, and the first link up to which it does.
pub(crate) fn clashes(all: &[Used<'_>], twice: &HashMap<String, usize>) -> HashMap<usize, usize> {
    let mut same: HashMap<(&str, bool, &str), Vec<usize>> = HashMap::new();
    let mut lists: HashSet<_> = HashSet::new();
    // The versions of one processor in one list, each once.
    let mut versions: HashMap<_, Vec<Option<&str>>> = HashMap::new();
    for (i, x) in all.iter().enumerate() {
        step(1);
        for file in x.files() {
            let of = same.entry((&x.plugin, x.of.path, file)).or_default();
            // One processor stands for its list.
            let last = of.last().and_then(|&l| all.get(l));
            let listed = x.of.path && last.is_some_and(|l| l.element() == x.element());
            if of.len() <= MAX_SAME && !listed {
                of.push(i);
            }
        }
        if x.of.path {
            lists.insert((x.element(), x.file.as_str(), x.version));
            let of = versions.entry((x.element(), x.file.as_str())).or_default();
            // Two are enough to say that there is another one.
            if of.len() < 2 && !of.contains(&x.version) {
                of.push(x.version);
            }
        }
    }
    let merged = all.iter().filter(|x| x.of.is_merged());
    let merged: HashSet<&str> = merged.map(|x| x.plugin.as_str()).collect();
    let vague: Vec<&Used<'_>> = all.iter().filter(|x| x.vague).take(MAX_SAME + 1).collect();
    let mut out = HashMap::new();
    for (i, x) in all.iter().enumerate().take_while(|(_, x)| x.link == 0) {
        let two = twice.get(&x.plugin);
        let merged = x.of.path && merged.contains(x.plugin.as_str());
        // Up to where `y` is there and can count.
        let upto = |y: &Used<'_>| match two {
            _ if x.yields_to(y, false, merged) => Some(y.link),
            Some(&two) if x.yields_to(y, true, merged) => Some(y.link.max(two)),
            _ => None,
        };
        let of = x.files().filter_map(|file| {
            let of = same.get(&(x.plugin.as_str(), x.of.path, file));
            of.map(Vec::as_slice)
        });
        let other = |y: &Used<'_>| match x.of.path {
            true => {
                let of = versions.get(&(y.element(), x.file.as_str()));
                let another = of.is_some_and(|of| of.iter().any(|v| *v != x.version));
                // One that replaces the list can say so by an attribute too.
                let stays = x.merges_with(y, merged) && !x.replaced_by(y);
                let there = lists.contains(&(y.element(), x.file.as_str(), x.version));
                another || !(stays || there || x.element() == y.element())
            }
            false => x.version != y.version,
        };
        let first = of
            .flat_map(|of| of.iter().enumerate())
            .filter_map(|(k, &j)| {
                let y = all.get(j)?;
                step(1);
                match k >= MAX_SAME {
                    true => Some(y.link),
                    // A list stands for itself too.
                    false => upto(y).filter(|_| (j != i || x.of.path) && other(y)),
                }
            });
        // One whose name is not known can be for the same.
        let second = vague.iter().enumerate().filter_map(|(k, y)| {
            if k >= MAX_SAME {
                return Some(y.link);
            }
            let fits = x.of.path == y.of.path
                && !(x.of.path && x.element() == y.element())
                && !std::ptr::eq(x, *y)
                && (x.of.path || x.version != y.version)
                && can_stand_for(&y.plugin, &x.plugin)
                && (x.of.path || x.files().any(|file| can_stand_for(&y.file, file)));
            upto(y).filter(|_| fits)
        });
        if let Some(link) = first.chain(second).min() {
            out.insert(i, link);
        }
    }
    out
}

/// The file that a dependency with this type and classifier is: Maven takes
/// one version of each. `test-jar` is the jar with the classifier `tests`.
pub(crate) fn file_of(kind: &str, class: &str) -> String {
    let (ext, own) = match kind {
        ""
        | "jar"
        | "bundle"
        | "classpath-jar"
        | "classpath-processor"
        | "ejb"
        | "fatjar"
        | "maven-plugin"
        | "modular-jar"
        | "modular-processor"
        | "processor" => ("jar", ""),
        "ejb-client" => ("jar", "client"),
        "java-source" => ("jar", "sources"),
        "javadoc" => ("jar", "javadoc"),
        "test-jar" => ("jar", "tests"),
        "test-java-source" => ("jar", "test-sources"),
        ext => (ext, ""),
    };
    let class = if class.is_empty() { own } else { class };
    format!("{ext}:{class}")
}

/// [`file_of`] for the text of a POM, and a second one: with an empty
/// `<classifier/>` a `test-jar` is the main jar, but an entry like any other
/// `test-jar` for Maven 4.
pub(crate) fn files_of(kind: &str, class: Option<&str>) -> (String, Option<String>) {
    let first = file_of(kind, class.unwrap_or(""));
    let main = first.split_once(':').map(|(ext, _)| format!("{ext}:"));
    let second = main.filter(|main| class == Some("") && *main != first);
    (first, second)
}

/// The type and the classifier as Maven compares them when it merges two
/// POMs: an empty `<classifier/>` is another one than none for Maven 3.
pub(crate) fn spelled(kind: Option<&str>, class: Option<&str>) -> String {
    let kind = kind.unwrap_or("jar");
    match class {
        Some(c) => format!("{kind}:{c}"),
        None => kind.to_string(),
    }
}

/// Whether another entry can be for the same as one with this type and
/// classifier, and be written in another way. `file`: for the same file, not
/// only for the same type.
pub(crate) fn has_other_spelling(kind: Option<&str>, class: Option<&str>, file: bool) -> bool {
    let computed = |s: Option<&str>| s.is_some_and(|s| s.contains("${"));
    let alias = |k: &str| k != "jar" && file_of(k, "") != format!("{k}:");
    computed(kind) || computed(class) || class == Some("") || (file && kind.is_some_and(alias))
}
