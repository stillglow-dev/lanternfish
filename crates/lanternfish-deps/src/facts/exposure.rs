//! `exposure` (design build-facts §3): what a dependency of a published
//! artifact passes on to that artifact's consumers. Derived at query time
//! from the row's scope and its published-form verdict **as the caller
//! sees it** (after `masked_published`), so it is stored nowhere, can never
//! drift from the verdict, and a hidden parent's shade can never show
//! through as `bundled`.
//!
//! Annotate, never filter: no value removes an edge, a dependent or an
//! impact result.

use crate::query::PubVerdict;

/// Consumers compile against it.
pub const TRANSITIVE_COMPILE: &str = "transitive_compile";
/// Consumers get it at run time only.
pub const TRANSITIVE_RUNTIME: &str = "transitive_runtime";
/// Published but not inherited (Maven `optional` / `provided`, npm `peer`,
/// a Maven BOM import or parent).
pub const NOT_TRANSITIVE: &str = "not_transitive";
/// Inherited only under a condition (npm optional, a Cargo feature, a
/// Python extra).
pub const CONDITIONAL: &str = "conditional";
/// Shaded into the artifact (the code may be there; the metadata is not).
pub const BUNDLED: &str = "bundled";
/// Removed from the published metadata.
pub const DROPPED: &str = "dropped";
/// Never part of the published metadata (test, dev, build scopes, or a
/// module that publishes nothing).
pub const NOT_PUBLISHED: &str = "not_published";
/// The published form is not settled.
pub const UNKNOWN: &str = "unknown";

/// Notes that qualify an exposure.
pub mod note {
    /// npm peer: the consumer must provide it.
    pub const PEER_REQUIRED: &str = "peer_required";
    /// Maven `import` / parent rows: version management only.
    pub const VERSION_MANAGEMENT: &str = "version_management";
    /// Cargo optional dependency: behind a feature.
    pub const FEATURE: &str = "feature";
    /// Python optional dependency: behind an extra.
    pub const EXTRA: &str = "extra";
    /// npm `optionalDependencies`: installed when it can be.
    pub const OPTIONAL_INSTALL: &str = "optional_install";
    /// NuGet: only non-code assets (build, analyzers, content) flow.
    pub const NON_CODE_ASSETS: &str = "non_code_assets";
}

/// The exposure of one dependency row of `ecosystem` in `scope` whose
/// caller-visible verdict is `verdict` (`None`: the scope never reaches a
/// published artifact), with an optional note.
pub fn exposure(
    ecosystem: &str,
    scope: &str,
    verdict: Option<&PubVerdict>,
) -> (&'static str, Option<&'static str>) {
    let Some(v) = verdict else {
        return (NOT_PUBLISHED, None);
    };
    match v.form.as_str() {
        "differs" => match v.how.as_deref() {
            Some("bundled") => (BUNDLED, None),
            Some("dropped") => (DROPPED, None),
            // NuGet: only non-code assets (build, analyzers, ...) flow.
            Some("rescoped")
                if v.why.as_deref() == Some(crate::model::published_why::NON_CODE_ASSETS) =>
            {
                (NOT_TRANSITIVE, Some(note::NON_CODE_ASSETS))
            }
            // Published under another scope: Gradle `implementation` ->
            // POM `runtime`, a NuGet partial asset set.
            Some("rescoped") => (TRANSITIVE_RUNTIME, None),
            _ => (UNKNOWN, None),
        },
        "confirmed" => confirmed(ecosystem, scope),
        _ => match v.why.as_deref() {
            Some(crate::model::published_why::NOT_PUBLISHED) => (NOT_PUBLISHED, None),
            _ => (UNKNOWN, None),
        },
    }
}

fn confirmed(ecosystem: &str, scope: &str) -> (&'static str, Option<&'static str>) {
    match scope {
        "compile" => (TRANSITIVE_COMPILE, None),
        "runtime" => (TRANSITIVE_RUNTIME, None),
        "provided" => (NOT_TRANSITIVE, None),
        "peer" => (NOT_TRANSITIVE, Some(note::PEER_REQUIRED)),
        "import" => (NOT_TRANSITIVE, Some(note::VERSION_MANAGEMENT)),
        "optional" => match ecosystem {
            "maven" => (NOT_TRANSITIVE, None),
            "cargo" => (CONDITIONAL, Some(note::FEATURE)),
            "pypi" => (CONDITIONAL, Some(note::EXTRA)),
            "npm" => (CONDITIONAL, Some(note::OPTIONAL_INSTALL)),
            _ => (CONDITIONAL, None),
        },
        _ => (NOT_PUBLISHED, None),
    }
}

/// Rank for "the weakest exposure": what a consumer is least sure to get.
/// Used only to pick one value for an edge folded from several rows.
pub fn rank(e: &str) -> u8 {
    match e {
        DROPPED => 0,
        BUNDLED => 1,
        UNKNOWN => 2,
        NOT_PUBLISHED => 3,
        NOT_TRANSITIVE => 4,
        CONDITIONAL => 5,
        TRANSITIVE_RUNTIME => 6,
        _ => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(form: &str, how: Option<&str>, why: Option<&str>) -> PubVerdict {
        PubVerdict {
            form: form.into(),
            how: how.map(str::to_string),
            why: why.map(str::to_string),
        }
    }

    #[test]
    fn rules() {
        let c = v("confirmed", None, None);
        assert_eq!(exposure("maven", "compile", Some(&c)).0, TRANSITIVE_COMPILE);
        assert_eq!(exposure("maven", "runtime", Some(&c)).0, TRANSITIVE_RUNTIME);
        assert_eq!(exposure("maven", "optional", Some(&c)).0, NOT_TRANSITIVE);
        assert_eq!(exposure("maven", "provided", Some(&c)).0, NOT_TRANSITIVE);
        assert_eq!(
            exposure("npm", "peer", Some(&c)),
            (NOT_TRANSITIVE, Some(note::PEER_REQUIRED))
        );
        assert_eq!(
            exposure("cargo", "optional", Some(&c)),
            (CONDITIONAL, Some(note::FEATURE))
        );
        assert_eq!(
            exposure("pypi", "optional", Some(&c)),
            (CONDITIONAL, Some(note::EXTRA))
        );
        assert_eq!(
            exposure(
                "maven",
                "compile",
                Some(&v("differs", Some("bundled"), None))
            )
            .0,
            BUNDLED
        );
        assert_eq!(
            exposure(
                "maven",
                "compile",
                Some(&v("differs", Some("dropped"), None))
            )
            .0,
            DROPPED
        );
        assert_eq!(
            exposure(
                "gradle",
                "compile",
                Some(&v("differs", Some("rescoped"), None))
            )
            .0,
            TRANSITIVE_RUNTIME
        );
        assert_eq!(
            exposure(
                "nuget",
                "compile",
                Some(&v("differs", Some("rescoped"), Some("non_code_assets")))
            ),
            (NOT_TRANSITIVE, Some(note::NON_CODE_ASSETS))
        );
        // Unsettled forms never claim an exposure.
        assert_eq!(
            exposure(
                "maven",
                "compile",
                Some(&v("unchecked", None, Some("external_parent")))
            )
            .0,
            UNKNOWN
        );
        assert_eq!(
            exposure(
                "npm",
                "compile",
                Some(&v("unchecked", None, Some("not_published")))
            )
            .0,
            NOT_PUBLISHED
        );
        assert_eq!(exposure("npm", "dev", None).0, NOT_PUBLISHED);
    }
}
