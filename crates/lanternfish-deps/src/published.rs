//! `published_form`: whether a module's published artifact keeps a
//! source-declared dependency (design `docs/design/serving-incremental.md`
//! §7). Static only: no build tool, package manager or script runs.
//!
//! Maven verdicts need the parent chain and are set inside the Maven
//! extractor ([`crate::jvm`]). [`annotate`] runs at the end of every parser
//! group's `parse` and settles every other row:
//!
//! - rows whose scope never reaches a published artifact (test, dev, build,
//!   build-plugin, other) carry no verdict;
//! - transitive pins (lockfile entries) are `unchecked` / `lockfile_pin`;
//! - Go: `go.mod` is published verbatim, so `confirmed` (`// indirect`
//!   requirements included);
//! - Cargo: `cargo publish` keeps normal dependencies, so `confirmed` when
//!   the row has a version requirement (a path- or git-only dependency
//!   cannot be published as written: `computed_config`);
//! - npm: a literal `package.json` is published as written, so `confirmed`,
//!   unless it is `"private"` (`not_published`) or a `prepack` / `prepare` /
//!   `prepublish` / `prepublishOnly` script may rewrite it
//!   (`dynamic_metadata`);
//! - Python: a static PEP 621 `[project]` table is `confirmed`; `dynamic`
//!   dependencies and `setup.py` are `dynamic_metadata`;
//! - everything else (Gradle, NuGet, Bazel, git submodules, requirements
//!   files, Poetry tables) is `unchecked` / `not_computed` until a rule is
//!   written for it. NuGet `PrivateAssets="all"` rows are already in the
//!   build scope and carry no verdict.
//!
//! A verdict never filters anything: it annotates the edge.

use std::collections::HashMap;

use serde_json::Value;

use crate::model::{DepSource, Ecosystem, Published, PublishedForm, published_why as why};
use crate::parser::{ParseInput, ParseOutput};

/// npm lifecycle scripts that run on `npm publish` / `npm pack` before the
/// tarball is made, and so may rewrite `package.json`.
const NPM_PUBLISH_SCRIPTS: [&str; 4] = ["prepack", "prepare", "prepublish", "prepublishOnly"];

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// The npm verdict of one `package.json`.
fn npm_verdict(bytes: &[u8]) -> Published {
    let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    };
    let private = match v.get("private") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    };
    if private {
        return Published::unchecked(why::NOT_PUBLISHED, Vec::new());
    }
    let scripts = v.get("scripts").and_then(Value::as_object);
    if scripts.is_some_and(|s| NPM_PUBLISH_SCRIPTS.iter().any(|k| s.contains_key(*k))) {
        return Published::unchecked(why::DYNAMIC_METADATA, Vec::new());
    }
    Published::confirmed(Vec::new())
}

/// Settle the verdict of every row of `out` that the group's parser left
/// unset, and clear the verdict of rows whose scope is not publishable.
pub fn annotate(input: &ParseInput<'_>, out: &mut ParseOutput) {
    let mut per_file: HashMap<&str, Published> = HashMap::new();
    for f in input.files {
        let v = match basename(&f.path) {
            "package.json" => npm_verdict(&f.bytes),
            "pyproject.toml" => match std::str::from_utf8(&f.bytes) {
                Ok(t) => crate::python_dotnet::pyproject_published(t, input.limits.max_nesting),
                Err(_) => Published::unchecked(why::COMPUTED_CONFIG, Vec::new()),
            },
            "setup.py" => Published::unchecked(why::DYNAMIC_METADATA, Vec::new()),
            _ => continue,
        };
        per_file.insert(f.path.as_str(), v);
    }
    for d in &mut out.dependencies {
        if !d.scope.publishable() {
            d.published = None;
            continue;
        }
        if d.published.is_some() {
            continue;
        }
        let eco = d.coordinate.ecosystem;
        d.published = Some(if d.source == DepSource::Locked {
            Published::unchecked(why::LOCKFILE_PIN, Vec::new())
        } else {
            match eco {
                Ecosystem::Go => Published::confirmed(Vec::new()),
                _ if d.source == DepSource::Indirect => {
                    Published::unchecked(why::LOCKFILE_PIN, Vec::new())
                }
                Ecosystem::Cargo => {
                    if d.constraint.is_some() {
                        Published::confirmed(Vec::new())
                    } else {
                        Published::unchecked(why::COMPUTED_CONFIG, Vec::new())
                    }
                }
                Ecosystem::Npm | Ecosystem::Pypi => per_file
                    .get(d.provenance.path.as_str())
                    .cloned()
                    .unwrap_or_else(|| Published::unchecked(why::NOT_COMPUTED, Vec::new())),
                _ => Published::unchecked(why::NOT_COMPUTED, Vec::new()),
            }
        });
    }
}

/// The worst of two forms: `differs` < `unchecked` < `confirmed`.
pub fn worst(a: PublishedForm, b: PublishedForm) -> PublishedForm {
    a.min(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_rules() {
        assert_eq!(
            npm_verdict(br#"{"name":"a","dependencies":{"x":"1"}}"#).form,
            PublishedForm::Confirmed
        );
        let p = npm_verdict(br#"{"name":"a","private":true}"#);
        assert_eq!(p.why.as_deref(), Some(why::NOT_PUBLISHED));
        let p = npm_verdict(br#"{"name":"a","scripts":{"prepack":"node strip.js"}}"#);
        assert_eq!(p.why.as_deref(), Some(why::DYNAMIC_METADATA));
        // A test script is not a publish script: near-miss stays confirmed.
        let p = npm_verdict(br#"{"name":"a","scripts":{"test":"jest","build":"tsc"}}"#);
        assert_eq!(p.form, PublishedForm::Confirmed);
    }

    #[test]
    fn pyproject_rules() {
        let v = |t: &str| crate::python_dotnet::pyproject_published(t, 64);
        let p = v("[project]\nname = \"x\"\ndependencies = [\"a\"]\n");
        assert_eq!(p.form, PublishedForm::Confirmed);
        let p = v("[project]\nname = \"x\"\ndynamic = [\"version\", \"dependencies\"]\n");
        assert_eq!(p.why.as_deref(), Some(why::DYNAMIC_METADATA));
        // Near-miss: only the version is dynamic.
        let p = v("[project]\nname = \"x\"\ndynamic = [\n  \"version\",\n]\n");
        assert_eq!(p.form, PublishedForm::Confirmed);
        let p = v("[tool.poetry]\nname = \"x\"\n[tool.poetry.dependencies]\na = \"1\"\n");
        assert_eq!(p.why.as_deref(), Some(why::NOT_COMPUTED));
    }

    #[test]
    fn worst_orders_differs_first() {
        use PublishedForm::*;
        assert_eq!(worst(Confirmed, Unchecked), Unchecked);
        assert_eq!(worst(Unchecked, Differs), Differs);
        assert_eq!(worst(Confirmed, Confirmed), Confirmed);
    }
}
