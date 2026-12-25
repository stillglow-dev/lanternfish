//! The packages that the .NET SDK adds to a project which does not name them.
//!
//! What is here was read in the targets of the SDK and compared with the
//! `project.assets.json` that `dotnet restore` writes (SDK 10.0.1xx, projects
//! for .NET Core 2.1 to .NET 10, .NET Standard and .NET Framework). A package
//! whose name is certain has a row; its version is that of the SDK in use. For
//! others the project has a note ([`not_in_full::OF_SDK`]).
//!
//! The reference assemblies of a framework (`Microsoft.NETCore.App.Ref`) and
//! the host of the machine that builds (`Microsoft.NETCore.App.Host.*`) are
//! parts of the SDK: it downloads those that its installation lacks, so
//! whether it does says nothing of the project. They have neither.

use super::*;

/// The SDKs in packages that add no package. Any other may.
const ADD_NOTHING: &[&str] = &[
    "Microsoft.Build.Artifacts",
    "Microsoft.Build.CentralPackageVersions",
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

/// The SDKs that a project names, by what they add.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Sdks {
    /// The .NET SDK is one of them, or is taken in by one.
    dotnet: bool,
    web: bool,
    /// `Microsoft.NET.Sdk.BlazorWebAssembly` or `.WebAssembly`.
    wasm: bool,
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
        self.unpacked |= self.web || of == Some(".worker");
        self.exe |= self.web || self.wasm || of == Some(".worker");
    }
}

/// A target framework, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// .NET Core, and .NET 5 and later.
    Core,
    Standard,
    /// .NET Framework.
    Framework,
    /// One that only an SDK in a package knows (`uap10.0`).
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    kind: Kind,
    version: (u32, u32),
    /// `windows10.0.19041.0` in `net8.0-windows10.0.19041.0`.
    platform: String,
}

impl Target {
    /// `name` is lowercased.
    fn of(name: &str) -> Self {
        let (base, platform) = name.split_once('-').unwrap_or((name, ""));
        let (kind, version) = Self::kind_of(base).unwrap_or((Kind::Other, (0, 0)));
        Target {
            kind,
            version,
            platform: platform.to_string(),
        }
    }

    fn kind_of(base: &str) -> Option<(Kind, (u32, u32))> {
        let number = |v: &str| {
            let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
            Some((parts.next()??, parts.next().unwrap_or(Some(0))?))
        };
        if let Some(v) = base.strip_prefix("netstandard") {
            return Some((Kind::Standard, number(v)?));
        }
        if let Some(v) = base.strip_prefix("netcoreapp") {
            return Some((Kind::Core, number(v)?));
        }
        let v = base.strip_prefix("net")?;
        let (major, minor) = number(v)?;
        // `net48`, `net4.8` and `net35`; `net5` is `net5.0`, and `net10` is
        // .NET Framework 1.0.
        let core = match v.contains('.') {
            true => major >= 5,
            false => (5..10).contains(&major),
        };
        Some(match core {
            true => (Kind::Core, (major, minor)),
            false => (Kind::Framework, (major, minor)),
        })
    }

    fn core(&self, from: u32) -> bool {
        self.kind == Kind::Core && self.version.0 >= from
    }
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
        if texts.iter().all(|t| t.trim().is_empty())
            && let Some(kind) = self.prop("targetframeworkidentifier")
        {
            let version = self.prop("targetframeworkversion");
            let version = version.map_or("", |p| p.value.trim());
            let kind = kind.value.trim().to_ascii_lowercase();
            let short = match kind.trim_start_matches('.') {
                "netframework" => "net",
                "netcoreapp" if version.trim_start_matches(['v', 'V']) >= "5" => "net",
                other => other,
            };
            texts.push(format!("{short}{}", version.trim_start_matches(['v', 'V'])));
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
                    out.all.push(Target::of(name));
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

    /// The values of the property `name` that are not empty.
    fn given(&self, cx: &NetCx<'f>, name: &str) -> Vec<String> {
        let Some(p) = self.props.get(name) else {
            return Vec::new();
        };
        let all = std::iter::once(&p.value).chain(&p.alts);
        let all = all.filter(|v| !v.trim().is_empty() && !self.is_unset(v));
        let all = all.filter(|v| cx.spend_text(v.len()));
        let short = |v: &String| match v.len() > MAX_ID {
            true => MORE.to_string(),
            false => v.trim().to_string(),
        };
        all.map(short).collect()
    }

    fn on(&self, name: &str) -> Option<bool> {
        let p = self.props.get(name);
        match p.is_some_and(|p| p.alts.is_empty() && self.is_unset(&p.value)) {
            true => Some(false),
            false => self.switch(name, Some(false)),
        }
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
                (2, 1),
                "netstandardimplicitpackageversion",
            ),
            (
                "Microsoft.NETCore.App",
                Kind::Core,
                (3, 0),
                "runtimeframeworkversion",
            ),
        ] {
            let has = |t: &Target| t.kind == kind && t.version < end;
            let Some(sure) = targets.any(has) else {
                continue;
            };
            let version = self.given(cx, version);
            let sure = sure && off.is_some() && !self.blind;
            // A package that is made for 1.x depends on it.
            let mut all = targets.all.iter().filter(|t| has(t));
            let private = all.all(|t| t.version >= (2, 0));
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
        let sure = !self.blind;
        let mut unnamed = targets.unknown;

        // The analyzers and tools for trimming, single files and AOT.
        let aot = self.on("publishaot");
        let single = match self.given(cx, "enablesinglefileanalyzer").is_empty() {
            true => self.on("publishsinglefile"),
            false => self.on("enablesinglefileanalyzer"),
        };
        let names = [
            "isaotcompatible",
            "enableaotanalyzer",
            "publishtrimmed",
            "istrimmable",
            "enabletrimanalyzer",
        ];
        let wasm = Some(self.sdks.wasm);
        let trims = or(names.map(|n| self.on(n)).into_iter().chain([aot, single]));
        let trims = or([self.switch("_requiresillinkpack", trims), wasm]);
        let old = |t: &Target| t.core(3) && !t.core(8);
        if trims != Some(false) {
            if let Some(all) = targets.any(|t| t.core(3)) {
                // Before .NET 8 that rests on the SDK.
                let sure = sure && all && trims.is_some() && targets.any(old).is_none();
                self.add_implicit("Microsoft.NET.ILLink.Tasks", Vec::new(), sure, true);
            }
            if targets.any(old).is_some() {
                self.add_implicit("Microsoft.NET.ILLink.Analyzers", Vec::new(), false, true);
            }
        }
        if aot != Some(false)
            && let Some(all) = targets.any(|t| t.core(7))
        {
            let sure = sure && all && aot.is_some();
            self.add_implicit("Microsoft.DotNet.ILCompiler", Vec::new(), sure, true);
            // And the one for the machine: `runtime.linux-x64.*`.
            unnamed = true;
        }

        if self.sdks.wasm {
            if let Some(all) = targets.any(|t| t.core(6)) {
                let sure = sure && all && targets.any(old).is_none();
                let name = "Microsoft.NET.Sdk.WebAssembly.Pack";
                self.add_implicit(name, Vec::new(), sure, true);
                let name = "Microsoft.NETCore.App.Runtime.Mono.browser-wasm";
                self.add_download(name, Vec::new(), sure);
            }
            if targets.any(|t| t.core(5) && !t.core(6)).is_some() {
                let name = "Microsoft.NETCore.App.Runtime.browser-wasm";
                self.add_download(name, Vec::new(), false);
            }
            let reload = self.switch("wasmenablehotreload", None);
            if reload != Some(false) && targets.any(|t| t.core(10)).is_some() {
                // The default is that of the configuration.
                let name = "Microsoft.DotNet.HotReload.WebAssembly.Browser";
                self.add_implicit(name, Vec::new(), false, false);
            }
        }
        let razor = self.sdks.web && cx.has_razor(&self.dir);
        let assets = self.switch("requiresaspnetwebassets", Some(razor));
        if assets != Some(false)
            && let Some(all) = targets.any(|t| t.core(10))
        {
            let name = "Microsoft.AspNetCore.App.Internal.Assets";
            let sure = sure && all && assets.is_some();
            self.add_implicit(name, Vec::new(), sure, true);
        }

        // It is not used where the machine has the reference assemblies.
        let from_packages = self.switch("automaticallyusereferenceassemblypackages", Some(true));
        if from_packages != Some(false) && targets.any(|t| t.kind == Kind::Framework).is_some() {
            let name = "Microsoft.NETFramework.ReferenceAssemblies";
            self.add_implicit(name, Vec::new(), false, true);
        }
        let platform = self.given(cx, "targetplatformversion");
        let ten = platform.iter().any(|v| v.starts_with("10"));
        let windows = |t: &Target| {
            let version = t.platform.strip_prefix("windows").filter(|_| t.core(5));
            version.is_some_and(|v| v.starts_with("10") || (v.is_empty() && ten))
        };
        if let Some(all) = targets.any(windows) {
            let version = self.given(cx, "windowssdkpackageversion");
            self.add_download("Microsoft.Windows.SDK.NET.Ref", version, sure && all);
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
        let set = |name| !self.given(cx, name).is_empty();
        let kinds = self.given(cx, "outputtype");
        let exe = match kinds.is_empty() {
            true => self.sdks.exe,
            false => kinds.iter().any(|k| {
                is_computed(k) || ["exe", "winexe"].contains(&k.to_ascii_lowercase().as_str())
            }),
        };
        let packs = set("runtimeidentifiers")
            || set("packastoolshimruntimeidentifiers")
            || self.on("publishreadytorun") != Some(false)
            || (exe && set("runtimeidentifier"))
            || (exe && self.on("selfcontained") != Some(false));
        unnamed |= packs && targets.any(|t| t.kind == Kind::Core).is_some();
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
        unnamed |= kits.iter().any(|n| self.on(n) != Some(false));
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

    /// The package that the one which is made is compared with.
    fn take_baseline(&mut self, cx: &NetCx<'f>, f: &'f SourceFile) {
        let test = self
            .on("istestproject")
            .map(|test| !test && !self.sdks.unpacked);
        let packable = self.switch("ispackable", test);
        let on = [
            self.on("enablepackagevalidation"),
            packable,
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
