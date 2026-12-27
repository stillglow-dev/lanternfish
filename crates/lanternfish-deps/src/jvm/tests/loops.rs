//! Loops, and what decides in them, as Gradle 7.6, 8.14 and 9.2 have it.

use super::blocks::{check, check_each, gives};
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
            "fileTree(dir: 'mods', include: '/*/build.gradle', exclude: 'y').each { f -> @ }",
            FILE,
            "x=2 y=2? y=1?",
        ),
        (
            "fileTree(dir: 'mods', includes: ['x/', 'y'], excludes: ['z/']).each { f -> @ }",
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

/// A condition on what a loop goes over decides for which projects its body is,
/// in each form of a loop and of a condition.
#[test]
fn a_condition_on_the_text_of_a_loop_counts() {
    check(
        false,
        &[
            (
                "['a', 'b'].each { n -> if (n != 'a') project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "['a', 'b'].each { if (it != 'a') project(\":$it\") { @D@ } }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> if (n == 'a') { println n } else project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> if (n == 'a') return\n project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> project(\":$n\") { if (n == 'a') return\n @D@ } }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> def p = project(\":$n\"); if (n == 'a') return\n p.@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> def p = \":$n\"; if (p != ':a') project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> def skip = n == 'a'; if (!skip) project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> n != 'a' && project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> n == 'a' || project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> n == 'a' ? println(n) : project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> switch (n) { case 'a': break; default: project(\":$n\").@D@ } }",
                "b",
            ),
            (
                "['a', 'b', 'c-bom'].each { n -> switch (n) { case 'a': case 'b': project(\":$n\").@D@; break; default: println n } }",
                "a b",
            ),
            (
                "for (n in ['a', 'b', 'c-bom']) { if (n == 'b') continue; project(\":$n\").@D@ }",
                "a c-bom",
            ),
            (
                "for (String n : ['a', 'b']) if (n != 'a') project(\":$n\").@D@",
                "a? b? c-bom? root?",
            ),
            (
                "def all = ['a', 'b']\nfor (n in all) { if (n.startsWith('a')) continue; project(\":$n\").@D@ }",
                "b",
            ),
            (
                "def skip = ['a']\n['a', 'b'].each { n -> if (n in skip) return\n project(\":$n\").@D@ }",
                "b",
            ),
            (
                "def skip = 'a'\n['a', 'b'].each { n -> if (n != skip) project(\":$n\").@D@ }",
                "b",
            ),
            (
                "ext.skip = ['a']\n['a', 'b'].each { n -> if (!skip.contains(n)) project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].each { n -> if (n.endsWith('b') && !n.isEmpty()) project(\":$n\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].findAll { it != 'a' }.each { project(\":$it\").@D@ }",
                "b",
            ),
            (
                "['a', 'b'].collect { \":$it\" }.each { p -> if (p != ':a') project(p).@D@ }",
                "b",
            ),
            // It decides for others too that are named in the loop.
            (
                "['a', 'b'].each { n -> if (n == 'z') project(':c-bom').@D@ }",
                "",
            ),
            (
                "['a', 'b'].each { n -> if (n == 'a') project(':c-bom').@D@ }",
                "c-bom",
            ),
            (
                "['x', 'y'].each { m -> ['a', 'b'].each { n -> if (n != 'a') project(\":$n\").@D@ } }",
                "b",
            ),
            (
                "['x', 'y'].each { m -> ['a', 'b'].each { n -> if (m == 'x') project(\":$n\").@D@ } }",
                "a b",
            ),
            (
                "['x', 'y'].each { m -> ['a', 'b'].each { n -> if (m == 'z') project(\":$n\").@D@ } }",
                "",
            ),
            // It is not known, or goes by the order of them. What asks for
            // something else makes no difference, as `if (x)` makes none.
            (
                "['a', 'b'].each { n -> if (n =~ 'a') return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['a', 'b'].each { n -> if (x(n)) return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['a', 'b'].each { n -> if (n == \"${z}\") return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['a', 'b'].eachWithIndex { n, i -> if (i == 0) return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['a', 'b'].any { n -> project(\":$n\").@D@; n == 'a' }",
                "a? b?",
            ),
            (
                "for (n in ['a', 'b', 'c-bom']) { if (n == 'b') break; project(\":$n\").@D@ }",
                "a? b? c-bom?",
            ),
            (
                "def l = ['a']\nif (z) l << 'b'\n['a', 'b'].each { n -> if (n in l) return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['x', 'y'].each { m -> ['a', 'b'].each { n -> if (m =~ 'x') project(\":$n\").@D@ } }",
                "a? b?",
            ),
            ("['x', 'y'].each { m -> if (z(m)) project(':a').@D@ }", "a"),
            // In Groovy what is run later finds the last one in the variable.
            (
                "for (p in subprojects) { p.afterEvaluate { p.@D@ } }",
                "a? b? c-bom?",
            ),
            (
                "for (p in subprojects) { if (p.name == 'a') p.afterEvaluate { p.@D@ } }",
                "a? b? c-bom?",
            ),
            ("for (p in subprojects) { p.with { p.@D@ } }", "a b c-bom"),
            (
                "for (n in ['a', 'b']) { project(\":$n\") { afterEvaluate { if (n == 'a') return\n @D@ } } }",
                "a? b?",
            ),
            (
                "['a', 'b'].each { n -> project(\":$n\") { afterEvaluate { if (n == 'a') return\n @D@ } } }",
                "b",
            ),
            // What follows a branch without a block is for all again.
            (
                "['a', 'b'].each { n -> switch (n) { case 'a': break\n default: project(\":$n\") { if (name == 'z') println 'x'\n plugins.withId('java') { @D@ } } } }",
                "b",
            ),
        ],
    );
    check(
        true,
        &[
            (
                "listOf(\"a\", \"b\").forEach { n -> if (n == \"a\") return@forEach\n project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "listOf(\"a\", \"b\").forEach { if (it != \"a\") project(\":$it\") { @D@ } }",
                "b",
            ),
            (
                "for (n in listOf(\"a\", \"b\")) { when (n) { \"a\" -> {}\n else -> project(\":$n\") { @D@ } } }",
                "b",
            ),
            (
                "for (n in listOf(\"a\", \"b\")) { if (n == \"a\") continue\n project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "listOf(\"a\", \"b\").filter { it != \"a\" }.forEach { project(\":$it\") { @D@ } }",
                "b",
            ),
            (
                "listOf(\"a\", \"b\").filterNot { it == \"a\" }.forEach { project(\":$it\") { @D@ } }",
                "b",
            ),
            (
                "val skip = setOf(\"a\")\nlistOf(\"a\", \"b\").forEach { n -> if (n !in skip) project(\":$n\") { @D@ } }",
                "b",
            ),
            (
                "listOf(\"a\", \"b\").forEachIndexed { i, n -> if (i > 0) project(\":$n\") { @D@ } }",
                "a? b?",
            ),
        ],
    );
}

/// What leaves a block that is run later leaves that block alone, and holds for
/// what follows in it.
#[test]
fn a_return_in_a_block_that_is_run_later_counts_there() {
    check_each(
        false,
        &[
            (
                "plugins.withId('java') { if (name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "plugins.withId('java') { p -> if (project.name == 'a') { return }\n @D@ }",
                "b c-bom",
            ),
            (
                "plugins.withId('java') { if (name != 'a') { @D@ } }",
                "b c-bom",
            ),
            (
                "plugins.withId('java') { if (path in [':a']) return }\n @D@",
                "a b c-bom",
            ),
            (
                "plugins.withType(JavaPlugin) { if (name.startsWith('c')) return\n @D@ }",
                "a b",
            ),
            (
                "project.plugins.withType(JavaPlugin).configureEach { if (name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            ("afterEvaluate { if (name == 'a') return\n @D@ }", "b c-bom"),
            (
                "plugins.withId('java') { if (x) return\n @D@ }",
                "a b c-bom",
            ),
            (
                "plugins.withId('java') { if (name =~ 'a') return\n @D@ }",
                "a? b? c-bom?",
            ),
            // Those have a name of their own.
            (
                "pluginManager.withPlugin('java') { if (name == 'a') return\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "pluginManager.withPlugin('java') { if (project.name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "tasks.register('x') { if (name == 'a') return\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "configurations.all { if (project.name == 'a') return\n project.@D@ }",
                "b c-bom",
            ),
        ],
    );
    check_each(
        true,
        &[
            (
                "plugins.withId(\"java\") { if (name == \"a\") return@withId\n @D@ }",
                "b c-bom",
            ),
            (
                "plugins.withType<JavaPlugin> { if (name == \"a\") return@withType\n @D@ }",
                "b c-bom",
            ),
            (
                "pluginManager.withPlugin(\"java\") { if (project.name == \"a\") return@withPlugin\n @D@ }",
                "b c-bom",
            ),
        ],
    );
}

/// A condition holds for the project whatever name it has, and a name for
/// whatever it goes by.
#[test]
fn a_condition_counts_for_each_name_of_the_project() {
    check_each(
        false,
        &[
            (
                "switch (name) { case 'a': def q = project; q.@D@; break }",
                "a",
            ),
            ("def q = project; if (name == 'a') q.@D@", "a"),
            ("def q = it; if (name == 'a') return\n q.@D@", "b c-bom"),
            (
                "def isA = name == 'a'; afterEvaluate { if (isA) return\n @D@ }",
                "b c-bom",
            ),
            (
                "def m = name; def isA = m == 'a'; if (isA) return\n @D@",
                "b c-bom",
            ),
            ("name != 'a' && @D@", "b c-bom"),
            ("name != 'a' ? @D@ : null", "b c-bom"),
            ("name == 'a' ? null : @D@", "b c-bom"),
            ("if (name == 'a') return @D@", "a"),
            ("if (name == 'a') return @D@\n else println 'x'", "a"),
            ("if (name == 'a') rootProject.@D@", "root"),
            ("if (name == 'z') rootProject.@D@", ""),
            ("if (it.file('x').exists()) rootProject.@D@", "root"),
        ],
    );
    check(
        false,
        &[
            // A name without a receiver is that of the script here.
            (
                "subprojects.each { p -> p.dependencies { if (name == 'a') implementation 'g:c:1.4' } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects.each { p -> p.dependencies { if (p.name == 'a') implementation 'g:c:1.4' } }",
                "a",
            ),
            (
                "childProjects.each { name, p -> if (name == 'a') return\n p.@D@ }",
                "a? b? c-bom?",
            ),
        ],
    );
    check_each(
        true,
        &[
            ("val q = project; if (name == \"a\") q.@D@", "a"),
            (
                "val q = this; if (name == \"a\") return@subprojects\n q.@D@",
                "b c-bom",
            ),
        ],
    );
    check(
        true,
        &[
            (
                "fun Project.isA() = name == \"a\"\nsubprojects { if (isA()) return@subprojects\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "val Project.isA get() = name == \"a\"\nsubprojects { if (isA) return@subprojects\n @D@ }",
                "a? b? c-bom?",
            ),
        ],
    );
}

/// A property that is set for some projects is that of those, and of the ones
/// below them.
#[test]
fn a_property_of_one_project_is_none_of_the_others() {
    let row = "subprojects { dependencies { api \"g:c:$v\" } }";
    let mut bad = Vec::new();
    for (root, want) in [
        (
            "project(':a') { ext.v = '2' }\next.v = '1'\n@",
            "a=2 a/x=2 b=1",
        ),
        ("project(':a').ext.v = '2'\next.v = '1'\n@", "a=2 a/x=2 b=1"),
        (
            "project(':a') { ext { v = '2' } }\next.v = '1'\n@",
            "a=2 a/x=2 b=1",
        ),
        (
            "project(':a') { ext.set('v', '2') }\next.v = '1'\n@",
            "a=2 a/x=2 b=1",
        ),
        (
            "project(':a') { project.ext.v = '2' }\next.v = '1'\n@",
            "a=2 a/x=2 b=1",
        ),
        (
            "ext.v = '1'\nproject(':a:x').ext.v = '2'\n@",
            "a=1 a/x=2 b=1",
        ),
        (
            "ext.v = '1'\nconfigure([project(':a'), project(':b')]) { ext.v = '2' }\n@",
            "a=2 a/x=2 b=2",
        ),
        (
            "ext.v = '1'\nsubprojects { ext.v = '2' }\nproject(':a').ext.v = '3'\n@",
            "a=3 a/x=2 b=2",
        ),
        (
            "ext.v = '1'\nallprojects { ext.v = '2' }\n@",
            "a=2 a/x=2 b=2",
        ),
        // It is read before that, or set only sometimes.
        (
            "ext.v = '1'\n@\nproject(':a').ext.v = '2'",
            "a=2 | 1 a/x=2 | 1 b=1",
        ),
        (
            "ext.v = '1'\nif (z) project(':a').ext.v = '2'\n@",
            "a=2 | 1 a/x=2 | 1 b=1",
        ),
        (
            "ext.v = '1'\nsubprojects.find { it.name == 'a' }.ext.v = '2'\n@",
            "a=2 | 1 a/x=2 | 1 b=2 | 1",
        ),
        (
            "subprojects { ext.v = z ? '2' : '1' }\n@",
            "a=2 | 1 a/x=2 | 1 b=2 | 1",
        ),
        // It is read between the two.
        (
            "subprojects { ext.v = '1' }\nsubprojects { @ }\nsubprojects { ext.v = '2' }",
            "a=1 | 2 a/x=1 | 2 b=1 | 2",
        ),
        // A variable of the script comes before all of them.
        (
            "def v = '1'\nproject(':a') { ext.v = '2' }\n@",
            "a=1 a/x=1 b=1",
        ),
    ] {
        let root = root.replace('@', row);
        let files = [
            ("settings.gradle", "include 'a', 'a:x', 'b'\n"),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("a/x/build.gradle", ""),
            ("b/build.gradle", ""),
        ];
        let out = run(&files);
        let of = |dir: &str| {
            let row = one(&out, &format!("{dir}/build.gradle"), "g:c");
            format!("{dir}={}", raw(row).unwrap_or(""))
        };
        let is = ["a", "a/x", "b"].map(of).join(" ");
        if is != want {
            bad.push(format!("{root}\n  is   {is}\n  want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A name without a receiver is read from the project that has it there, which
/// need not be the one that the dependency is for.
#[test]
fn a_variable_is_read_from_the_project_that_names_are_of() {
    let mut bad = Vec::new();
    let set = "ext.v = '1'\nsubprojects { ext.v = '2' }\n";
    let row = "dependencies { api \"g:c:$v\" }";
    for (root, want) in [
        ("subprojects.each { p -> p.@ }", "1"),
        ("subprojects { p -> p.@ }", "2"),
        ("project(':a').@", "1"),
        ("project(':a') { @ }", "2"),
        ("subprojects.each { p -> p.with { @ } }", "2"),
        ("subprojects.each { p -> p.afterEvaluate { p.@ } }", "1"),
        (
            "subprojects.each { p -> p.dependencies.add('api', \"g:c:$v\") }",
            "1",
        ),
        ("configure(subprojects) { p -> p.@ }", "2"),
    ] {
        let root = format!("{set}{}\n", root.replace('@', row));
        let files = [
            ("settings.gradle", "include 'a'\n"),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
        ];
        let out = run(&files);
        let is = raw(one(&out, "a/build.gradle", "g:c"));
        if is != Some(want) {
            bad.push(format!("{root}  is {is:?}, want {want}"));
        }
    }
    let files = [
        ("settings.gradle", "include 'a'\n"),
        (
            "build.gradle",
            &format!("{set}subprojects {{ rootProject.{row} }}\n"),
        ),
        ("a/build.gradle", ""),
    ];
    assert_eq!(rows_of_c(&files), ["build.gradle?"]);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// What settings declare for projects is no row of theirs, and is told of.
#[test]
fn dependencies_that_settings_declare_are_told_of() {
    for settings in [
        "gradle.beforeProject { p -> p.dependencies { api 'g:c:1' } }",
        "gradle.beforeProject { p -> p.afterEvaluate { p.dependencies { api 'g:c:1' } } }",
        "gradle.allprojects { afterEvaluate { dependencies { api 'g:c:1' } } }",
        "gradle.rootProject { subprojects { dependencies { api 'g:c:1' } } }",
        "gradle.projectsLoaded { it.rootProject.subprojects.each { it.dependencies.add('api', 'g:c:1') } }",
        "gradle.lifecycle.beforeProject { dependencies { api 'g:c:1' } }",
        "gradle.beforeProject { dependencies.add('api', 'g:c:1') }",
    ] {
        let settings = format!("include 'a'\n{settings}\n");
        let out = run(&[
            ("settings.gradle", settings.as_str()),
            ("build.gradle", ""),
            ("a/build.gradle", ""),
        ]);
        let told = out.diagnostics.iter().filter(|d| {
            d.message
                .contains("settings declare for projects are not listed")
                && d.provenance.line == Some(2)
        });
        assert_eq!(told.count(), 1, "{settings}");
    }
    let own = "buildscript { dependencies { classpath 'g:c:1' } }\ninclude 'a'\n";
    let out = run(&[("settings.gradle", own), ("a/build.gradle", "")]);
    assert!(
        !out.diagnostics
            .iter()
            .any(|d| d.message.contains("settings declare"))
    );
}

/// What a project is asked to have is known where its own script says that it
/// has it, and is open where that is not said.
#[test]
fn what_a_project_is_asked_to_have_is_looked_for() {
    let rows = |root: &str, own: &str, kotlin: bool| {
        let ext = if kotlin { ".kts" } else { "" };
        let names = ["settings", "build", "a/build", "b/build"].map(|n| format!("{n}.gradle{ext}"));
        let of_b = "plugins { base }\n";
        rows_of_c(&[
            (names[0].as_str(), "include(\"a\", \"b\")\n"),
            (names[1].as_str(), root),
            (names[2].as_str(), own),
            (names[3].as_str(), of_b),
        ])
    };
    let dep = "dependencies { api 'g:c:1' }";
    let (a, b) = ("a/build.gradle", "b/build.gradle?");
    for (cond, own, first) in [
        (
            "plugins.hasPlugin('java')",
            "plugins { id 'java-library' }",
            a,
        ),
        ("pluginManager.hasPlugin('java')", "apply plugin: 'war'", a),
        (
            "it.plugins.hasPlugin('x.y')",
            "plugins { id 'x.y' version '1' }",
            a,
        ),
        (
            "extensions.findByName('android') != null",
            "apply plugin: 'com.android.library'",
            a,
        ),
        (
            "extensions.findByName('publishing')",
            "plugins { id 'maven-publish' }",
            a,
        ),
        (
            "configurations.findByName('implementation') != null",
            "plugins { id 'java' }",
            a,
        ),
        (
            "plugins.hasPlugin('java')",
            "if (z) apply plugin: 'java'",
            "a/build.gradle?",
        ),
        (
            "plugins.hasPlugin('war')",
            "plugins { id 'java' }",
            "a/build.gradle?",
        ),
        ("plugins.hasPlugin('java')", "", "a/build.gradle?"),
    ] {
        let root = format!("subprojects {{ afterEvaluate {{ if ({cond}) {{ {dep} }} }} }}\n");
        assert_eq!(rows(&root, own, false), [first, b], "{cond} / {own}");
        // The script of the project comes after this.
        let root = format!("subprojects {{ if ({cond}) {{ {dep} }} }}\n");
        assert_eq!(rows(&root, own, false), ["a/build.gradle?", b], "{cond}");
    }
    let not = format!(
        "subprojects {{ afterEvaluate {{ if (!plugins.hasPlugin('java')) {{ {dep} }} }} }}\n"
    );
    assert_eq!(rows(&not, "plugins { id 'java' }", false), [b]);
    let none = not.replace(
        "!plugins.hasPlugin('java')",
        "extensions.findByName('java') == null",
    );
    assert_eq!(rows(&none, "plugins { id 'java' }", false), [b]);
    let named = format!(
        "subprojects {{ afterEvaluate {{ p ->\n def e = p.extensions.findByName('android')\n if (e != null && p.name == 'a') p.{dep} }} }}\n"
    );
    let own = "apply plugin: 'com.android.application'";
    assert_eq!(rows(&named, own, false), [a]);
    let kotlin = "subprojects { afterEvaluate { dependencies {\n val hasJvm = configurations.findByName(\"jvmMainApi\") != null\n if (this@afterEvaluate.name != \"c\") { if (hasJvm) { \"jvmMainApi\"(\"g:c:1\") } } } } }\n";
    let own = "plugins { kotlin(\"multiplatform\") }\nkotlin { jvm() }\n";
    let (a, b) = ("a/build.gradle.kts", "b/build.gradle.kts?");
    assert_eq!(rows(kotlin, own, true), [a, b]);
    let without = own.replace("jvm()", "js()");
    assert_eq!(rows(kotlin, &without, true), ["a/build.gradle.kts?", b]);
}

/// The time grows with the length of what is read, and not faster.
#[test]
fn what_is_long_is_read_in_time() {
    let dep = "dependencies { api 'g:c:1' }";
    let names = |n: usize| {
        (0..n)
            .map(|i| format!("'n{i}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let lines = |n: usize, line: &str| {
        (0..n)
            .map(|i| line.replace('#', &i.to_string()))
            .collect::<String>()
    };
    type Of<'t> = &'t dyn Fn(usize) -> (String, String);
    let plain = "include 'a'\n".to_string();
    let cases: [(&str, usize, Of<'_>); 9] = [
        ("if", 16_000, &|n| {
            (
                plain.clone(),
                format!("subprojects {{ {}{dep} }}", "if (name != 'x') ".repeat(n)),
            )
        }),
        ("closures", 16_000, &|n| {
            (
                plain.clone(),
                format!("{}{dep}{}", "x { ".repeat(n), " }".repeat(n)),
            )
        }),
        ("brackets", 16_000, &|n| {
            (
                plain.clone(),
                format!("{}1{}\n{dep}", "x(".repeat(n), ")".repeat(n)),
            )
        }),
        ("contains", 6_400, &|n| {
            (
                format!(
                    "def l = [{}]\nl.each {{ if (l.contains(it)) include it }}\n",
                    names(n)
                ),
                dep.into(),
            )
        }),
        ("in", 6_400, &|n| {
            (
                format!(
                    "def l = [{}]\n(l - l).each {{ include it }}\nfor (m in l) if (m in l) include m\n",
                    names(n)
                ),
                dep.into(),
            )
        }),
        ("put", 6_400, &|n| {
            (
                format!(
                    "def m = [:]\n{}m.each {{ k, v -> include k }}\n",
                    lines(n, "m.put('n#', 'x')\n")
                ),
                dep.into(),
            )
        }),
        ("switch", 1_600, &|n| {
            (
                plain.clone(),
                format!(
                    "subprojects {{ switch (name) {{\n{}default: {dep} }} }}",
                    lines(n, "case 'n#': if (x) break\n")
                ),
            )
        }),
        ("cases", 1_600, &|n| {
            (
                plain.clone(),
                format!(
                    "subprojects {{ switch (name) {{\n{}default: {dep} }} }}",
                    lines(n, "case 'n#': a()\n")
                ),
            )
        }),
        ("returns", 8_000, &|n| {
            (
                plain.clone(),
                format!(
                    "subprojects {{\n{}{dep} }}",
                    lines(n, "if (name == 'n#') return\n")
                ),
            )
        }),
    ];
    let mut bad = Vec::new();
    for (name, n, of) in cases {
        let time = |n: usize| {
            let (settings, root) = of(n);
            let files = [
                ("settings.gradle", settings.as_str()),
                ("build.gradle", root.as_str()),
                ("a/build.gradle", ""),
            ];
            super::timed(&files).1.as_secs_f64()
        };
        // Four times as long, with room for a machine that does more; a square
        // would be sixteen. What else the machine does only adds to a time, so
        // the least of some counts.
        let (mut half, mut whole) = (f64::MAX, f64::MAX);
        let in_step = (0..12).any(|_| {
            half = half.min(time(n / 4));
            whole = whole.min(time(n));
            whole <= 9.0 * half + 0.05
        });
        if !in_step {
            bad.push(format!(
                "{name}: {half:.3} s, and four times as long {whole:.3} s"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Where more is said than is followed, that is told and leaves the row open.
#[test]
fn what_is_too_long_is_told_and_open() {
    let dep = "dependencies { api 'g:c:1' }";
    let returns = |n: usize| {
        (0..n)
            .map(|i| format!("if (name == 'n{i}') return\n"))
            .collect::<String>()
    };
    let cases = |n: usize| {
        (0..n)
            .map(|i| format!("case 'n{i}': x(); break\n"))
            .collect::<String>()
    };
    let inner = |n: usize| "if (name != 'x') ".repeat(n);
    for (root, told) in [
        (format!("subprojects {{\n{}{dep} }}", returns(60)), false),
        (format!("subprojects {{\n{}{dep} }}", returns(70)), true),
        (
            format!(
                "subprojects {{ switch (name) {{\n{}default: {dep} }} }}",
                cases(30)
            ),
            false,
        ),
        (
            format!(
                "subprojects {{ switch (name) {{\n{}default: {dep} }} }}",
                cases(40)
            ),
            true,
        ),
        (format!("subprojects {{ {}{dep} }}", inner(60)), false),
        (format!("subprojects {{ {}{dep} }}", inner(200)), true),
    ] {
        let files = [
            ("settings.gradle", "include 'a'\n"),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
        ];
        let start = &root[..80];
        let row = if told {
            "a/build.gradle?"
        } else {
            "a/build.gradle"
        };
        assert_eq!(rows_of_c(&files), [row], "{start}");
        let is = run(&files)
            .diagnostics
            .iter()
            .any(|d| d.message.contains("than are followed"));
        assert_eq!(is, told, "{start}");
    }
}

/// Words of the language where they are a member, `; else`, lines that a `\`
/// joins, and lists that are put together or may be changed.
#[test]
fn what_only_a_token_tells_apart_is_read() {
    check(
        false,
        &[
            (
                "subprojects { if (name == 'a') println 'x'; else @D@ }",
                "b c-bom",
            ),
            (
                "subprojects { if (name == 'a') { println 'x' }; else { @D@ } }",
                "b c-bom",
            ),
            (
                "subprojects { if (name == 'a') { println 'x' }\n else if (name == 'b') @D@\n else println 'y' }",
                "b",
            ),
            (
                "subprojects { if (name == 'a') println 'x'; else if (name == 'b') println 'y'; else @D@ }",
                "c-bom",
            ),
            (
                "subprojects { if (name == 'a') \\\n return\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { if (name \\\n == 'a') return\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "class X { def 'if'(a) { this }\n def 'else'(c) { c() } }\nsubprojects { def x = new X(); x.if(name == 'a'); @D@ }",
                "a b c-bom",
            ),
            (
                "class X { def 'if'(a) { this }\n def 'else'(c) { c() } }\nsubprojects { def x = new X(); x.else { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "subprojects { def x = [return: 1]; if (name == 'a') { x.return }\n @D@ }",
                "a b c-bom",
            ),
            (
                "subprojects { def x = [return: 1]; x.return\n @D@ }",
                "a b c-bom",
            ),
            (
                "def l = ['a', 'b']\n(l - 'a').each { project(\":$it\") { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "def l = ['a', 'b']\n(l - ['a']).each { project(\":$it\") { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "def l = ['a', 'b'] - 'a'\nl.each { project(\":$it\") { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "configure(subprojects - [project(':a')]) { @D@ }",
                "b c-bom",
            ),
            (
                "def l = ['a']\nif (System.getenv('NOPE')) l << 'b'\nsubprojects { if (name in l) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def l = ['a', 'b']\nif (System.getenv('NOPE')) l.remove('b')\nl.each { project(\":$it\") { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "def l = ['a']\nif (System.getenv('NOPE')) l = ['b']\nsubprojects { if (l.contains(name)) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "ext.l = ['a']\nif (System.getenv('NOPE')) ext.l = ['b']\nsubprojects { if (rootProject.l.contains(name)) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def m = [a: 1]\nif (System.getenv('NOPE')) m.b = 2\nsubprojects { if (m.containsKey(name)) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def x = 'a'\nif (System.getenv('NOPE')) x = 'b'\nsubprojects { if (name == x) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def x = 'a'\ndef f(p) { p.name == 'a' }\nsubprojects { if (f(it)) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def l = ['a']\ndef k = l\nif (System.getenv('NOPE')) k << 'b'\nsubprojects { if (name in l) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "def l = ['a']\ndef k = l\ndef j = k\nif (System.getenv('NOPE')) j.add('b')\n['a', 'b'].each { n -> if (n in l) { project(\":$n\") { @D@ } } }",
                "a? b?",
            ),
            (
                "def l = ['a', 'b']\nconfigure([*l, 'c-bom'].collect { project(\":$it\") }) { @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "def l = [project(':a')]\nconfigure([*l, project(':b')]) { @D@ }",
                "a b",
            ),
            (
                "def skip(p) { return p.name == 'a' }\nsubprojects { p -> if (skip(p)) return\n @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def all(String... n) { n.each { x -> project(\":$x\") { @D@ } } }\nall('a', 'b')",
                "a? b? c-bom? root?",
            ),
            (
                "def l = ['a', 'b']\n[*l, 'c-bom'].each { project(\":$it\") { @D@ } }",
                "a b c-bom",
            ),
            (
                "def l = ['a', 'b']\nconfigure([*l].collect { project(\":$it\") }) { @D@ }",
                "a? b? c-bom? root?",
            ),
        ],
    );
    check(
        true,
        &[
            (
                "subprojects { if (name == \"a\") println(\"x\"); else @D@ }",
                "b c-bom",
            ),
            (
                "subprojects { if (name == \"a\") { println(\"x\") }\n else if (name == \"b\") @D@\n else println(\"y\") }",
                "b",
            ),
            (
                "class X { fun `if`(a: Boolean) = this\n fun `else`(c: () -> Unit) { c() } }\nsubprojects { val x = X(); x.`if`(name == \"a\"); @D@ }",
                "a b c-bom",
            ),
            (
                "val l = listOf(\"a\", \"b\")\n(l - \"a\").forEach { project(\":$it\") { @D@ } }",
                "a? b? c-bom? root?",
            ),
            (
                "val l = mutableListOf(\"a\")\nif (System.getenv(\"NOPE\") != null) l.add(\"b\")\nsubprojects { if (name in l) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "var x = \"a\"\nif (System.getenv(\"NOPE\") != null) x = \"b\"\nsubprojects { if (name == x) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "fun all(vararg n: String) { n.forEach { project(\":$it\") { @D@ } } }\nall(\"a\", \"b\")",
                "a? b? c-bom? root?",
            ),
        ],
    );
}

/// More of the same: each of these is told from the one beside it by one thing.
#[test]
fn what_decides_is_told_from_what_looks_like_it() {
    check(
        false,
        &[
            ("subprojects { name != 'a' && name != 'b' && @D@ }", "c-bom"),
            (
                "subprojects { name == 'a' || name == 'b' && @D@ }",
                "a? b? c-bom?",
            ),
            (
                "afterEvaluate { if (plugins.hasPlugin('zz')) { @D@ } }",
                "root",
            ),
            (
                "def foo(c) { c.delegate = [name: 'a']; c.resolveStrategy = 1; c() }\nsubprojects { p -> foo { if (name == 'a') return\n p.@D@ } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { switch (z ?: 'k') { case 'k': if (name == 'a') break\n @D@ } }",
                "b c-bom",
            ),
            (
                "['a', 'b'].each { n -> if (\"$n\" in ['a']) return\n project(\":$n\").@D@ }",
                "a? b?",
            ),
            (
                "['a', 'b', 'c-bom'].each { n -> if (n.startsWith('c')) return\n project(\":$n\").@D@ }",
                "a b",
            ),
            (
                "['a', 'b', 'c-bom'].each { n -> if (n.endsWith('m')) return\n project(\":$n\").@D@ }",
                "a b",
            ),
            (
                "subprojects { if (name != 'b') if (name != 'a') println 'x'\n @D@ }",
                "a b c-bom",
            ),
            ("if (name ==~ /zz.*/) { println 'x' }\n@D@", "root"),
            ("if (name ==~ /r.*/) { @D@ }", "root?"),
            ("if (name.length() > 3 || name ==~ /r.*/) { @D@ }", "root?"),
            ("if (z.length() > 3) { @D@ }", "root"),
            (
                "def l = ['a']\nif (l.contains('b')) l << 'c-bom'\nl << 'b'\nsubprojects { if (name in l) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "['a', 'b'].each { n -> subprojects { p -> if (n == 'a') if (p.name == 'b') return\n p.@D@ } }",
                "a b? c-bom",
            ),
            (
                "subprojects { if (name != 'b') if (name == 'a') return\ndependencies.api 'g:c:1' }",
                "b c-bom",
            ),
        ],
    );
    // Which of two loops leaves out the project is not told apart.
    let two = gives(
        false,
        "['a', 'b'].each { n -> subprojects { p -> if (n == 'a' && p.name == 'a') return\n p.@D@ } }",
    );
    assert!(two.contains("a?"), "{two}");
    check(
        true,
        &[
            (
                "fun setOf(vararg x: String) = emptySet<String>()\nlistOf(\"a\", \"b\").forEach { n -> if (n in setOf(\"a\")) return@forEach\n project(\":$n\") { @D@ } }",
                "a? b?",
            ),
            (
                "val m = \"a\"\nlistOf(z).forEach { m -> listOf(\"a\", \"b\").forEach { n -> if (n != m) project(\":$n\") { @D@ } } }",
                "a? b?",
            ),
            (
                "subprojects { fun f(n: String): Triple<Map<String, List<String>>, List<String>, Set<String>>? { if (name == \"a\") return null\n return null }\n @D@ }",
                "a b c-bom",
            ),
            (
                "fun f(n: String): List<*>? { if (name == \"a\") return null\n return null }\n@D@",
                "root",
            ),
        ],
    );
}

/// More conditions around one another than are followed.
#[test]
fn more_conditions_than_are_followed_are_told() {
    let root = |n: usize| {
        let open: String = (0..n).map(|i| format!("if (name != 'x{i}') {{ ")).collect();
        let dep = "dependencies { api 'g:c:1' }";
        format!("subprojects {{ {open}{dep}{} }}\n", " }".repeat(n))
    };
    for (n, want) in [(60, "a/build.gradle"), (70, "a/build.gradle?")] {
        let root = root(n);
        let files = [
            ("settings.gradle", "include 'a'\n"),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
        ];
        assert_eq!(rows_of_c(&files), [want], "{n}");
        let told = format!("{:?}", run(&files).diagnostics);
        assert_eq!(told.contains("than are followed"), n > 64, "{told}");
    }
}

/// A loop in a loop over projects.
#[test]
fn a_condition_on_the_outer_loop_counts_in_the_inner_one() {
    let dep = "dependencies { api 'g:c:1' }";
    let mut bad = Vec::new();
    for (root, want) in [
        (
            "subprojects { p -> p.subprojects { q -> if (p.name == 'a') q.@ } }",
            "a/x? a? b/y? b?",
        ),
        (
            "subprojects { p -> if (p.name == 'a') p.subprojects { q -> q.@ } }",
            "a/x? a? b/y? b?",
        ),
        (
            "['a', 'b'].each { n -> project(\":$n\").subprojects { if (n == 'a') return\n @ } }",
            "b/y",
        ),
        (
            "['a', 'b'].each { n -> if (n != 'a') project(\":$n\").subprojects { @ } }",
            "b/y",
        ),
        (
            "['a', 'b'].each { n -> if (n == 'z') project(\":$n\").subprojects { @ } }",
            "root?",
        ),
        (
            "['a', 'b'].each { n -> if (n != 'a') project(\":$n\").allprojects { @ } }",
            "b b/y",
        ),
        (
            "['a', 'b'].each { n -> if (n =~ 'a') project(\":$n\").subprojects { @ } }",
            "a/x? b/y?",
        ),
        (
            "subprojects { p -> p.childProjects.values().each { q -> if (p.name == 'a') q.@ } }",
            "a/x? a? b/y? b?",
        ),
        (
            "allprojects { p -> p.childProjects.values().each { q -> q.@ } }",
            "a a/x b b/y",
        ),
        (
            "allprojects { p -> if (p.name == 'a') p.childProjects.values().each { q -> q.@ } }",
            "a/x? a? b/y? b?",
        ),
        ("childProjects.values().each { q -> q.@ }", "a b"),
        (
            "['a', 'b'].each { n -> project(\":$n\") { p -> if (p.name == 'a') p.subprojects { @ } } }",
            "a/x?",
        ),
        (
            "configure([project(':a'), project(':b')]) { p -> if (p.name == 'a') p.allprojects { @ } }",
            "a/x? a? b/y? b?",
        ),
    ] {
        let root = root.replace('@', dep);
        let rows = rows_of_c(&[
            ("settings.gradle", "include 'a', 'b', 'a:x', 'b:y'\n"),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("a/x/build.gradle", ""),
            ("b/build.gradle", ""),
            ("b/y/build.gradle", ""),
        ]);
        let mut rows: Vec<String> = (rows.iter())
            .map(|row| match row.strip_prefix("build.gradle") {
                Some(open) => format!("root{open}"),
                None => row.replace("/build.gradle", ""),
            })
            .collect();
        rows.sort();
        let is = rows.join(" ");
        if is != want {
            bad.push(format!("{root}\n  is   {is}\n  want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Only the configurations count that the condition leaves of the loop.
#[test]
fn a_condition_on_the_name_of_a_configuration_counts() {
    let is_forced = |rule: &str| {
        let root = format!(
            "apply plugin: 'java'\ndependencies {{ runtimeOnly 'g:c:1' }}\n['compileClasspath', 'runtimeClasspath'].each {{ c -> {rule} }}\n"
        );
        let out = run(&[("build.gradle", root.as_str())]);
        format!("{:?}", out.together).contains("force=2")
    };
    let force = "configurations[c].resolutionStrategy.force 'g:c:2'";
    assert!(is_forced(force));
    for (cond, want) in [
        ("if (c == 'compileClasspath')", false),
        ("if (c == 'runtimeClasspath')", true),
        ("if (c == 'runtimeClasspath') return\n", false),
        ("if (c == 'compileClasspath') return\n", true),
        ("if (c =~ 'r')", true),
    ] {
        assert_eq!(is_forced(&format!("{cond} {force}")), want, "{cond}");
        let kept = format!(
            "def k = configurations[c]\n k.resolutionStrategy.force 'g:z:1'\n {cond} k.resolutionStrategy.force 'g:c:2'"
        );
        assert_eq!(is_forced(&kept), want, "{cond}");
    }
}

/// Whether a loop over files takes a folder is known where its patterns are.
#[test]
fn a_pattern_that_is_not_read_leaves_the_folder_open() {
    let rows = |files: &str, does: &str, root: &str| {
        let settings = format!(
            "include 'mods:x', 'a'\ndef l = ['q/build.gradle']\nif (z) l << '*/build.gradle'\n{files}.each {{ f -> {does} }}\n"
        );
        let root = format!("{root} {{ dependencies {{ api 'g:c:1' }} }}\n");
        rows_of_c(&[
            ("settings.gradle", settings.as_str()),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("mods/x/build.gradle", ""),
        ])
    };
    let lib = "def n = \"lib-${f.parentFile.name}\"; include n; project(\":$n\").projectDir = f.parentFile";
    let (known, open) = (["mods/x/build.gradle"], ["mods/x/build.gradle?"]);
    for (files, want) in [
        ("fileTree(dir: 'mods', include: 'q/build.gradle')", known),
        ("fileTree(dir: 'mods', includes: ['q/build.gradle'])", known),
        ("fileTree(dir: 'mods', exclude: 'x')", known),
        ("fileTree(dir: 'mods', include: '*/build.gradle')", open),
        (
            "fileTree(dir: 'mods', includes: ['q/build.gradle', z])",
            open,
        ),
        (
            "fileTree(dir: 'mods', include: 'q/build.gradle', includes: l)",
            open,
        ),
        (
            "fileTree('mods').matching { include 'q/build.gradle', z }",
            open,
        ),
        (
            "fileTree('mods') { include 'q/build.gradle'; if (z) include 'x' }",
            open,
        ),
    ] {
        assert_eq!(
            rows(
                files,
                lib,
                "configure(subprojects.findAll { it.name == 'x' })"
            ),
            want,
            "{files}"
        );
    }
    let does = "project(':a').buildFileName = 'z.gradle'";
    for (files, want) in [
        ("fileTree('mods')", "a/build.gradle"),
        ("fileTree('mods').matching { include z }", "a/build.gradle?"),
    ] {
        assert_eq!(rows(files, does, "project(':a')"), [want], "{files}");
    }
}

/// A project that a variable of a loop holds is the one of that text, and a
/// condition on it counts. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_condition_on_a_project_in_a_variable_of_a_loop_counts() {
    let of = |rest: &str| format!("['a', 'b'].each {{ n -> def p = project(\":$n\")\n {rest} }}");
    let groovy = [
        ("if (p.name == 'a') return\n p.@D@", "b"),
        ("if (p.name in ['a']) return\n p.@D@", "b"),
        ("if (p.name.startsWith('a')) return\n p.@D@", "b"),
        ("if (p.name.endsWith('b')) return\n p.@D@", "a"),
        ("if (p.name.contains('b')) return\n p.@D@", "a"),
        ("if (p.path == ':a') return\n p.@D@", "b"),
        ("if (p.path in [':a']) return\n p.@D@", "b"),
        ("if (p.name == 'z' || p.name == 'a') return\n p.@D@", "b"),
        ("if (p.name != 'z' && p.name != 'a') p.@D@", "b"),
        ("if (p == project(':a')) return\n p.@D@", "b"),
        ("if (p != project(':a')) p.@D@", "b"),
        ("if (p.is(project(':a'))) return\n p.@D@", "a? b?"),
        ("if (p.name =~ /^a/) return\n p.@D@", "a? b?"),
        ("afterEvaluate { if (p.name == 'a') return\n p.@D@ }", "b"),
        ("configure(p) { if (p.name != 'a') { @D@ } }", "b"),
        ("configure(p) { if (name == 'a') return\n @D@ }", "b"),
        ("p.with { if (name == 'a') return\n p.@D@ }", "b"),
        ("p.with { if (name == 'a') return\n @D@ }", "b"),
        (
            "p.with { if (name == 'a' && n == 'b') return\n p.@D@ }",
            "a b",
        ),
        ("def q = p\n if (q.name == 'a') return\n p.@D@", "b"),
        ("while (p.name != 'a') { p.@D@\n break }", "b"),
        ("if (p.hasProperty('z')) return\n p.@D@", "a b"),
        ("if (p != null) p.@D@", "a b"),
        ("if (!p) return\n p.@D@", "a b"),
        // It is there, and what would come without it is not known.
        ("if (p == null) return\n p.@D@", "a b"),
        ("if (p != null) return\n p.@D@", "a? b?"),
        (
            "if (p != null) { p.@D@ } else { project(':c-bom').@D@ }",
            "a b c-bom?",
        ),
        ("def s = p != null\n if (!s) p.@D@", "a? b?"),
        ("def s = p != null\n if (!(s)) return\n p.@D@", "a b"),
        ("if (p != null && p.name == 'a') return\n p.@D@", "b"),
        ("if (p == null || p.name == 'a') return\n p.@D@", "b"),
        ("if (p != null && z || p.name == 'a') return\n p.@D@", "b?"),
        (
            "if (p.name.length() > 1) return\n project(':c-bom').@D@",
            "c-bom?",
        ),
        ("if (p.name == n) project(':c-bom').@D@", "c-bom?"),
        ("if (p.name == 'z') project(':c-bom').@D@", ""),
        ("if (p.name == 'a') project(':c-bom').@D@", "c-bom"),
    ];
    let groovy: Vec<_> = groovy.iter().map(|(c, want)| (of(c), *want)).collect();
    let groovy: Vec<_> = groovy.iter().map(|(c, want)| (c.as_str(), *want)).collect();
    check(false, &groovy);
    check(
        false,
        &[
            (
                "['a', 'c-bom'].each { n -> def p = project(\":$n\")\n if (p.name.endsWith('m')) return\n p.@D@ }",
                "a",
            ),
            // The body of a `do` is run first.
            (
                "subprojects { p -> do { p.@D@ } while (p.name == 'a') }",
                "a b c-bom",
            ),
            (
                "subprojects { p -> do { z() } while (p.name == 'a')\n p.@D@ }",
                "a b c-bom",
            ),
            // One that may not be there.
            ("def p = findProject(':zz')\nif (p) p.@D@", "root?"),
            ("def p = findProject(':zz')\nif (!p) return\np.@D@", "root?"),
        ],
    );
    check(
        true,
        &[
            (
                "listOf(\"a\", \"b\").forEach { n -> val p = project(\":$n\")\n if (p.name == \"a\") return@forEach\n p.@D@ }",
                "b",
            ),
            (
                "for (n in listOf(\"a\", \"b\")) { val p = project(\":$n\")\n if (p == project(\":a\")) continue\n p.@D@ }",
                "b",
            ),
            // Its names are those of the script: `apply` is for plugins.
            (
                "listOf(\"a\", \"b\").forEach { n -> project(\":$n\").apply { if (name == \"a\") return@apply\n @D@ } }",
                "root?",
            ),
            (
                "listOf(\"a\", \"b\").forEach { n -> val p = project(\":$n\")\n p.run { if (Regex(\"a.*\").matches(name)) return@run\n p.@D@ } }",
                "a? b?",
            ),
            (
                "listOf(\"a\", \"b\").filter { it == \"b\" && it.contains(\"a\") }.forEach { n -> @D@ }",
                "",
            ),
            (
                "listOf(\"a\", \"b\").forEach { n -> project(\":$n\").also { if (it.name != \"a\") it.@D@ } }",
                "b",
            ),
        ],
    );
}

/// What is put into a list of settings is found in it, once it has been asked
/// too, and an element that is not known may be any text.
#[test]
fn what_a_list_of_settings_has_is_known_after_it_is_changed() {
    for (does, root, want) in [
        (
            "def l = ['a', 'q']\nif (l.contains('a')) l << 'z'\nif (l.contains('z')) include 'c'",
            "subprojects",
            vec!["a/build.gradle", "b/build.gradle", "c/build.gradle"],
        ),
        (
            "def l = [z, 'p']\nif (!l.contains('q')) project(':b').projectDir = file('a')",
            "project(':b')",
            vec!["b/build.gradle?"],
        ),
    ] {
        let settings = format!("include 'a', 'b'\n{does}\n");
        let root = format!("{root} {{ dependencies {{ api 'g:c:1' }} }}\n");
        let rows = rows_of_c(&[
            ("settings.gradle", settings.as_str()),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("b/build.gradle", ""),
            ("c/build.gradle", ""),
        ]);
        assert_eq!(rows, want, "{does}");
    }
}
