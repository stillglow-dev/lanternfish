//! NuGet published form (design `docs/design/agent-tools.md` §5.2): which
//! `PackageReference` / `ProjectReference` rows of a project the package
//! `dotnet pack` makes keeps as dependencies, and with which assets. Static
//! only: MSBuild metadata is read as literals, never evaluated further.
//!
//! What Microsoft Learn (NuGet PackageReference) states: `IncludeAssets`
//! defaults to `all`, `ExcludeAssets` to `none`, `PrivateAssets` to
//! `contentfiles;analyzers;build`; private assets "will be consumed but
//! won't flow to the parent project"; the asset values are `compile`,
//! `runtime`, `contentFiles`, `build`, `buildMultitargeting`,
//! `buildTransitive`, `analyzers`, `native`, plus `none` and `all`. A
//! package whose nuspec sets `developmentDependency` is kept out of the
//! dependencies of packages that reference it. Package pruning, on by
//! default for every framework of a project that targets .NET 10 or later
//! (.NET 10 SDK), applies `PrivateAssets=all` / `IncludeAssets=none` to a
//! direct reference on the SDK's prune list, which is SDK data, not repo
//! content.
//!
//! **Keep `confirmed` narrow.** `developmentDependency` is a property of the
//! *referenced* package, so a `PackageReference` row whose assets flow is
//! stored as `unchecked` / `package_metadata_unknown` with the verdict it
//! gets when the target is not a development dependency
//! ([`Published::if_not_dev`]); the query layer settles it per caller over
//! the publishers that caller can see, so a hidden fork can never change
//! the answer.

use std::collections::BTreeSet;

use crate::model::{Published, PublishedHow, published_why as why};

/// Every asset name, lowercased.
const ALL_ASSETS: [&str; 8] = [
    "compile",
    "runtime",
    "contentfiles",
    "build",
    "buildmultitargeting",
    "buildtransitive",
    "analyzers",
    "native",
];

/// The default `PrivateAssets`.
const DEFAULT_PRIVATE: [&str; 3] = ["contentfiles", "analyzers", "build"];

/// The asset metadata of one reference item, as written (after property
/// substitution). `None`: not set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AssetMeta {
    pub(crate) include: Option<String>,
    pub(crate) exclude: Option<String>,
    pub(crate) private: Option<String>,
}

/// An asset list: `None` when it is not a literal list of known names.
fn parse_set(s: &str) -> Option<BTreeSet<&'static str>> {
    if s.contains("$(") || s.contains("%(") || s.contains("@(") {
        return None;
    }
    let mut out = BTreeSet::new();
    for part in s.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let p = part.to_ascii_lowercase();
        match p.as_str() {
            "all" => out.extend(ALL_ASSETS),
            "none" => {}
            _ => {
                out.insert(*ALL_ASSETS.iter().find(|a| **a == p)?);
            }
        }
    }
    Some(out)
}

/// `(Include − Exclude) − Private`, or `None` when any part is not literal.
pub(crate) fn flow(meta: &AssetMeta) -> Option<BTreeSet<&'static str>> {
    let include = match &meta.include {
        Some(s) => parse_set(s)?,
        None => ALL_ASSETS.into_iter().collect(),
    };
    let exclude = match &meta.exclude {
        Some(s) => parse_set(s)?,
        None => BTreeSet::new(),
    };
    // An explicit `PrivateAssets` replaces the default; it does not add.
    let private = match &meta.private {
        Some(s) => parse_set(s)?,
        None => DEFAULT_PRIVATE.into_iter().collect(),
    };
    Some(
        include
            .difference(&exclude)
            .copied()
            .filter(|a| !private.contains(a))
            .collect(),
    )
}

/// A literal property of the project, as the evaluator settled it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lit {
    /// Not set.
    Absent,
    /// A literal value, trimmed and lowercased.
    Value(String),
    /// Set, but not to a literal (a raw `$(...)`, or an undecided
    /// conditional assignment).
    Computed,
}

impl Lit {
    /// `Some(true|false)` for a literal Boolean or absent (`absent`), else
    /// `None`.
    pub(crate) fn flag(&self, absent: bool) -> Option<bool> {
        match self {
            Lit::Absent => Some(absent),
            Lit::Value(v) if v == "true" => Some(true),
            Lit::Value(v) if v == "false" => Some(false),
            _ => None,
        }
    }
}

/// What a project's own properties say about packing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectPack {
    /// `IsPackable`.
    pub(crate) is_packable: Lit,
    /// `SuppressDependenciesWhenPacking`.
    pub(crate) suppress: Lit,
    /// Package pruning may apply to some framework of the project.
    pub(crate) pruning: bool,
    /// Ids a literal `PrunePackageReference` item names (lowercased); `*`
    /// for one that is not literal.
    pub(crate) prune_items: Vec<String>,
    /// An `ItemDefinitionGroup` that may set reference metadata.
    pub(crate) item_defs: bool,
    /// `NuspecFile`: when set (literal or not), `dotnet pack` takes the
    /// dependencies and `developmentDependency` from the .nuspec and ignores
    /// the reference items, so no reference row has a rule-based verdict.
    pub(crate) nuspec: Lit,
}

/// Whether `tfm` (a `TargetFramework` alias) is .NET 10 or later.
fn net10_or_later(tfm: &str) -> Option<bool> {
    let t = tfm.trim().to_ascii_lowercase();
    let rest = t.strip_prefix("net")?;
    // `net48` (.NET Framework) has no dot; `netstandard2.0`,
    // `netcoreapp3.1` are not .NET 5+.
    let major = rest.split(['.', '-']).next()?;
    if !rest.contains('.') || major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return Some(false);
    }
    Some(major.parse::<u32>().ok()? >= 10)
}

/// Whether package pruning may apply to the project: its frameworks
/// (`None`: not literal) and `RestoreEnablePackagePruning`.
pub(crate) fn pruning_may_apply(tfms: Option<&[String]>, enable: &Lit) -> bool {
    match enable.flag(false) {
        Some(true) => return true,
        None => return true,
        Some(false) if *enable != Lit::Absent => return false,
        Some(false) => {}
    }
    match tfms {
        // Frameworks not known: pruning may be on.
        None => true,
        Some(ts) => ts.iter().any(|t| net10_or_later(t) != Some(false)),
    }
}

/// Whether `id` could be on an SDK prune list ([T]: a conservative
/// superset by prefix of the ids the shared frameworks' packages use).
fn may_be_pruned(id: &str, prune_items: &[String]) -> bool {
    let l = id.to_ascii_lowercase();
    l.starts_with("system.")
        || l.starts_with("microsoft.")
        || l.starts_with("runtime.")
        || l == "netstandard.library"
        || prune_items.iter().any(|p| p == "*" || *p == l)
}

/// The verdict of a reference whose flowing assets are `flow` and whose
/// target is not a development dependency.
fn by_flow(flow: &BTreeSet<&'static str>) -> Published {
    if flow.contains("compile") {
        Published::confirmed(Vec::new())
    } else if flow.contains("runtime") {
        Published::differs(PublishedHow::Rescoped, why::PARTIAL_ASSETS, Vec::new())
    } else {
        Published::differs(PublishedHow::Rescoped, why::NON_CODE_ASSETS, Vec::new())
    }
}

/// Project-level outcomes that settle every reference row.
fn project_level(p: &ProjectPack) -> Option<Published> {
    if p.item_defs || p.nuspec != Lit::Absent {
        return Some(Published::unchecked(why::COMPUTED_CONFIG, Vec::new()));
    }
    match p.is_packable.flag(true) {
        Some(false) => return Some(Published::unchecked(why::NOT_PUBLISHED, Vec::new())),
        None => return Some(Published::unchecked(why::COMPUTED_CONFIG, Vec::new())),
        Some(true) => {}
    }
    match p.suppress.flag(false) {
        Some(true) => Some(Published::differs(
            PublishedHow::Dropped,
            why::SUPPRESSED_DEPENDENCIES,
            Vec::new(),
        )),
        None => Some(Published::unchecked(why::COMPUTED_CONFIG, Vec::new())),
        Some(false) => None,
    }
}

/// The verdict of a `PackageReference` to `id`. A `conditional` item (its
/// own or its `ItemGroup`'s `Condition` was not decided false; typically a
/// target framework) may be in some packages' dependency groups and not
/// others: `computed_config`, never a definite verdict.
pub(crate) fn package_verdict(
    p: &ProjectPack,
    meta: &AssetMeta,
    id: &str,
    conditional: bool,
) -> Published {
    if let Some(v) = project_level(p) {
        return v;
    }
    if conditional {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    }
    let Some(f) = flow(meta) else {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    };
    if f.is_empty() {
        return Published::differs(PublishedHow::Dropped, why::PRIVATE_ASSETS_ALL, Vec::new());
    }
    if p.pruning && may_be_pruned(id, &p.prune_items) {
        return Published::unchecked(why::PACKAGE_PRUNING, Vec::new());
    }
    pending(by_flow(&f))
}

/// The verdict of a `ProjectReference` whose target project's own
/// `DevelopmentDependency` is `target_dev` (`None`: unknown or outside the
/// snapshot). The target is in the row's own snapshot, so this is settled
/// here. Whether pack honours a referenced project's
/// `DevelopmentDependency` is not documented: a development-dependency
/// target is `package_metadata_unknown`, never a definite `dropped`.
pub(crate) fn project_verdict(
    p: &ProjectPack,
    meta: &AssetMeta,
    target_dev: Option<bool>,
    conditional: bool,
) -> Published {
    if let Some(v) = project_level(p) {
        return v;
    }
    if conditional {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    }
    let Some(f) = flow(meta) else {
        return Published::unchecked(why::COMPUTED_CONFIG, Vec::new());
    };
    if f.is_empty() {
        return Published::differs(PublishedHow::Dropped, why::PRIVATE_ASSETS_ALL, Vec::new());
    }
    match target_dev {
        Some(false) => by_flow(&f),
        _ => Published::unchecked(why::PACKAGE_METADATA_UNKNOWN, Vec::new()),
    }
}

/// `unchecked` / `package_metadata_unknown`, settled per caller to `v`.
fn pending(v: Published) -> Published {
    let mut u = Published::unchecked(why::PACKAGE_METADATA_UNKNOWN, Vec::new());
    u.if_not_dev = Some(Box::new(v));
    u
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PublishedForm;

    fn meta(i: Option<&str>, e: Option<&str>, p: Option<&str>) -> AssetMeta {
        AssetMeta {
            include: i.map(str::to_string),
            exclude: e.map(str::to_string),
            private: p.map(str::to_string),
        }
    }

    fn set(f: Option<BTreeSet<&'static str>>) -> Vec<&'static str> {
        f.expect("literal").into_iter().collect()
    }

    #[test]
    fn asset_algebra() {
        // Defaults: build, analyzers and contentFiles stay private.
        assert_eq!(
            set(flow(&AssetMeta::default())),
            [
                "buildmultitargeting",
                "buildtransitive",
                "compile",
                "native",
                "runtime"
            ]
        );
        // An explicit PrivateAssets replaces the default.
        assert_eq!(
            set(flow(&meta(None, None, Some("contentFiles")))),
            [
                "analyzers",
                "build",
                "buildmultitargeting",
                "buildtransitive",
                "compile",
                "native",
                "runtime"
            ]
        );
        assert!(set(flow(&meta(None, None, Some("All")))).is_empty());
        assert!(set(flow(&meta(Some("none"), None, None))).is_empty());
        assert_eq!(
            set(flow(&meta(None, Some("compile"), Some("contentFiles")))),
            [
                "analyzers",
                "build",
                "buildmultitargeting",
                "buildtransitive",
                "native",
                "runtime"
            ]
        );
        assert_eq!(flow(&meta(Some("$(Assets)"), None, None)), None);
        assert_eq!(flow(&meta(None, None, Some("compile;bogus"))), None);
    }

    fn proj() -> ProjectPack {
        ProjectPack {
            is_packable: Lit::Absent,
            suppress: Lit::Absent,
            pruning: false,
            prune_items: Vec::new(),
            item_defs: false,
            nuspec: Lit::Absent,
        }
    }

    fn sum(p: &Published) -> (PublishedForm, Option<&str>, Option<&str>) {
        (p.form, p.how.map(|h| h.as_str()), p.why.as_deref())
    }

    #[test]
    fn package_rows() {
        let p = proj();
        let v = package_verdict(&p, &AssetMeta::default(), "Newtonsoft.Json", false);
        assert_eq!(
            sum(&v),
            (
                PublishedForm::Unchecked,
                None,
                Some(why::PACKAGE_METADATA_UNKNOWN)
            )
        );
        assert_eq!(
            sum(v.if_not_dev.as_deref().expect("pending")),
            (PublishedForm::Confirmed, None, None)
        );
        let v = package_verdict(&p, &meta(None, Some("compile"), None), "X", false);
        assert_eq!(
            sum(v.if_not_dev.as_deref().expect("pending")),
            (
                PublishedForm::Differs,
                Some("rescoped"),
                Some(why::PARTIAL_ASSETS)
            )
        );
        let v = package_verdict(
            &p,
            &meta(Some("build;analyzers"), None, Some("none")),
            "X",
            false,
        );
        assert_eq!(
            sum(v.if_not_dev.as_deref().expect("pending")),
            (
                PublishedForm::Differs,
                Some("rescoped"),
                Some(why::NON_CODE_ASSETS)
            )
        );
        // Near-miss: build-only private keeps compile flowing.
        let v = package_verdict(&p, &meta(None, None, Some("build")), "X", false);
        assert_eq!(v.if_not_dev.map(|x| x.form), Some(PublishedForm::Confirmed));
        let v = package_verdict(&p, &meta(None, Some("all"), None), "X", false);
        assert_eq!(
            sum(&v),
            (
                PublishedForm::Differs,
                Some("dropped"),
                Some(why::PRIVATE_ASSETS_ALL)
            )
        );
        let mut np = proj();
        np.is_packable = Lit::Value("false".into());
        assert_eq!(
            sum(&package_verdict(&np, &AssetMeta::default(), "X", false)).2,
            Some(why::NOT_PUBLISHED)
        );
        np.is_packable = Lit::Computed;
        assert_eq!(
            sum(&package_verdict(&np, &AssetMeta::default(), "X", false)).2,
            Some(why::COMPUTED_CONFIG)
        );
        let mut sp = proj();
        sp.suppress = Lit::Value("true".into());
        assert_eq!(
            sum(&package_verdict(&sp, &AssetMeta::default(), "X", false)),
            (
                PublishedForm::Differs,
                Some("dropped"),
                Some(why::SUPPRESSED_DEPENDENCIES)
            )
        );
        let mut pr = proj();
        pr.pruning = true;
        assert_eq!(
            sum(&package_verdict(
                &pr,
                &AssetMeta::default(),
                "System.Text.Json",
                false
            ))
            .2,
            Some(why::PACKAGE_PRUNING)
        );
        // A conditioned item (e.g. per target framework) is never definite.
        assert_eq!(
            sum(&package_verdict(&p, &AssetMeta::default(), "X", true)).2,
            Some(why::COMPUTED_CONFIG)
        );
        assert!(
            package_verdict(&p, &AssetMeta::default(), "X", true)
                .if_not_dev
                .is_none()
        );
        // Near-miss: an id off the prune prefixes keeps the normal rule.
        assert_eq!(
            sum(&package_verdict(
                &pr,
                &AssetMeta::default(),
                "Newtonsoft.Json",
                false
            ))
            .2,
            Some(why::PACKAGE_METADATA_UNKNOWN)
        );
        let mut id = proj();
        id.item_defs = true;
        assert_eq!(
            sum(&package_verdict(&id, &AssetMeta::default(), "X", false)).2,
            Some(why::COMPUTED_CONFIG)
        );
    }

    #[test]
    fn project_rows() {
        let p = proj();
        let m = AssetMeta::default();
        assert_eq!(
            project_verdict(&p, &m, Some(false), false).form,
            PublishedForm::Confirmed
        );
        assert_eq!(
            project_verdict(&p, &m, Some(true), false).why.as_deref(),
            Some(why::PACKAGE_METADATA_UNKNOWN)
        );
        assert_eq!(
            project_verdict(&p, &m, None, false).why.as_deref(),
            Some(why::PACKAGE_METADATA_UNKNOWN)
        );
        assert!(
            project_verdict(&p, &m, Some(false), false)
                .if_not_dev
                .is_none()
        );
    }

    #[test]
    fn pruning_rule() {
        let t = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(pruning_may_apply(Some(&t(&["net10.0"])), &Lit::Absent));
        assert!(pruning_may_apply(
            Some(&t(&["net8.0", "net10.0-windows"])),
            &Lit::Absent
        ));
        assert!(!pruning_may_apply(
            Some(&t(&["net8.0", "netstandard2.0", "net48"])),
            &Lit::Absent
        ));
        assert!(!pruning_may_apply(
            Some(&t(&["net10.0"])),
            &Lit::Value("false".into())
        ));
        assert!(pruning_may_apply(
            Some(&t(&["net8.0"])),
            &Lit::Value("true".into())
        ));
        assert!(pruning_may_apply(None, &Lit::Absent));
        assert!(pruning_may_apply(Some(&t(&["net8.0"])), &Lit::Computed));
    }
}
