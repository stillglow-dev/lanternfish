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

use std::collections::HashMap;

use serde_json::Value;

use super::semver::Meaning;

/// The first version of npm with other rules.
const NEW: u64 = 12;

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

/// What the `.npmrc` of a project sets.
#[derive(Debug, Default)]
struct Settings<'t> {
    allow_git: Option<Allow>,
    allow_remote: Option<Allow>,
    engine_strict: bool,
    extension_file: bool,
    /// `None` within: it is not known which one. Each address is taken apart
    /// here, once for all packages.
    registry: Option<Option<Place<'t>>>,
    /// The registries of scopes, by `@scope`.
    scopes: HashMap<&'t str, Option<Place<'t>>>,
    /// `replace-registry-host`.
    replaces: Option<Option<&'t str>>,
}

impl<'t> Settings<'t> {
    fn read(text: &'t str) -> Self {
        let mut out = Settings::default();
        for line in text.split(['\n', '\r']) {
            let line = line.trim();
            if line.is_empty() || line.starts_with([';', '#']) {
                continue;
            }
            // What follows is in a section, and npm takes no setting from one.
            if line.starts_with('[') && line.ends_with(']') {
                break;
            }
            let (key, value) = match line.split_once('=') {
                Some((key, value)) => (key, plain(value)),
                None => (line, Some("true")),
            };
            let Some(key) = plain(key) else {
                continue;
            };
            // Of two the last one counts. One that is not understood allows
            // nothing.
            let allow = || match value {
                Some("all") => Allow::All,
                Some("root") => Allow::Root,
                _ => Allow::None,
            };
            match key {
                "allow-git" => out.allow_git = Some(allow()),
                "allow-remote" => out.allow_remote = Some(allow()),
                "engine-strict" => out.engine_strict = value == Some("true"),
                // Also one that is empty or not there: npm 12 refuses it.
                "extension-file" => out.extension_file = !matches!(value, Some("null" | "false")),
                "registry" => out.registry = Some(value.and_then(Place::of)),
                "replace-registry-host" => out.replaces = Some(value),
                key => {
                    if let Some(scope) = key.strip_suffix(":registry") {
                        out.scopes.insert(scope, value.and_then(Place::of));
                    }
                }
            }
        }
        out
    }
}

/// A key or a value without its quotes and what is said after it. `None`: it
/// has a variable or something else that is not plain.
fn plain(text: &str) -> Option<&str> {
    let text = text.trim();
    let quoted = ['"', '\'']
        .iter()
        .find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q));
    let text = quoted.unwrap_or_else(|| text.split([';', '#']).next().unwrap_or(text).trim());
    (!text.contains(['\\', '$', '"', '\''])).then_some(text)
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
/// and the last one says that this is an error.
fn stops_new(wanted: &Value) -> bool {
    let all = match wanted {
        Value::Array(all) => all.as_slice(),
        one => std::slice::from_ref(one),
    };
    let on_fail = all.last().and_then(|last| last.get("onFail"));
    let is_error = match on_fail {
        None => true,
        Some(on_fail) => matches!(on_fail.as_str(), Some("error" | "download")),
    };
    let is_npm = |tool: &Value| tool.get("name").and_then(Value::as_str) == Some("npm");
    let leaves_out = |tool: &Value| {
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
    /// `npmrc`: the text of the file beside the `package.json`.
    pub(crate) fn of(engines: Engines, npmrc: Option<&'t str>) -> Self {
        let settings = npmrc.map(Settings::read).unwrap_or_default();
        let by_engines = engines.by_engines && settings.engine_strict && !engines.has_dev_engines;
        Npm {
            is_older: engines.by_dev_engines || by_engines,
            settings,
        }
    }

    /// Whether `.npmrc` names a file with which npm 12 changes packages.
    pub(crate) fn has_extension_file(&self) -> bool {
        self.settings.extension_file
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
            Some(Some(host)) => address.host.eq_ignore_ascii_case(host),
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
        address.is_same_host(&target) && target.is_above(address.path)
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
            return Way::Git;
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

/// The parts of an `https:` or `http:` address.
#[derive(Debug, Clone, Copy)]
struct Place<'t> {
    scheme: &'t str,
    /// With the port, and without a user.
    host: &'t str,
    path: &'t str,
}

impl<'t> Place<'t> {
    fn of(address: &'t str) -> Option<Self> {
        let (scheme, rest) = address.split_once("://")?;
        if !["https", "http"].contains(&scheme) {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (host, path) = rest.split_at(end);
        Some(Place {
            scheme,
            host: host.rsplit_once('@').map_or(host, |(_, host)| host),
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

    fn older(manifest: &str, npmrc: &str) -> bool {
        let manifest = serde_json::from_str(manifest).unwrap();
        Npm::of(Engines::of(&manifest), Some(npmrc)).is_older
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
            ("[x]\nallow-git=all", None),
            ("# allow-git=all", None),
            ("; allow-git=all", None),
            ("allow_git=all", None),
            ("Allow-Git=all", None),
            ("allow-git : all", None),
        ] {
            assert_eq!(Settings::read(text).allow_git, allow, "{text}");
        }
        for (text, has) in [
            ("extension-file=x.cjs", true),
            ("extension-file=", true),
            ("extension-file", true),
            ("extension-file=null", false),
            ("extension-file=false", false),
            ("", false),
        ] {
            assert_eq!(Settings::read(text).extension_file, has, "{text}");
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
            ("replace-registry-host=never", other, false),
            ("replace-registry-host=never", npmjs, true),
            ("allow-remote=all", other, true),
            ("allow-git=all", other, false),
        ] {
            let of = |by_range| {
                Npm::of(Engines::default(), Some(npmrc)).fetches(Fetched {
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
        for (address, way) in [
            ("git+ssh://git@github.com/o/r.git#0123", Way::Git),
            ("git+https://host.example/o/r.git", Way::Git),
            ("git@host.example:o/r.git", Way::Git),
            ("github:o/r", Way::Git),
            ("https://github.com/o/r", Way::Either),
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
