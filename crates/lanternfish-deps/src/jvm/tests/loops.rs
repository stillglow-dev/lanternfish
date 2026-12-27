//! Loops, and what decides in them, as Gradle 7.6, 8.14 and 9.2 have it.

use super::{one, raw, rows_of_c, run};

/// The rows of `g:c` that settings give the scripts in `mods`, as folder and
/// version; `?` is for one that is open.
fn of_settings(settings: &str, kotlin: bool) -> String {
    let (ext, settings) = if kotlin {
        (".kts", settings.to_string())
    } else {
        ("", settings.to_string())
    };
    let root = if kotlin {
        "subprojects { if (name.startsWith(\"lib-\")) { dependencies { \"api\"(\"g:c:2\") } } else { dependencies { \"api\"(\"g:c:1\") } } }"
    } else {
        "subprojects { if (name.startsWith('lib-')) dependencies { api 'g:c:2' }\n else dependencies { api 'g:c:1' } }"
    };
    let name = |of: &str| format!("{of}.gradle{ext}");
    let names = [
        name("settings"),
        name("build"),
        name("mods/x/build"),
        name("mods/y/build"),
    ];
    let files = [
        (names[0].as_str(), settings.as_str()),
        (names[1].as_str(), root),
        (names[2].as_str(), ""),
        (names[3].as_str(), ""),
    ];
    let open = rows_of_c(&files);
    let out = run(&files);
    let mut rows = Vec::new();
    for path in &names[2..] {
        let module = super::module(&out, path);
        for d in out.dependencies.iter().filter(|d| d.module == module) {
            let maybe = if open.contains(path) { "" } else { "?" };
            let dir = path.split('/').nth(1).unwrap_or_default();
            rows.push(format!("{dir}={}{maybe}", raw(d).unwrap_or("")));
        }
    }
    rows.join(" ")
}

const FILE: &str =
    "def n = \"lib-${f.parentFile.name}\"; include n; project(\":$n\").projectDir = f.parentFile";
const FOLDER: &str = "def n = \"lib-${f.name}\"; include n; project(\":$n\").projectDir = f";

/// No loop of settings drops what is included in it, whatever it goes over.
/// Where that can be known, the projects are those of Gradle.
#[test]
fn what_a_loop_of_settings_includes_is_not_dropped() {
    let mut bad = Vec::new();
    for (settings, body, want) in [
        (
            "fileTree(dir: 'mods', include: '*/build.gradle').each { f -> @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "fileTree(dir: 'mods', include: '*/build.gradle').files.each { f -> @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "fileTree(dir: 'mods', includes: ['*/build.gradle']).forEach { f -> @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "for (f in fileTree(dir: 'mods', include: '**/build.gradle')) { @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "fileTree('mods') { include '*/build.gradle' }.each { f -> @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "fileTree('mods').matching { include '*/build.gradle' }.each { f -> @ }",
            FILE,
            "x=2 y=2",
        ),
        (
            "fileTree(dir: 'mods', include: '*/build.gradle')*.parentFile.each { f -> @ }",
            FOLDER,
            "x=2 y=2",
        ),
        (
            "fileTree(dir: 'mods', include: '*/build.gradle').collect { it.parentFile }.each { f -> @ }",
            FOLDER,
            "x=2 y=2",
        ),
        (
            "file('mods').eachFileRecurse { f -> if (f.name == 'build.gradle') { @ } }",
            FILE,
            "x=2 y=2",
        ),
        (
            "file('mods').listFiles().sort { it.name }.each { f -> @ }",
            FOLDER,
            "x=2 y=2",
        ),
        (
            "file('mods').list().each { i -> def f = file(\"mods/$i\"); @ }",
            FOLDER,
            "x=2 y=2",
        ),
        (
            "gradle.startParameter.with { file('mods').listFiles().each { f -> @ } }",
            FOLDER,
            "x=2 y=2",
        ),
        // Only one of them is asked for.
        (
            "fileTree(dir: 'mods', include: 'x/*').each { f -> @ }",
            FILE,
            "x=2 y=2? y=1?",
        ),
        (
            "fileTree(dir: 'mods', include: '*/build.gradle', exclude: 'y/**').each { f -> @ }",
            FILE,
            "x=2 y=2? y=1?",
        ),
        (
            "fileTree('mods') { exclude 'y/build.gradle' }.each { f -> @ }",
            FILE,
            "x=2 y=2? y=1?",
        ),
        // Which ones it goes over is not read.
        (
            "fileTree(dir: 'mods', include: '*/build.gradle').visit { d -> if (!d.directory) { def f = d.file; @ } }",
            FILE,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "fileTree(dir: z, include: '*/build.gradle').each { f -> @ }",
            FILE,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "files(file('mods').listFiles()).each { f -> @ }",
            FOLDER,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "def l = file('mods').listFiles(); for (int i = 0; i < l.length; i++) { def f = l[i]; @ }",
            FOLDER,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "def l = file('mods').listFiles().toList(); while (l) { def f = l.remove(0); @ }",
            FOLDER,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "java.nio.file.Files.list(file('mods').toPath()).forEach { p -> def f = p.toFile(); @ }",
            FOLDER,
            "x=2? x=1? y=2? y=1?",
        ),
        (
            "file('mods').traverse(type: groovy.io.FileType.FILES) { f -> @ }",
            FILE,
            "x=2? x=1? y=2? y=1?",
        ),
    ] {
        let settings = settings.replace('@', body);
        let is = of_settings(&settings, false);
        if is != want {
            bad.push(format!("{settings}\n  is   {is}\n  want {want}"));
        }
    }
    for (settings, want) in [
        (
            "fileTree(\"mods\") { include(\"*/build.gradle.kts\") }.forEach { f -> include(\"lib-${f.parentFile.name}\"); project(\":lib-${f.parentFile.name}\").projectDir = f.parentFile }",
            "x=2 y=2",
        ),
        (
            "mapOf(\"lib-x\" to \"x\", \"lib-y\" to \"y\").forEach { k, v -> include(k); project(\":$k\").projectDir = file(\"mods/$v\") }",
            "x=2 y=2",
        ),
        (
            "mapOf(\"lib-x\" to \"x\", \"y\" to \"y\").forEach { (k, v) -> include(k); project(\":$k\").projectDir = file(\"mods/$v\") }",
            "x=2 y=1",
        ),
        (
            "listOf(\"lib-x\" to \"x\", \"y\" to \"y\").forEach { (k, v) -> include(k); project(\":$k\").projectDir = file(\"mods/$v\") }",
            "x=2 y=1",
        ),
    ] {
        let is = of_settings(settings, true);
        if is != want {
            bad.push(format!("{settings}\n  is   {is}\n  want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A child that nothing which is read includes has no children that are.
#[test]
fn a_loop_in_a_loop_over_children_leaves_the_projects_known() {
    let known = "include 'a', 'b', 'c:d'\n";
    let sets = "def set(p) { p.buildFileName = \"${p.name}.gradle\"; p.children.each { set(it) } }\nrootProject.children.each { set(it) }\n";
    let nested = "rootProject.children.each { p -> p.buildFileName = \"${p.name}.gradle\"\n p.children.each { q -> q.buildFileName = \"${q.name}.gradle\" } }\n";
    let root = "project(':a') { dependencies { api 'g:c:1' } }\nproject(':c:d') { dependencies { api 'g:c:1' } }\n";
    for (more, loops) in [
        ("", sets),
        ("include(*gradle.ext.more)\n", sets),
        ("gradle.ext.more.each { include it }\n", sets),
        ("include(*gradle.ext.more)\n", nested),
    ] {
        let settings = format!("{known}{more}{loops}");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", root),
            ("a/a.gradle", "dependencies { api 'g:o:2' }"),
            ("b/b.gradle", ""),
            ("c/c.gradle", ""),
            ("c/d/d.gradle", ""),
        ];
        assert_eq!(
            rows_of_c(&files),
            ["a/a.gradle", "c/d/d.gradle"],
            "{settings}"
        );
        assert_eq!(raw(one(&run(&files), "a/a.gradle", "g:o")), Some("2"));
    }
}
