//! Rush keeps the settings of pnpm for its projects in files of its own: the
//! hooks (`.pnpmfile.cjs`), the overrides and the package extensions of
//! `pnpm-config.json`. They are in `common/config/rush` beside the
//! `rush.json`, or in `common/config/subspaces/<name>`. Here is only what they
//! may change in the projects that the `rush.json` lists; each of these
//! projects has a note then. Of a `rush.json` that is there and not read (a
//! link, too large, no JSON) it is not known which ones it lists, nor for which
//! tool: every package below it has the note then, but for the autoinstallers.

use super::*;

const PLACES: [&str; 2] = ["common/config/rush/", "common/config/subspaces/"];
const CONFIG: &str = "pnpm-config.json";
const HOOKS: [&str; 3] = [".pnpmfile.cjs", "pnpmfile.js", ".pnpmfile-subspace.cjs"];

/// The folder of the `rush.json` that the settings in `path` are for.
fn root_of(path: &str) -> Option<&str> {
    let file = basename(path);
    if file != CONFIG && !HOOKS.contains(&file) {
        return None;
    }
    let dir = &path[..path.len() - file.len()];
    let root = PLACES.iter().find_map(|place| {
        let at = dir.rfind(place)?;
        let rest = &dir[at + place.len()..];
        // `rush/`, or `subspaces/<name>/`.
        let depth = usize::from(place.ends_with("subspaces/"));
        (rest.matches('/').count() == depth).then(|| &dir[..at])
    })?;
    (root.is_empty() || root.ends_with('/')).then(|| root.trim_end_matches('/'))
}

/// Whether the package in `dir` is an autoinstaller of the Rush in `root`:
/// what the commands of Rush run with. It is no project, and Rush installs it by
/// itself, without the settings for the projects.
fn is_autoinstaller(root: &str, dir: &str) -> bool {
    let below = crate::folders::from_folder(root, dir);
    let name = below.strip_prefix("common/autoinstallers/");
    name.is_some_and(|n| !n.is_empty() && !n.contains('/'))
}

/// Whether `path` is a file of Rush that is read here.
pub(crate) fn is_file(path: &str) -> bool {
    basename(path) == "rush.json" || root_of(path).is_some()
}

/// `text` without the comments and the commas before a closing bracket that
/// Rush allows in its JSON. Every line stays where it is.
fn plain_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // A comma that waits for what comes after it, with the space between.
    let mut held: Option<String> = None;
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if quoted {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => quoted = false,
                _ => {}
            }
            continue;
        }
        let mut space = |out: &mut String, c: char| match &mut held {
            Some(h) => h.push(c),
            None => out.push(c),
        };
        match (c, chars.peek()) {
            ('/', Some('/')) => while chars.next_if(|c| *c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if c == '\n' {
                        space(&mut out, c);
                    }
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            (c, _) if c.is_whitespace() => space(&mut out, c),
            (',', _) if held.is_none() => held = Some(String::new()),
            (c, _) => {
                if let Some(rest) = held.take() {
                    if !matches!(c, '}' | ']') {
                        out.push(',');
                    }
                    out.push_str(&rest);
                }
                quoted = c == '"';
                out.push(c);
            }
        }
    }
    if held.is_some() {
        out.push(',');
    }
    out
}

/// What the settings of one `rush.json` may change.
#[derive(Debug, Default)]
struct Settings {
    /// In every project.
    all: BTreeSet<&'static str>,
    /// The packages of the repository that get another dependency.
    extended: HashSet<String>,
}

impl Settings {
    fn read(&mut self, v: &Value, manager: Manager) {
        let filled = |v: Option<&Value>| match v {
            None | Some(Value::Null) => false,
            Some(Value::Object(o)) => !o.is_empty(),
            Some(_) => true,
        };
        match v.get("globalOverrides") {
            Some(Value::Object(all)) => {
                let same = |(key, spec): (&String, &Value)| {
                    let keeps = || {
                        let (key, spec) = (override_key(key)?, spec.as_str()?);
                        Some(keeps(key, spec, &[], manager, &HashMap::new()))
                    };
                    keeps() == Some(true)
                };
                if !all.iter().all(same) {
                    self.all.insert(not_in_full::ELSEWHERE);
                }
            }
            other if filled(other) => {
                self.all.insert(not_in_full::SECTION);
            }
            _ => {}
        }
        let extensions = v.get("globalPackageExtensions");
        for (key, e) in extensions.and_then(Value::as_object).into_iter().flatten() {
            if ADDS.iter().any(|k| filled(e.get(k))) {
                match override_key(key) {
                    Some(name) => {
                        let name = Coordinate::new(Ecosystem::Npm, name).name;
                        self.extended.insert(name);
                    }
                    None => {
                        self.all.insert(not_in_full::SECTION);
                    }
                }
            }
        }
        // Settings of pnpm as it reads them itself.
        for key in ["unsupportedPackageJsonSettings", "pnpmWorkspaceSettings"] {
            if filled(v.get(key)) {
                self.all.insert(not_in_full::SECTION);
            }
        }
    }
}

/// The projects of one `rush.json`, for pnpm.
#[derive(Debug)]
struct Project {
    /// The folder of the `rush.json`.
    root: String,
    folders: HashSet<String>,
    manager: Manager,
}

/// What Rush may change, by the folder of the project: the notes that it has,
/// and the names of packages that get another dependency.
#[derive(Debug, Default)]
pub(super) struct Rush {
    projects: Vec<Project>,
    settings: HashMap<String, Settings>,
    /// The places in `projects` of those that list a folder.
    of: HashMap<String, Vec<usize>>,
    /// The folders with a `rush.json` that was not read and with settings, by
    /// the length of their path: only one folder above a package has it.
    unread: HashMap<usize, HashSet<String>>,
}

/// What a `rush.json` says.
enum Read {
    Projects(Project),
    /// It is for a tool without these settings.
    Other,
    Unread,
}

const PNPM: Manager = Manager {
    of: BuildSystem::Pnpm,
    known: true,
    word: Word::Package,
    major: None,
    // Its settings are not in a `pnpm-workspace.yaml`.
    release: None,
    pre: false,
};

impl Rush {
    /// Why the dependencies of the package `name` in `dir` are not certain.
    pub(super) fn notes(&self, dir: &str, name: Option<&str>) -> BTreeSet<&'static str> {
        let name = name.map(|n| Coordinate::new(Ecosystem::Npm, n).name);
        let mut out = BTreeSet::new();
        let listed = self.of.get(dir).into_iter().flatten();
        let listed = listed.filter_map(|i| Some(self.projects.get(*i)?.root.as_str()));
        let above = (!self.unread.is_empty()).then(|| ups(dir).skip(1));
        let above = above.into_iter().flatten().filter(|root| {
            let same = self.unread.get(&root.len());
            same.is_some_and(|all| all.contains(*root)) && !is_autoinstaller(root, dir)
        });
        for root in listed.chain(above.take(MAX_ROOTS)) {
            let Some(s) = self.settings.get(root) else {
                continue;
            };
            out.extend(&s.all);
            if name.as_ref().is_some_and(|n| s.extended.contains(n)) {
                out.insert(not_in_full::SECTION);
            }
        }
        out
    }
}

impl Extractor<'_> {
    pub(super) fn read_rush(&mut self) -> Rush {
        let mut out = Rush::default();
        let files = self.input.files;
        let not_given = self.input.unread.iter();
        let not_given = not_given.filter(|p| basename(p) == "rush.json");
        let mut unread: HashSet<String> = not_given.map(|p| dirname(p).to_string()).collect();
        for (i, f) in files.iter().enumerate() {
            if basename(&f.path) == "rush.json" {
                match self.read_rush_json(i, f) {
                    Read::Projects(p) => out.projects.push(p),
                    Read::Other => {}
                    Read::Unread => {
                        unread.insert(dirname(&f.path).to_string());
                    }
                }
            }
        }
        for (i, p) in out.projects.iter().enumerate() {
            for folder in &p.folders {
                let all = out.of.entry(folder.clone()).or_default();
                // More than a few are of no use to anybody.
                if all.len() < MAX_ROOTS {
                    all.push(i);
                }
            }
        }
        let managers: HashMap<String, Manager> = out
            .projects
            .iter()
            .map(|p| (p.root.clone(), p.manager))
            .chain(unread.iter().map(|root| (root.clone(), PNPM)))
            .collect();
        for (i, f) in files.iter().enumerate() {
            let Some((root, manager)) = root_of(&f.path).and_then(|r| managers.get_key_value(r))
            else {
                continue;
            };
            let settings = out.settings.entry(root.clone()).or_default();
            if basename(&f.path) != CONFIG {
                settings.all.insert(not_in_full::HOOKS);
                continue;
            }
            match self.read_rush_file(i, f) {
                Some(v) => settings.read(&v, *manager),
                None => {
                    settings.all.insert(not_in_full::SECTION);
                }
            }
        }
        for path in self.input.unread {
            let Some(root) = root_of(path).filter(|r| managers.contains_key(*r)) else {
                continue;
            };
            let settings = out.settings.entry(root.to_string()).or_default();
            settings.all.insert(match basename(path) == CONFIG {
                true => not_in_full::SECTION,
                false => not_in_full::HOOKS,
            });
        }
        for root in unread.into_iter().filter(|r| out.settings.contains_key(r)) {
            out.unread.entry(root.len()).or_default().insert(root);
        }
        out
    }

    fn read_rush_file(&mut self, i: usize, f: &SourceFile) -> Option<Value> {
        let text = std::str::from_utf8(&f.bytes);
        let Ok(text) = text else {
            let message = "not UTF-8";
            self.diag(i, None, Severity::Warn, DiagCode::NotUtf8, message);
            return None;
        };
        let text = plain_json(text.strip_prefix('\u{feff}').unwrap_or(text));
        Some(self.read_json(i, &text)?.0)
    }

    fn read_rush_json(&mut self, i: usize, f: &SourceFile) -> Read {
        let Some(v) = self.read_rush_file(i, f) else {
            return Read::Unread;
        };
        // With npm or yarn it has no such settings.
        let Some(version) = v.get("pnpmVersion").and_then(Value::as_str) else {
            return Read::Other;
        };
        let end = version.find(|c: char| !c.is_ascii_digit());
        let major = version[..end.unwrap_or(version.len())].parse().ok();
        let root = dirname(&f.path).to_string();
        let projects = v.get("projects").and_then(Value::as_array);
        let folders = projects.into_iter().flatten().filter_map(|p| {
            let folder = p.get("projectFolder")?.as_str()?;
            join_rel(&root, folder)
        });
        Read::Projects(Project {
            folders: folders.collect(),
            manager: Manager { major, ..PNPM },
            root,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_of_rush_belong_to_its_root() {
        for (path, root) in [
            ("common/config/rush/pnpm-config.json", Some("")),
            ("a/b/common/config/rush/.pnpmfile.cjs", Some("a/b")),
            ("common/config/subspaces/x/pnpm-config.json", Some("")),
            ("common/config/subspaces/x/.pnpmfile-subspace.cjs", Some("")),
            ("common/config/subspaces/pnpm-config.json", None),
            ("common/config/subspaces/x/y/pnpm-config.json", None),
            ("common/config/rush/x/pnpm-config.json", None),
            ("uncommon/config/rush/pnpm-config.json", None),
            ("common/config/rush/other.json", None),
            (".pnpmfile.cjs", None),
        ] {
            assert_eq!(root_of(path), root, "{path}");
        }
    }

    #[test]
    fn the_json_of_rush_has_comments_and_commas() {
        for (text, want) in [
            ("{}", "{}"),
            ("{\"a\": 1, // x\n}", "{\"a\": 1 \n}"),
            ("{\"a\": [1,/* , \n */ 2 , ], }", "{\"a\": [1,\n 2  ] }"),
            (r#"{"a": "/*,}//\",]"}"#, r#"{"a": "/*,}//\",]"}"#),
            ("[1,,2]", "[1,,2]"),
            ("/* never closed", ""),
        ] {
            assert_eq!(plain_json(text), want, "{text}");
        }
    }
}
