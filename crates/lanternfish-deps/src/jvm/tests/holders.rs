//! The ways in which a script gets at the publications of a project, and in which it
//! names them. What is wanted is what Gradle 7.6, 8.14 and 9.2 have of the same build;
//! `~` stands before a name that is not known.

use super::blocks::{build, read};

/// The publications by folder with their versions, and what is noted as not known: a
/// name after `~`, `whether` one is there after `?`.
pub(super) fn names(files: &[(String, String)]) -> String {
    let out = read(files);
    let mut all: Vec<String> = Vec::new();
    for p in &out.publications {
        let m = &out.modules[p.module.0 as usize];
        let at = if m.path.is_empty() { "." } else { &m.path };
        let version = p.version.as_deref().map(|v| format!("@{v}"));
        let name = &p.coordinate.name;
        all.push(format!("{at}={name}{}", version.unwrap_or_default()));
    }
    for d in out.diagnostics.iter() {
        let at = d
            .provenance
            .path
            .split("/build.gradle")
            .next()
            .unwrap_or("");
        let at = if at.starts_with("build.gradle") {
            "."
        } else {
            at
        };
        if let Some(name) = d.message.strip_prefix(crate::model::computed_name::PREFIX) {
            all.push(format!("{at}~{name}"));
        } else if d.message.starts_with(crate::model::publish_unknown::PREFIX) {
            all.push(format!("{at}?"));
        }
    }
    all.sort();
    all.dedup();
    all.join(" ")
}

fn sorted(names: &str) -> String {
    let mut all: Vec<&str> = names.split(' ').collect();
    all.sort_unstable();
    all.join(" ")
}

const GROUP: &str = "group = \"g\"\n version = \"1\" }\n";

fn kotlin(root: &str, a: &str) -> String {
    let apply = format!("allprojects {{ apply(plugin = \"maven-publish\")\n {GROUP}");
    names(&build(true, "", &format!("{apply}{root}"), a))
}

fn groovy(root: &str, a: &str) -> String {
    let apply = format!("allprojects {{ apply plugin: 'maven-publish'\n {GROUP}");
    names(&build(false, "", &format!("{apply}{root}"), a))
}

/// Each project below the root has the publication `x`.
const EACH: &str = "a/c=g:x@1 a=g:x@1 b=g:x@1";

/// A block for each project in Kotlin, by every way to the extension.
#[test]
fn kotlin_gets_at_the_publications_of_a_project_in_many_ways() {
    let makes = "create<MavenPublication>(\"m\") { artifactId = \"x\" }";
    let block = format!("publications {{ {makes} }}");
    let ext = "PublishingExtension";
    let ways = [
        format!("p.extensions.configure<{ext}> {{ {block} }}"),
        format!("p.extensions.configure<{ext}>(\"publishing\") {{ {block} }}"),
        format!("p.extensions.configure({ext}::class) {{ {block} }}"),
        format!("p.extensions.configure({ext}::class.java) {{ {block} }}"),
        format!("p.configure<{ext}> {{ {block} }}"),
        format!("p.the<{ext}>().{block}"),
        format!("p.the<{ext}>().apply {{ {block} }}"),
        format!("p.extensions.getByType<{ext}>().{block}"),
        format!("p.extensions.getByType({ext}::class.java).run {{ {block} }}"),
        format!("p.extensions.getByType<{ext}>().publications.{makes}"),
        format!("p.extensions.findByType<{ext}>()?.apply {{ {block} }}"),
        format!("(p.extensions.getByName(\"publishing\") as {ext}).{block}"),
        format!("p.run {{ configure<{ext}> {{ {block} }} }}"),
        format!("p.run {{ the<{ext}>().{block} }}"),
        format!("p.also {{ q -> q.the<{ext}>().{block} }}"),
        format!("with(p) {{ the<{ext}>().{block} }}"),
        format!("p.afterEvaluate {{ extensions.getByType<{ext}>().{block} }}"),
        format!("p.pluginManager.withPlugin(\"maven-publish\") {{ p.the<{ext}>().{block} }}"),
        // One that is changed is there too.
        format!(
            "p.the<{ext}>().apply {{ publications {{ maybeCreate<MavenPublication>(\"m\").apply {{ artifactId = \"x\" }} }} }}"
        ),
        format!(
            "p.the<{ext}>().publications.register<MavenPublication>(\"m\") {{ artifactId = \"x\" }}"
        ),
    ];
    let mut wrong = Vec::new();
    for way in &ways {
        let got = kotlin(&format!("subprojects.forEach {{ p -> {way} }}"), "");
        if got != EACH {
            wrong.push(format!("{way}: {got}"));
        }
    }
    // The same without a variable, in a block for each and in the script of one.
    for way in ways
        .iter()
        .filter(|w| !w.contains("(p)") && !w.contains("-> q"))
    {
        let own = way.replace("p.", "");
        let got = kotlin(&format!("subprojects {{ {own} }}"), "");
        if got != EACH {
            wrong.push(format!("{own}: {got}"));
        }
        let got = kotlin("", &own);
        if got != "a=g:x@1" {
            wrong.push(format!("{own} of one: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same in Groovy.
#[test]
fn groovy_gets_at_the_publications_of_a_project_in_many_ways() {
    let makes = "m(MavenPublication) { artifactId = 'x' }";
    let block = format!("publications {{ {makes} }}");
    let ext = "org.gradle.api.publish.PublishingExtension";
    let mut wrong = Vec::new();
    for way in [
        format!("p.publishing {{ {block} }}"),
        format!("p.publishing.{block}"),
        "p.publishing.publications.create('m', MavenPublication) { artifactId = 'x' }".to_string(),
        format!("p.publishing.with {{ {block} }}"),
        format!("p.extensions.publishing.{block}"),
        format!("p.extensions.configure('publishing') {{ it.{block} }}"),
        format!("p.extensions.configure({ext}) {{ e -> e.{block} }}"),
        format!("p.extensions.getByType({ext}).{block}"),
        format!("p.extensions.getByName('publishing').{block}"),
        format!("p.with {{ publishing {{ {block} }} }}"),
        format!("p.afterEvaluate {{ p.publishing.{block} }}"),
        format!("if (p.name != 'z') {{ p.publishing.{block} }}"),
    ] {
        let got = groovy(&format!("subprojects.each {{ p -> {way} }}"), "");
        if got != EACH {
            wrong.push(format!("{way}: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What changes publications changes those of the projects that it is for.
#[test]
fn a_block_for_all_publications_changes_those_of_its_projects() {
    let own = "publishing { publications { m(MavenPublication) { } } }";
    let mut wrong = Vec::new();
    let mut check = |root: &str, a: &str, want: &str| {
        let got = groovy(root, a);
        if got != want {
            wrong.push(format!("{root} / {a}: {got}, not {want}"));
        }
    };
    let all = "publishing.publications.withType(MavenPublication)";
    // Before the publication is made, and after it.
    check(
        &format!("subprojects.each {{ p -> p.{all} {{ groupId = 'h' }} }}"),
        own,
        "a=h:a@1",
    );
    check(
        &format!("subprojects {{ {all} {{ groupId = 'h' }} }}"),
        own,
        "a=h:a@1",
    );
    check("", &format!("{all} {{ groupId = 'h' }}\n{own}"), "a=h:a@1");
    check("", &format!("{own}\n{all} {{ groupId = 'h' }}"), "a=h:a@1");
    // What the publication says of itself comes last, unless it is there by then.
    let named = own.replace("{ }", "{ artifactId = 'x' }");
    check(
        "",
        &format!("{all} {{ artifactId = 'y' }}\n{named}"),
        "a=g:x@1",
    );
    check(
        "",
        &format!("{named}\n{all} {{ artifactId = 'y' }}"),
        "a=g:y@1",
    );
    check(
        "",
        &format!("afterEvaluate {{ {all} {{ artifactId = 'y' }} }}\n{named}"),
        "a=g:y@1",
    );
    check(
        "",
        &format!("afterEvaluate {{ {named} }}\n{all} {{ artifactId = 'y' }}"),
        "a=g:x@1",
    );
    // It reads what is there when the publication is made.
    let reads = "{ version = project.version }";
    check("", &format!("{all} {reads}\n{own}"), "a=g:a@1");
    check(
        "",
        &format!("version = '2'\n{own}\n{all} {reads}\nversion = '3'"),
        "a=g:a@2",
    );
    let got = groovy(
        "",
        &format!("{all} {reads}\nversion = '2'\n{own}\nversion = '3'"),
    );
    assert!(!got.contains("@3") && !got.contains("@1"), "{got}");
    // `each` is for those that are there, and in the block itself for all.
    check(
        "",
        &format!("{named}\npublishing.publications.each {{ it.artifactId = 'y' }}"),
        "a=g:y@1",
    );
    check(
        "",
        &format!("publishing.publications.each {{ it.artifactId = 'y' }}\n{own}"),
        "a=g:a@1",
    );
    check(
        "",
        &format!("publishing.publications {{ each {{ it.artifactId = 'y' }} }}\n{own}"),
        "a=g:y@1",
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A script that applies one with a publication, a convention script of that, and a
/// block that applies one for others in the `apply` of the project.
#[test]
fn a_publication_of_a_script_that_a_script_applies_is_there() {
    let with = |root: &str, a: &str, more: &[(&str, &str)]| {
        let head = format!("allprojects {{ apply plugin: 'maven-publish'\n {GROUP}{root}");
        let mut files = build(false, "", &head, a);
        files.extend(more.iter().map(|(p, t)| (p.to_string(), t.to_string())));
        names(&files)
    };
    let makes = "publishing { publications { m(MavenPublication) { artifactId = 'x' } } }\n";
    let conv = "buildSrc/src/main/groovy/conv.gradle";
    let x = "apply from: rootProject.file('x.gradle')";
    let by_conv = [("x.gradle", "apply plugin: 'conv'\n"), (conv, makes)];
    let got = with("", x, &by_conv);
    assert!(got.contains("a=g:x@1") && !got.contains("a~"), "{got}");
    let head =
        "allprojects { apply(plugin = \"maven-publish\")\n group = \"g\"\n version = \"1\" }\n";
    let root = "project.apply { subprojects { apply(from = rootProject.file(\"x.gradle.kts\")) } }";
    let mut files = build(true, "", &format!("{head}{root}"), "");
    let makes = "configure<PublishingExtension> { publications { create<MavenPublication>(\"m\") { artifactId = \"x\" } } }\n";
    files.push(("x.gradle.kts".into(), makes.into()));
    assert_eq!(names(&files), EACH);
}

/// Whatever is not read of a publication is said, and no name is certain then.
#[test]
fn what_is_not_read_of_publications_is_said() {
    let own = "publishing { publications { m(MavenPublication) { artifactId = 'x' } } }";
    for more in [
        "def pubs = publishing.publications\npubs.getByName('m').artifactId = 'y'",
        "publishing.publications.stream().each { it.artifactId = 'y' }",
        "tasks.withType(PublishToMavenRepository) { publication.artifactId = 'y' }",
        "configurePublication(publishing.publications.m) { artifactId = 'y' }\nfoo.artifactId = 'z'",
        "publishing.publications.m.artifactId += 'y'",
        "publishing { publications { m { artifactId += 'y' } } }",
    ] {
        let got = groovy("", &format!("{own}\n{more}"));
        assert!(
            got.contains("a~g:*") || got.contains("a~*:*"),
            "{more}: {got}"
        );
    }
    // A function that makes some leaves the ones that are there as they are.
    let got = groovy(
        "",
        &format!("{own}\nmake(publishing) {{ create('n', MavenPublication) }}"),
    );
    assert!(got.contains("a=g:x@1") && got.contains("a~g:*"), "{got}");
    // It says that there is one, and not that there is none.
    let kotlin_only = "val pubs = extensions.getByType<PublishingExtension>().publications\npubs.create<MavenPublication>(\"m\") { artifactId = \"x\" }";
    let got = kotlin("", kotlin_only);
    assert!(got.contains("a?") || got.contains("a~"), "{got}");
    let filters =
        "publishing.publications.filterIsInstance<MavenPublication>().forEach { println(it) }";
    let got = kotlin("", filters);
    assert!(!got.contains("=g:filterIsInstance"), "{got}");
}

/// A project without the plugin has the `publishing` of the next one above it.
#[test]
fn a_project_without_the_plugin_publishes_for_the_one_above() {
    let block = "publishing { publications { m(MavenPublication) { artifactId = 'x' } } }";
    let of = |root: &str, a: &str| {
        let head = "allprojects { group = 'g'\n version = '1' }\n";
        names(&build(false, "", &format!("{head}{root}"), a))
    };
    // `:a` has it, and `:a:c` not: the publication is one of `:a`.
    let own = format!("apply plugin: 'maven-publish'\nsubprojects {{ {block} }}");
    let got = of("", &own);
    assert!(!got.contains("a/c=g:x") && got.contains("a/c?"), "{got}");
    assert!(got.contains("a?") || got.contains("a~"), "{got}");
    // By then `:a` has none itself.
    let got = of(
        "apply plugin: 'maven-publish'",
        &format!("{block}\napply plugin: 'maven-publish'"),
    );
    assert!(got.contains(".~") && got.contains("a?"), "{got}");
    let got = of(
        "apply plugin: 'maven-publish'",
        &format!("apply plugin: 'maven-publish'\n{block}"),
    );
    assert!(got.contains("a=g:x@1") && !got.contains("a~"), "{got}");
}

/// Two builds of one repository can have convention scripts of the same name, and each
/// uses its own.
#[test]
fn each_build_uses_its_own_convention_script() {
    let conv = |v: &str| {
        format!(
            "version = '{v}'\npublishing {{ publications {{ m(MavenPublication) {{ artifactId = 'x{v}' }} }} }}\n"
        )
    };
    let script = "plugins { id 'maven-publish'\n id 'conv' }\ndependencies { implementation \"g:v:${project.version}\" }\n";
    let files = |second: &str| {
        let own = [
            (
                "settings.gradle",
                "rootProject.name = 'r'\ninclude 'a'\n".to_string(),
            ),
            ("build.gradle", "allprojects { group = 'g' }\n".into()),
            ("a/build.gradle", script.to_string()),
            ("buildSrc/src/main/groovy/conv.gradle", conv("1")),
        ];
        let more = [
            (
                "settings.gradle",
                "rootProject.name = 's'\ninclude 'a'\n".to_string(),
            ),
            ("build.gradle", "allprojects { group = 'h' }\n".into()),
            ("a/build.gradle", script.to_string()),
            ("buildSrc/src/main/groovy/conv.gradle", conv("2")),
        ];
        let own = own.map(|(p, t)| (p.to_string(), t));
        let more = more.map(|(p, t)| (format!("{second}/{p}"), t));
        own.into_iter().chain(more).collect::<Vec<_>>()
    };
    // Whatever the order in which they are found.
    for second in ["A", "zz"] {
        let files = files(second);
        assert_eq!(
            names(&files),
            sorted(&format!("{second}/a=h:x2@2 a=g:x1@1"))
        );
        assert_eq!(
            super::blocks::rows(&read(&files)),
            sorted(&format!("{second}/a=2 a"))
        );
    }
    // A build that is included has its own too, and the logic that a build includes is
    // that of the build.
    let logic = |of: &str, v: &str| {
        let root =
            "pluginManagement { includeBuild 'logic' }\nrootProject.name = 'r'\ninclude 'a'\n"
                .to_string();
        [
            (format!("{of}settings.gradle"), root),
            (
                format!("{of}build.gradle"),
                "allprojects { group = 'g' }\n".into(),
            ),
            (format!("{of}a/build.gradle"), script.to_string()),
            (format!("{of}logic/settings.gradle"), String::new()),
            (format!("{of}logic/src/main/groovy/conv.gradle"), conv(v)),
        ]
    };
    let all: Vec<_> = logic("", "1").into_iter().chain(logic("s/", "2")).collect();
    assert_eq!(names(&all), "a=g:x1@1 s/a=g:x2@2");
    // Which one it is is not known: neither is taken.
    let mut all = files("zz");
    all.retain(|(p, _)| p != "buildSrc/src/main/groovy/conv.gradle");
    for of in ["m", "n"] {
        all.push((format!("{of}/src/main/groovy/conv.gradle"), conv("3")));
    }
    let out = read(&all);
    let own = out
        .publications
        .iter()
        .find(|p| p.coordinate.name.starts_with("g:"));
    let noted = out.diagnostics.iter().any(|d| {
        d.provenance.path == "a/build.gradle"
            && d.message.starts_with(crate::model::not_in_full::PREFIX)
    });
    assert!(
        own.is_none_or(|p| p.version.is_none()) && noted,
        "{:?}",
        out.diagnostics
    );
}

/// What the convention script of another build declares is no row of a project that has
/// one of the same name in its own build, whichever way that build has it.
#[test]
fn a_convention_script_of_another_build_declares_nothing_here() {
    let conv = |name: &str| format!("dependencies {{ implementation 'g:{name}:1' }}\n");
    let uses = "plugins { id 'java'\n id 'conv' }\n";
    let of = |logic: [&str; 2], settings: &str| {
        let files = [
            ("settings.gradle", format!("{settings}\ninclude 'a'\n")),
            ("a/build.gradle", uses.into()),
            (logic[0], conv("own")),
            ("z/settings.gradle", "include 'b'\n".into()),
            ("z/b/build.gradle", uses.into()),
            (logic[1], conv("other")),
        ];
        let files = files.map(|(p, t)| (p.to_string(), t));
        let out = read(&files);
        let mut all: Vec<String> = (out.dependencies.iter())
            .filter(|d| d.coordinate.name.starts_with("g:"))
            .map(|d| {
                let at = &out.modules[d.module.0 as usize].path;
                let maybe = if d.use_unknown { "?" } else { "" };
                format!("{at} {}{maybe}", d.coordinate.name)
            })
            .collect();
        all.sort();
        all.join(", ")
    };
    let src = "src/main/groovy/conv.gradle";
    let own = [format!("buildSrc/{src}"), format!("logic/{src}")];
    let other = format!("z/buildSrc/{src}");
    for (own, settings) in own.iter().zip(["", "includeBuild 'logic'"]) {
        let has = of([own, &other], settings);
        assert_eq!(has, "a g:own, z/b g:other", "{own}");
    }
    // No build has the one of the root: which one it is stays open.
    let nowhere = format!("m/{src}");
    let has = of([&nowhere, &other], "");
    assert!(
        !has.contains("a g:other,") && has.contains("z/b g:other"),
        "{has}"
    );
}
