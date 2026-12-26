//! The packages that the .NET SDK adds to a project which does not name them.
//!
//! What is here was read in the targets of the SDK and compared with the
//! `project.assets.json` that `dotnet restore` writes, or with the packages
//! that its targets collect for that (SDK 8.0.100, 8.0.4xx, 9.0.3xx, 10.0.1xx,
//! 10.0.4xx and 11.0.1xx, projects for .NET Core 1.1 to .NET 11, .NET
//! Standard and .NET Framework). A package whose name is certain with each of
//! them has a row; its version is that of the SDK in use. Where the SDK
//! decides, or a name is not known, the row is not certain or the project has a
//! note ([`not_in_full::OF_SDK`]).
//!
//! The reference assemblies of a framework (`Microsoft.NETCore.App.Ref`) and
//! the host of the machine that builds (`Microsoft.NETCore.App.Host.*`) are
//! parts of the SDK: it downloads those that its installation lacks, so
//! whether it does says nothing of the project. They have neither.

use super::*;

/// The SDKs in packages that add no package. Any other may:
/// `Microsoft.Build.CentralPackageVersions` takes them from a `Packages.props`.
const ADD_NOTHING: &[&str] = &[
    "Microsoft.Build.Artifacts",
    "Microsoft.Build.CopyOnWrite",
    "Microsoft.Build.NoTargets",
    "Microsoft.Build.RunVSTest",
    "Microsoft.Build.Traversal",
    "Microsoft.Build.UniversalPackages",
    "WixToolset.Sdk",
];

/// Whether the package `name` is a project SDK that may add packages.
pub(super) fn may_add(name: &str) -> bool {
    !ADD_NOTHING.iter().any(|s| s.eq_ignore_ascii_case(name))
}

/// Whether the SDK takes the value that the property has at the end of the
/// project file. One from a `Directory.Build.targets` is too late for that, and
/// in time for what the SDK does later: which packages come of it is not known.
///
/// `IsAotCompatible` is not among them: all that reads it comes later. SDK 8 and
/// 9 ask `IsTestProject` early, and only of a program with `SelfContained`,
/// which is noted for that.
pub(super) fn counts_early(name: &str) -> bool {
    matches!(
        name,
        "targetframework"
            | "targetframeworks"
            | "targetframeworkidentifier"
            | "targetframeworkversion"
            | "targetplatformidentifier"
            | "targetplatformversion"
            | "outputtype"
            | "runtimeidentifier"
            | "runtimeidentifiers"
            | "publishruntimeidentifier"
            | "usecurrentruntimeidentifier"
            | "usedefaultpublishruntimeidentifier"
            | "selfcontained"
            | "publishselfcontained"
            | "publishsinglefile"
            | "publishtrimmed"
            | "publishaot"
            | "publishreadytorun"
            | "packastool"
    )
}

/// The SDKs that a project names, by what they add.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Sdks {
    /// The .NET SDK is one of them, or is taken in by one.
    dotnet: bool,
    web: bool,
    /// `Microsoft.NET.Sdk.BlazorWebAssembly` or `.WebAssembly`.
    wasm: bool,
    /// Components of ASP.NET are content of the project.
    razor: bool,
    /// It makes no package unless the project says so.
    unpacked: bool,
    /// A project is a program when it does not say what it is.
    exe: bool,
}

impl Sdks {
    pub(super) fn of(doc: &xml_lite::Doc) -> Self {
        let mut out = Sdks::default();
        for e in &doc.elems {
            let names = match e.name.as_str() {
                "project" | "import" => e.attr("sdk"),
                "sdk" => e.attr("name"),
                _ => None,
            };
            for name in names.unwrap_or("").split(';') {
                let name = name.split('/').next().unwrap_or("").trim();
                let name = name.trim_end_matches('\\');
                out.add(&name.to_ascii_lowercase());
            }
        }
        out
    }

    fn add(&mut self, name: &str) {
        let of = name.strip_prefix("microsoft.net.sdk");
        self.dotnet |= of.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            || matches!(
                name,
                "fsharp.net.sdk" | "mstest.sdk" | "microsoft.build.notargets"
            );
        self.web |= of == Some(".web");
        self.wasm |= matches!(of, Some(".blazorwebassembly" | ".webassembly"));
        self.razor |= self.web || of == Some(".blazorwebassembly");
        self.unpacked |= self.razor || of == Some(".worker");
        self.exe |= self.web || self.wasm || of == Some(".worker");
    }
}

/// The lists by which the SDK finds the package for a target framework
/// (`KnownILLinkPack`), as far as the repository adds an entry to one or takes
/// some away. An `Update` leaves the names as they are.
#[derive(Debug, Default)]
pub(super) struct Known {
    /// The lowercased names of the lists that get one more, and of those that
    /// have fewer.
    more: BTreeSet<String>,
    fewer: BTreeSet<String>,
    /// One adds a framework with reference assemblies of its own. Those are
    /// taken from a package, also when no project uses the framework.
    framework: bool,
}

impl Known {
    pub(super) fn take(&mut self, doc: &xml_lite::Doc, it: &xml_lite::Elem) {
        const LISTS: [&str; 7] = [
            "knownillinkpack",
            "knownilcompilerpack",
            "knownwebassemblysdkpack",
            "knownaspnetcorepack",
            "knownruntimepack",
            KNOWN_FRAMEWORK,
            "windowssdksupportedtargetplatformversion",
        ];
        let kind = it.name.as_str();
        let adds = it.attr("include").is_some();
        if !LISTS.contains(&kind) {
            return;
        }
        if adds {
            self.more.insert(kind.to_string());
        } else if it.attr("remove").is_some() {
            self.fewer.insert(kind.to_string());
        }
        if adds && kind == KNOWN_FRAMEWORK {
            const OF_SDK: [&str; 3] = [
                "Microsoft.NETCore.App.Ref",
                "Microsoft.AspNetCore.App.Ref",
                "Microsoft.WindowsDesktop.App.Ref",
            ];
            let of_sdk = |name: &str| OF_SDK.iter().any(|n| n.eq_ignore_ascii_case(name.trim()));
            self.framework |= item_meta(doc, it, "targetingpackname").is_some_and(|n| !of_sdk(n));
        }
    }

    /// Whether the lists have all that the SDK has in them. A second entry
    /// for one framework is an error, so what is added changes none of those.
    fn whole(&self, lists: &[&str]) -> bool {
        !lists.iter().any(|l| self.fewer.contains(*l))
    }
}

const KNOWN_FRAMEWORK: &str = "knownframeworkreference";

/// A target framework, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// .NET Core, and .NET 5 and later.
    Core,
    Standard,
    /// .NET Framework.
    Framework,
    /// One that only an SDK in a package knows (`uap10.0`), or none at all.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    kind: Kind,
    version: (u32, u32, u32),
    /// `windows10.0.19041.0` in `net8.0-windows10.0.19041.0`.
    platform: String,
}

impl Target {
    /// `name` is lowercased.
    fn of(name: &str) -> Self {
        let (base, platform) = name.split_once('-').unwrap_or((name, ""));
        let (kind, version) = Self::kind_of(base).unwrap_or((Kind::Other, (0, 0, 0)));
        Target {
            kind,
            version,
            platform: platform.to_string(),
        }
    }

    fn kind_of(base: &str) -> Option<(Kind, (u32, u32, u32))> {
        // As NuGet reads it: without a dot each digit is a number of its own,
        // so `net472` is 4.7.2, `netstandard20` is 2.0, `net80` is 8.0, and
        // `net10` is .NET Framework 1.0.
        let number = |v: &str| {
            let all: Option<Vec<u32>> = match v.contains('.') {
                true => v.split('.').map(|p| p.parse().ok()).collect(),
                false => v.chars().map(|c| c.to_digit(10)).collect(),
            };
            let all = all.filter(|all| all.len() <= 4)?;
            let at = |i: usize| all.get(i).copied().unwrap_or(0);
            Some((*all.first()?, at(1), at(2)))
        };
        if let Some(v) = base.strip_prefix("netstandard") {
            return Some((Kind::Standard, number(v)?));
        }
        if let Some(v) = base.strip_prefix("netcoreapp") {
            return Some((Kind::Core, number(v)?));
        }
        let version = number(base.strip_prefix("net")?)?;
        let kind = match version.0 {
            5.. => Kind::Core,
            _ => Kind::Framework,
        };
        Some((kind, version))
    }

    /// Whether a project for it can use what is made for `other`, as NuGet has it
    /// (`IsTargetFrameworkCompatible`). `None`: a form that is not read.
    fn can_use(&self, other: &Target) -> Option<bool> {
        let odd = |t: &Target| t.kind == Kind::Other || !(t.platform.is_empty() || t.core(5));
        if odd(self) || odd(other) {
            return None;
        }
        let standard = match (self.kind, self.version) {
            (Kind::Core, (1, ..)) => (1, 6, 0),
            (Kind::Core, (2, ..)) => (2, 0, 0),
            (Kind::Core, _) => (2, 1, 0),
            (Kind::Framework, (4, 6, 1..) | (4, 7.., _)) => (2, 0, 0),
            (Kind::Framework, (4, 6, _)) => (1, 3, 0),
            (Kind::Framework, (4, 5, 1..)) => (1, 2, 0),
            (Kind::Framework, (4, 5, _)) => (1, 1, 0),
            (Kind::Framework, _) => (0, 0, 0),
            (_, version) => version,
        };
        let most = match self.kind == other.kind {
            true => self.version,
            false if other.kind == Kind::Standard => standard,
            false => return Some(false),
        };
        if other.version > most {
            return Some(false);
        }
        // `windows10.0.19041.0`: the name and the version of the platform.
        let parts = |t: &Target| -> Option<(String, Vec<u32>)> {
            let digit = t.platform.find(|c: char| c.is_ascii_digit());
            let (name, version) = t.platform.split_at(digit.unwrap_or(t.platform.len()));
            let numbers = version.split('.').filter(|p| !p.is_empty());
            let numbers: Option<Vec<u32>> = numbers.map(|p| p.parse().ok()).collect();
            let mut numbers = numbers.filter(|n| n.len() <= 4)?;
            numbers.resize(4, 0);
            Some((name.to_string(), numbers))
        };
        if other.platform.is_empty() {
            return Some(true);
        }
        if self.platform.is_empty() {
            return Some(false);
        }
        let ((mine, version), (its, least)) = (parts(self)?, parts(other)?);
        match mine == its {
            true => Some(version >= least),
            // One of them can use what is made for another one.
            false if mine == "maccatalyst" => None,
            false => Some(false),
        }
    }

    fn core(&self, from: u32) -> bool {
        self.kind == Kind::Core && self.version.0 >= from
    }

    /// The version of Windows that it names, if it is for Windows.
    fn windows(&self) -> Option<&str> {
        let version = self.platform.strip_prefix("windows")?;
        self.core(5).then_some(version)
    }

    /// Whether it uses the Windows SDK: `Some(true)` for a version that every
    /// .NET SDK knows which can build it. `TargetPlatformVersion` does not
    /// count beside it. `named`: the project gives the version of the package,
    /// and the SDK does not look for it then.
    fn windows_sdk(&self, named: bool) -> Option<bool> {
        let version = self.windows()?;
        if version.is_empty() || matches!(version, "7.0" | "8.0") {
            return None;
        }
        let build = version.strip_prefix("10.0.");
        let (build, last) = build.map_or(("", ""), |b| b.split_once('.').unwrap_or((b, "0")));
        // From which .NET on each SDK for it has that version.
        let from = match build {
            "17763" | "18362" | "19041" | "20348" | "22000" => 5,
            "22621" => 6,
            // SDK 8.0.100 does not have it, and 8.0.4xx does.
            "26100" => 9,
            _ => return Some(named && version.starts_with("10.")),
        };
        let known = match last {
            "0" => self.core(from),
            // Another form of the package.
            "1" => self.core(10),
            _ => false,
        };
        Some(known || named)
    }

    /// Whether it is built for the browser.
    fn browser(&self) -> bool {
        self.platform.starts_with("browser") && self.core(5)
    }

    /// Whether F# gives it `System.ValueTuple`: it has no tuples of its own.
    fn without_tuples(&self) -> bool {
        match self.kind {
            Kind::Framework => self.version >= (4, 0, 0) && self.version <= (4, 7, 0),
            Kind::Core | Kind::Standard => self.version < (2, 0, 0),
            Kind::Other => false,
        }
    }
}

/// What `IsTargetFrameworkCompatible(name, other)` of MSBuild gives.
pub(super) fn is_compatible(name: &str, other: &str) -> Option<bool> {
    let of = |s: &str| Target::of(&s.to_ascii_lowercase());
    // Before the project has one.
    if name.is_empty() {
        return (of(other).kind != Kind::Other).then_some(false);
    }
    of(name).can_use(&of(other))
}

/// The target frameworks of a project.
#[derive(Debug, Default)]
struct Targets {
    all: Vec<Target>,
    /// Which of them it has depends on a condition.
    open: bool,
    /// One of them is not known.
    unknown: bool,
}

impl Targets {
    /// Whether one of them is so; `Some(true)` when each build has it.
    fn any(&self, is: impl Fn(&Target) -> bool) -> Option<bool> {
        let n = self.all.iter().filter(|t| is(t)).count();
        let every = n == self.all.len() && !self.open && !self.unknown;
        (n > 0).then_some(every)
    }
}

/// Three states as one: true if any is, else not known if any is not.
fn or(all: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let mut out = Some(false);
    for one in all {
        match one {
            Some(true) => return Some(true),
            None => out = None,
            Some(false) => {}
        }
    }
    out
}

/// Both of two states.
fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    or([a.map(|a| !a), b.map(|b| !b)]).map(|on| !on)
}

impl<'f> Eval<'f> {
    fn targets(&self, cx: &NetCx<'f>) -> Targets {
        let mut out = Targets::default();
        let mut texts: Vec<String> = Vec::new();
        let several = self
            .inner
            .as_ref()
            .or_else(|| self.props.get("targetframeworks"));
        let mut one = several.is_none();
        if let Some(p) = several {
            out.open |= !p.alts.is_empty();
            for v in std::iter::once(&p.value).chain(&p.alts) {
                match v.trim().is_empty() {
                    true => one = true,
                    false => texts.push(v.to_ascii_lowercase()),
                }
            }
        }
        if let Some(p) = self.props.get("targetframework").filter(|_| one) {
            out.open |= !p.alts.is_empty();
            let all = std::iter::once(&p.value).chain(&p.alts);
            texts.extend(all.map(|v| v.to_ascii_lowercase()));
        }
        // Beside `TargetFramework` it can make another framework of it.
        let long = ["targetframeworkidentifier", "targetframeworkversion"];
        let [kind, version] = long.map(|n| self.given(cx, n));
        match (kind.as_slice(), version.as_slice()) {
            ([], []) => {}
            ([kind], [version]) if texts.iter().all(|t| t.trim().is_empty()) => {
                let kind = kind.to_ascii_lowercase();
                let version = version.trim_start_matches(['v', 'V']);
                let short = match kind.trim_start_matches('.') {
                    "netframework" => "net",
                    other => other,
                };
                texts.push(format!("{short}{version}"));
            }
            _ => out.unknown = true,
        }
        // Only the command line can give a build one of these. Beside others it
        // is one more; alone it has to be set.
        let mut spared = false;
        let mut seen = HashSet::new();
        for t in &texts {
            cx.spend_text(t.len());
            for name in t.split(';').map(str::trim).filter(|n| !n.is_empty()) {
                // As much as an item, or the rest is not looked at.
                if !cx.spend(ITEM / 5) {
                    out.unknown = true;
                    return out;
                }
                if name == "$(targetframework)" || self.is_left_out(name) {
                    spared = true;
                } else if is_computed(name) {
                    out.unknown = true;
                } else if seen.insert(name) {
                    let target = Target::of(name);
                    out.unknown |= target.kind == Kind::Other;
                    out.all.push(target);
                }
            }
        }
        out.open |= spared;
        out.unknown |= spared && out.all.is_empty();
        out
    }

    /// Whether all that is not known in `s` are properties without a value.
    fn is_left_out(&self, s: &str) -> bool {
        let mut parts = s.split("$(");
        parts.next();
        let mut parts = parts.peekable();
        parts.peek().is_some()
            && !s.contains("@(")
            && !s.contains("%(")
            && parts.all(|p| {
                let name = p.split(')').next().unwrap_or("");
                self.is_unset(&format!("$({name})"))
            })
    }

    /// The values that the property `name` can have. One of them is empty
    /// where it may have none.
    fn each(&self, cx: &NetCx<'f>, name: &str) -> Vec<String> {
        let Some(p) = self.props.get(name) else {
            return vec![String::new()];
        };
        let all = std::iter::once(&p.value).chain(&p.alts);
        let all = all.filter(|v| cx.spend_text(v.len()));
        let short = |v: &String| match v {
            v if v.len() > MAX_ID => MORE.to_string(),
            v if self.is_unset(v) => String::new(),
            v => v.trim().to_string(),
        };
        all.map(short).collect()
    }

    /// Those of them that are not empty.
    fn given(&self, cx: &NetCx<'f>, name: &str) -> Vec<String> {
        let mut all = self.each(cx, name);
        all.retain(|v| !v.is_empty());
        all
    }

    fn on(&self, name: &str) -> Option<bool> {
        self.on_or(name, Some(false))
    }

    /// Whether the switch `name` is on; `unset` where it has no value.
    fn on_or(&self, name: &str, unset: Option<bool>) -> Option<bool> {
        let p = self.props.get(name);
        match p.is_some_and(|p| p.alts.is_empty() && self.is_unset(&p.value)) {
            true => unset,
            false => self.switch(name, unset),
        }
    }

    /// Whether the SDK gives the analyzers for .NET their defaults: it does
    /// for C# and Visual Basic, unless the level of the analysis is below 5.
    /// The words `latest` and `preview`, then `none`, in `AnalysisLevel` or in
    /// `AnalysisLevelPrefix` go first, then `EffectiveAnalysisLevel`, then the
    /// number in the prefix, then that in `AnalysisLevel`. The last two are meant
    /// for the SDK alone, but a project can set them. It makes a prefix of its own
    /// of a level with a `-`.
    fn analyzed(&self, cx: &NetCx<'f>, targets: &Targets) -> Option<bool> {
        let of = |f: &SourceFile| ends_with_any(&f.path, &[".csproj", ".vbproj"]);
        if !self.project.is_some_and(of) {
            return Some(false);
        }
        let from_5 = |v: &str| Some(v.split('.').next()?.parse::<u32>().ok()? >= 5);
        // Each SDK takes `latest` for its own framework, and SDK 8 is the
        // oldest that is looked at.
        let latest = targets.unknown || targets.any(|t| t.core(8)).is_some();
        // What is given for a property, each kind once: there can be many.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Level {
            Unset,
            Newest,
            None,
            /// Whether it is 5 or more, if it is a number.
            Number(Option<bool>),
        }
        let of = |v: &str| match v.to_ascii_lowercase().as_str() {
            "" => Level::Unset,
            "latest" | "preview" => Level::Newest,
            "none" => Level::None,
            v => Level::Number(from_5(v)),
        };
        // The level, and whether it has a prefix of its own.
        let own = |v: &String| match v.split_once('-') {
            Some((prefix, _)) => (of(prefix), true),
            None => (of(v), false),
        };
        let levels = self.each(cx, "analysislevel");
        let levels: BTreeSet<_> = levels.iter().map(own).collect();
        let kinds = |name: &str| -> BTreeSet<Level> {
            let all = self.each(cx, name);
            all.iter().map(|v| of(v)).collect()
        };
        let (prefixes, set) = (
            kinds("analysislevelprefix"),
            kinds("effectiveanalysislevel"),
        );
        let on = |(level, has_own): (Level, bool), prefix: Level, set: Level| {
            let prefix = if has_own { level } else { prefix };
            let words = [level, prefix];
            let on = if words.contains(&Level::Newest) {
                Some(true)
            } else if words.contains(&Level::None) {
                Some(false)
            } else {
                match [set, prefix, level]
                    .into_iter()
                    .find(|l| *l != Level::Unset)
                {
                    None => Some(true),
                    Some(Level::Number(on)) => on,
                    // A word is no number.
                    Some(_) => None,
                }
            };
            // The SDK can take `latest` where the project gives no level.
            on.filter(|on| *on || level != Level::Unset || !latest)
        };
        let mut all = levels.iter().flat_map(|l| {
            let set = &set;
            let of_prefix = move |p: &Level| {
                let p = *p;
                set.iter().map(move |e| on(*l, p, *e))
            };
            prefixes.iter().flat_map(of_prefix)
        });
        let first = all.next()?;
        all.all(|l| l == first).then_some(first)?
    }

    /// Whether the property `name` may have a value.
    fn gives(&self, cx: &NetCx<'f>, name: &str) -> bool {
        !self.given(cx, name).is_empty()
    }

    /// Whether the switch `name` is on, or may be.
    fn may(&self, name: &str) -> bool {
        self.on(name) != Some(false)
    }

    /// Whether one of the target frameworks has no tuples of its own.
    pub(super) fn without_tuples(&self, cx: &NetCx<'f>) -> bool {
        self.targets(cx).any(Target::without_tuples).is_some()
    }

    /// The package of the SDK that stands for .NET Standard or for .NET Core.
    /// These stand before the items of the project, which can change them.
    pub(super) fn take_framework(&mut self, cx: &NetCx<'f>) {
        if self.form == Form::Old || !self.sdks.dotnet {
            return;
        }
        let off = self.on("disableimplicitframeworkreferences");
        if off == Some(true) {
            return;
        }
        let targets = self.targets(cx);
        for (name, kind, end, version) in [
            (
                "NETStandard.Library",
                Kind::Standard,
                (2, 1, 0),
                "netstandardimplicitpackageversion",
            ),
            (
                "Microsoft.NETCore.App",
                Kind::Core,
                (3, 0, 0),
                "runtimeframeworkversion",
            ),
        ] {
            let has = |t: &Target| t.kind == kind && t.version < end;
            let Some(sure) = targets.any(has) else {
                continue;
            };
            let version = self.given(cx, version);
            let sure = sure && off.is_some() && !self.blind && !self.late;
            // A package that is made for 1.x depends on it.
            let mut all = targets.all.iter().filter(|t| has(t));
            let private = all.all(|t| t.version >= (2, 0, 0));
            self.add_implicit(name, version, sure, private);
        }
    }

    /// Whether the target frameworks are not known, or not all of them.
    pub(super) fn without_target(&self, cx: &NetCx<'f>) -> bool {
        let targets = self.targets(cx);
        targets.unknown || targets.all.is_empty()
    }

    /// The packages that the SDK adds once the project was evaluated, and
    /// the note on those whose name is not known.
    pub(super) fn take_implicit(&mut self, cx: &NetCx<'f>, out: &mut Out<'_>) {
        let Some(f) = self.project else { return };
        if self.form == Form::Old {
            return;
        }
        self.take_mstest(cx);
        if !self.sdks.dotnet {
            return;
        }
        let targets = self.targets(cx);
        // Without its framework a project has less of what follows.
        let usual = self.on("disableimplicitframeworkreferences") == Some(false);
        let known = !self.blind && !self.late;
        let sure = known && usual;
        let mut unnamed = targets.unknown || self.late || self.known.framework;
        // SDK 9 and later take none of these then.
        let packs = known && self.on_or("enableruntimepackdownload", Some(true)) == Some(true);

        // The analyzers and tools for trimming, single files and AOT.
        let aot = self.on("publishaot");
        let single = and(self.on("publishsinglefile"), self.analyzed(cx, &targets));
        let single = self.on_or("enablesinglefileanalyzer", single);
        let names = [
            "isaotcompatible",
            "enableaotanalyzer",
            "istrimmable",
            "enabletrimanalyzer",
        ];
        let trimmed = match self.sdks.wasm {
            // For the browser that is the default.
            true => self.switch("publishtrimmed", Some(true)),
            false => self.on("publishtrimmed"),
        };
        let trims = or(names
            .map(|n| self.on(n))
            .into_iter()
            .chain([aot, single, trimmed]));
        let trims = self.on_or("_requiresillinkpack", trims);
        let old = |t: &Target| t.core(3) && !t.core(8);
        // A web project is a program for the browser too where it is built for
        // both.
        let browser = self.sdks.web && targets.any(Target::browser).is_some();
        let linked = browser && self.on_or("publishtrimmed", Some(true)) != Some(false);
        let linked = linked && self.on_or("_requiresillinkpack", Some(true)) != Some(false);
        if trims != Some(false) || linked {
            // An entry of the repository can be for any framework.
            let own = self.known.more.contains("knownillinkpack");
            let here = |t: &Target| t.core(3) || (own && t.kind != Kind::Other);
            if targets.any(here).is_some() {
                let all = targets.any(|t| t.core(3)) == Some(true);
                // Before .NET 8 that rests on the SDK.
                let sure = packs && all && trims == Some(true) && targets.any(old).is_none();
                let sure = sure && self.known.whole(&["knownillinkpack"]);
                self.add_implicit("Microsoft.NET.ILLink.Tasks", Vec::new(), sure, true);
            }
            if targets.any(old).is_some() {
                self.add_implicit("Microsoft.NET.ILLink.Analyzers", Vec::new(), false, true);
            }
        }
        // An entry of the repository can be for a framework before .NET 7,
        // where the SDK has none and restore fails.
        let own = self.known.more.contains("knownilcompilerpack");
        let here = |t: &Target| t.core(7) || (own && t.core(3));
        if aot != Some(false) && targets.any(here).is_some() {
            let all = targets.any(|t| t.core(7)) == Some(true);
            let sure = packs && all && aot.is_some();
            let sure = sure && self.known.whole(&["knownilcompilerpack"]);
            self.add_implicit("Microsoft.DotNet.ILCompiler", Vec::new(), sure, true);
            // And the one for the machine: `runtime.linux-x64.*`.
            unnamed = true;
        }

        if self.sdks.wasm || browser {
            let wasm = self.sdks.wasm;
            let here = |t: &Target| wasm || t.browser();
            // Each of these can give it another runtime, whose name is not
            // known here.
            let other = [
                "usecurrentruntimeidentifier",
                "usemonoruntime",
                "runtimeidentifier",
                "runtimeidentifiers",
                "selfcontained",
            ];
            let other = other.iter().any(|n| self.gives(cx, n)) || self.may("wasmenablethreads");
            unnamed |= other;
            let from_6 = targets.any(|t| t.core(6) && here(t));
            let from_5 = targets.any(|t| t.core(5) && !t.core(6) && here(t));
            if let Some(all) = from_6 {
                let sure = packs && !other && all && !browser && targets.any(old).is_none();
                let pack = sure && self.known.whole(&["knownwebassemblysdkpack"]);
                let name = "Microsoft.NET.Sdk.WebAssembly.Pack";
                self.add_implicit(name, Vec::new(), pack, true);
                let lists = ["knownruntimepack", KNOWN_FRAMEWORK];
                let runtime = sure && usual && self.known.whole(&lists);
                let name = "Microsoft.NETCore.App.Runtime.Mono.browser-wasm";
                self.add_download(name, Vec::new(), runtime);
            }
            // The list of the SDK begins with .NET 6, and the repository can
            // have an entry for an older framework.
            let older =
                |t: &Target| t.core(3) || (t.kind == Kind::Standard && t.version >= (2, 1, 0));
            let own = wasm && self.known.more.contains("knownwebassemblysdkpack");
            if own && from_6.is_none() && targets.any(older).is_some() {
                let name = "Microsoft.NET.Sdk.WebAssembly.Pack";
                self.add_implicit(name, Vec::new(), false, true);
            }
            if from_5.is_some() {
                let name = "Microsoft.NETCore.App.Runtime.browser-wasm";
                self.add_download(name, Vec::new(), false);
            }
            // The default is that of the configuration, for .NET 10 and later.
            let reload = self.switch("wasmenablehotreload", Some(false));
            let from = if reload == Some(false) { 10 } else { 5 };
            let off = self.gives(cx, "wasmenablehotreload") && reload == Some(false);
            let here = |t: &Target| wasm || t.browser();
            if !off && targets.any(|t| t.core(from) && here(t)).is_some() {
                let name = "Microsoft.DotNet.HotReload.WebAssembly.Browser";
                self.add_implicit(name, Vec::new(), false, false);
            }
        }
        let razor = match self.sdks.razor {
            true => self.razor(cx),
            false => Some(false),
        };
        let assets = self.switch("requiresaspnetwebassets", razor);
        if assets != Some(false)
            && let Some(all) = targets.any(|t| t.core(10))
        {
            let name = "Microsoft.AspNetCore.App.Internal.Assets";
            let sure = packs && usual && all && assets.is_some();
            let sure = sure && self.known.whole(&["knownaspnetcorepack"]);
            self.add_implicit(name, Vec::new(), sure, true);
        }

        // It is not used where the machine has the reference assemblies.
        let from_packages = self.switch("automaticallyusereferenceassemblypackages", Some(true));
        if from_packages != Some(false) && targets.any(|t| t.kind == Kind::Framework).is_some() {
            let name = "Microsoft.NETFramework.ReferenceAssemblies";
            self.add_implicit(name, Vec::new(), false, true);
        }
        let version = self.given(cx, "windowssdkpackageversion");
        let named = !version.is_empty();
        let always = named && self.each(cx, "windowssdkpackageversion").len() == version.len();
        // With this it takes one for any version, also for Windows 7.
        let preview = self.on("usewindowssdkpreview");
        // These can bring it to a project, or take it from one.
        let platform = self.gives(cx, "targetplatformidentifier");
        let include = self.gives(cx, "includewindowssdkrefframeworkreferences");
        let other = platform || include;
        let windows = |t: &Target| {
            t.windows_sdk(always).is_some()
                || ((named || include || preview != Some(false)) && t.windows().is_some())
                || (platform && t.core(5))
        };
        if let Some(all) = targets.any(windows) {
            let known = |t: &Target| {
                t.windows_sdk(always) == Some(true)
                    || (preview == Some(true) && t.windows().is_some())
            };
            let known = targets.any(known) == Some(true);
            let lists = [KNOWN_FRAMEWORK, "windowssdksupportedtargetplatformversion"];
            let sure = sure && all && known && !other && self.known.whole(&lists);
            self.add_download("Microsoft.Windows.SDK.NET.Ref", version, sure);
        }
        let hosted = self.on("buildwithnetframeworkhostedcompiler");
        let kinds = self.given(cx, "roslyncompilertype");
        let package = kinds.iter().any(|k| {
            // Without a value the version of the build engine decides.
            is_computed(k) || k.eq_ignore_ascii_case("frameworkpackage")
        });
        if hosted != Some(false) || package {
            self.add_download("Microsoft.Net.Sdk.Compilers.Toolset", Vec::new(), false);
        }
        self.take_baseline(cx, f);

        // Those with the name of a platform: the runtime, the compiler to
        // native code, the host of another machine.
        unnamed |= targets.any(|t| t.kind == Kind::Core).is_some()
            && self.for_platforms(cx, trims != Some(false));
        // The workload of a platform sets most of the above.
        let device = |t: &Target| {
            let without = ["windows", "browser"];
            let plain = t.platform.is_empty() || without.iter().any(|p| t.platform.starts_with(p));
            t.core(5) && !plain
        };
        unnamed |= targets.any(device).is_some();
        let kits = [
            "usemaui",
            "usemauicore",
            "usemauiessentials",
            "isaspirehost",
        ];
        unnamed |= kits.iter().any(|n| self.may(n));
        // The SDK imports the profile, unless it is one of its own.
        let profiles = ["publishprofile", "publishprofilefullpath"];
        let own = |v: &String| {
            let path = v.replace('\\', "/");
            !basename(&path).to_ascii_lowercase().starts_with("default")
        };
        if profiles.iter().any(|n| self.given(cx, n).iter().any(own)) {
            let code = DiagCode::UnevaluatedExpression;
            out.info(f.at(None), code, not_in_full::IMPORT);
        }
        if unnamed {
            let code = DiagCode::UnevaluatedExpression;
            out.info(f.at(None), code, not_in_full::OF_SDK);
        }
    }

    /// Whether a project for .NET Core may have packages for one platform.
    /// SDK 10.0.4xx and 11 restore what a program needs to be published, for the
    /// platform of the machine, and with a platform given also what a library
    /// needs that may be `trimmed`. SDK 8, 9 and 10.0.1xx do not.
    fn for_platforms(&self, cx: &NetCx<'f>, trimmed: bool) -> bool {
        let lists = [
            "runtimeidentifiers",
            "packastoolshimruntimeidentifiers",
            "publishruntimeidentifier",
            "usedefaultpublishruntimeidentifier",
        ];
        if self.may("publishreadytorun") || lists.iter().any(|n| self.gives(cx, n)) {
            return true;
        }
        let exe = self
            .each(cx, "outputtype")
            .iter()
            .any(|k| match k.as_str() {
                "" => self.sdks.exe,
                k => is_computed(k) || ["exe", "winexe"].contains(&k.to_ascii_lowercase().as_str()),
            });
        let exe = exe || self.may("_isexecutable") || self.may("hasruntimeoutput");
        // Each of these uses a file of the host, which is in a package of the
        // SDK for its own machine only.
        let library = self.may("enablecomhosting") || self.may("useijwhost");
        let host = library || self.may("useapphost");
        if self.gives(cx, "apphostruntimeidentifier")
            || ((exe || host) && self.gives(cx, "defaultapphostruntimeidentifier"))
        {
            return true;
        }
        let one = self.gives(cx, "runtimeidentifier") || self.may("usecurrentruntimeidentifier");
        let whole = ["selfcontained", "publishselfcontained", "publishsinglefile"];
        let whole = whole.iter().any(|n| self.may(n));
        // For the browser trimming is the default, and the platform is known.
        let trim = |on: bool| on && !self.sdks.wasm;
        match exe {
            true => one || whole || trim(self.may("publishtrimmed")),
            false => one && (host || whole || trim(trimmed)),
        }
    }

    /// Whether a web project has a component of ASP.NET, as far as the items
    /// and properties that choose its files leave that known.
    fn razor(&self, cx: &NetCx<'f>) -> Option<bool> {
        let choose = [
            "enabledefaultitems",
            "enabledefaultcontentitems",
            "defaultitemexcludes",
            "defaultitemexcludesinprojectfolder",
            "defaultexcludesinprojectfolder",
            "baseoutputpath",
            "baseintermediateoutputpath",
            "outputpath",
            "intermediateoutputpath",
            "artifactspath",
            "publishdir",
        ];
        let choose = || choose.iter().any(|n| self.gives(cx, n));
        match cx.has_razor(&self.dir) {
            Some(false) if !self.content => Some(false),
            // Beside no component in the repository no item can add one.
            Some(false) if cx.razor.is_empty() && cx.away.is_empty() => Some(false),
            Some(true) if !self.content && !choose() => Some(true),
            _ => None,
        }
    }

    /// The package that the one which is made is compared with.
    fn take_baseline(&mut self, cx: &NetCx<'f>, f: &'f SourceFile) {
        let test = self
            .on("istestproject")
            .map(|test| !test && !self.sdks.unpacked);
        let packable = self.switch("ispackable", test);
        let on = [
            self.on("enablepackagevalidation"),
            // SDK 8 and 9 do not ask that.
            packable.filter(|on| *on),
            // The newer ones say that a tool is none.
            (self.gives(cx, "ispackable") || !self.may("packastool")).then_some(true),
            self.on("disablepackagebaselinevalidation").map(|off| !off),
        ];
        let paths = self.props.get("packagevalidationbaselinepath");
        let path = |v: &String| !v.trim().is_empty();
        let other = paths.is_some_and(|p| path(&p.value) && p.alts.iter().all(path));
        let versions = self.given(cx, "packagevalidationbaselineversion");
        if on.contains(&Some(false)) || other || versions.is_empty() {
            return;
        }
        let mut names = self.given(cx, "packagevalidationbaselinename");
        if names.is_empty() {
            let all = self.package_names(stem_of(&f.path));
            let known = |n: String| match n.contains(computed_name::ANY) {
                true => "$(PackageId)".to_string(),
                false => n,
            };
            names = all.into_iter().map(known).collect();
        }
        let one = |n: &str| self.props.get(n).is_none_or(|p| p.alts.is_empty());
        let sure = !on.contains(&None)
            && !self.blind
            && names.len() == 1
            && one("packagevalidationbaselineversion")
            && paths.is_none_or(|p| p.alts.is_empty());
        let versions: Vec<String> = versions.iter().map(|v| format!("[{v}]")).collect();
        for name in names {
            self.add_download(&name, versions.clone(), sure);
            if let Some(it) = self.tools.last_mut() {
                it.baseline = true;
            }
        }
    }

    /// `MSTest.Sdk` always adds the framework, and for most kinds of runner
    /// the adapter. The others are only noted.
    fn take_mstest(&mut self, cx: &NetCx<'f>) {
        let Some((version, sure)) = self.mstest.take() else {
            return;
        };
        let given = self.given(cx, "mstestversion");
        let version = if given.is_empty() { version } else { given };
        for (name, sure) in [
            ("MSTest.TestFramework", sure),
            ("MSTest.TestAdapter", false),
        ] {
            self.add_of_sdk(name, version.clone(), sure);
        }
    }

    /// A reference of the SDK that gives way to one of the project.
    pub(super) fn add_implicit(
        &mut self,
        name: &str,
        version: Vec<String>,
        sure: bool,
        private: bool,
    ) {
        self.add_of_sdk(name, version, sure);
        if let Some(it) = self.package_refs.last_mut() {
            it.implicit = true;
            it.assets.private = private.then(|| "All".to_string());
        }
    }

    /// A package that the SDK downloads and does not reference.
    fn add_download(&mut self, name: &str, version: Vec<String>, sure: bool) {
        self.add_of_sdk(name, version, sure);
        self.tools.extend(self.package_refs.pop());
    }
}

#[cfg(test)]
mod tests {
    use super::is_compatible;

    /// What `[MSBuild]::IsTargetFrameworkCompatible` of SDK 8.0 and 10.0 gives.
    #[test]
    fn a_framework_can_use_what_nuget_says() {
        let all = [
            "net10.0",
            "net8.0",
            "net5.0",
            "netcoreapp3.1",
            "netcoreapp3.0",
            "netcoreapp2.1",
            "netcoreapp2.0",
            "netcoreapp1.0",
            "netstandard2.1",
            "netstandard2.0",
            "netstandard1.6",
            "netstandard1.3",
            "netstandard1.2",
            "netstandard1.1",
            "netstandard1.0",
            "net48",
            "net472",
            "net461",
            "net46",
            "net451",
            "net45",
            "net40",
            "net20",
        ];
        // From each on, all that it can use.
        for (name, want) in [
            (
                "net8.0",
                "net8.0 net5.0 netcoreapp3.1 netcoreapp3.0 netcoreapp2.1 netcoreapp2.0 netcoreapp1.0 netstandard2.1 netstandard2.0 netstandard1.6 netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0",
            ),
            (
                "NETCOREAPP2.1",
                "netcoreapp2.1 netcoreapp2.0 netcoreapp1.0 netstandard2.0 netstandard1.6 netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0",
            ),
            (
                "netcoreapp1.0",
                "netcoreapp1.0 netstandard1.6 netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0",
            ),
            (
                "netstandard2.0",
                "netstandard2.0 netstandard1.6 netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0",
            ),
            (
                "net472",
                "netstandard2.0 netstandard1.6 netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0 net472 net461 net46 net451 net45 net40 net20",
            ),
            (
                "net46",
                "netstandard1.3 netstandard1.2 netstandard1.1 netstandard1.0 net46 net451 net45 net40 net20",
            ),
            (
                "net451",
                "netstandard1.2 netstandard1.1 netstandard1.0 net451 net45 net40 net20",
            ),
            ("net45", "netstandard1.1 netstandard1.0 net45 net40 net20"),
            ("net40", "net40 net20"),
            ("", ""),
        ] {
            let can = all
                .iter()
                .filter(|other| is_compatible(name, other) == Some(true));
            let can: Vec<&str> = can.copied().collect();
            assert_eq!(can.join(" "), want, "{name}");
            assert!(all.iter().all(|other| is_compatible(name, other).is_some()));
        }
        for (name, other, want) in [
            ("net8.0", "net8", Some(true)),
            ("net8.0", "net8.0-windows", Some(false)),
            ("net8.0-windows", "net8.0", Some(true)),
            ("net8.0-windows", "net6.0-windows", Some(true)),
            ("net8.0-windows", "net8.0-android", Some(false)),
            ("net8.0-windows", "net8.0-windows7.0", Some(false)),
            (
                "net8.0-windows10.0.19041.0",
                "net8.0-windows10.0.17763.0",
                Some(true),
            ),
            (
                "net8.0-windows10.0.17763.0",
                "net8.0-windows10.0.19041.0",
                Some(false),
            ),
            ("net5.0-windows", "netcoreapp3.1", Some(true)),
            ("net8.0-maccatalyst", "net8.0-ios", None),
            ("net8.0", "uap10.0", None),
            ("uap10.0", "netstandard1.0", None),
            ("net40-client", "net40", None),
            ("", "foo", None),
            ("net8.0 ", "net8.0", None),
        ] {
            assert_eq!(is_compatible(name, other), want, "{name} {other}");
        }
    }
}
