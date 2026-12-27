//! Which projects a block for several of them is for, as Gradle 7.6, 8.14 and
//! 9.2 have it: by lists, conditions, and what leaves the block early. `?` is
//! for one that may have the dependency.

use super::rows_of_c;

/// The projects that a script of the root gives `g:c`; `@D@` is the block with
/// the dependency.
pub(super) fn gives(kotlin: bool, root: &str) -> String {
    let (ext, call) = match kotlin {
        true => (".kts", "\"implementation\"(\"g:c:1.4\")"),
        false => ("", "implementation 'g:c:1.4'"),
    };
    let root = root.replace("@D@", &format!("dependencies {{ {call} }}"));
    let name = |dir: &str| format!("{dir}build.gradle{ext}");
    let settings = format!("settings.gradle{ext}");
    let own = ["a/", "b/", "c-bom/"].map(name);
    let mut files = vec![
        (settings.as_str(), "include(\"a\", \"b\", \"c-bom\")\n"),
        (own[0].as_str(), ""),
        (own[1].as_str(), ""),
        (own[2].as_str(), ""),
    ];
    let script = name("");
    files.push((&script, &root));
    let mut rows = rows_of_c(&files);
    for row in &mut rows {
        let maybe = if row.ends_with('?') { "?" } else { "" };
        let dir = row.split_once('/').map_or("root", |(dir, _)| dir);
        *row = format!("{dir}{maybe}");
    }
    rows.sort();
    rows.join(" ")
}

pub(super) fn check(kotlin: bool, cases: &[(&str, &str)]) {
    let mut bad = Vec::new();
    for (root, want) in cases {
        let is = gives(kotlin, root);
        if is != *want {
            bad.push(format!("{root}\n  is   {is}\n  want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The same in `subprojects { }`.
pub(super) fn check_each(kotlin: bool, cases: &[(&str, &str)]) {
    let all: Vec<String> = (cases.iter())
        .map(|(block, _)| format!("subprojects {{ {block} }}"))
        .collect();
    let all: Vec<(&str, &str)> = (all.iter().zip(cases))
        .map(|(root, (_, want))| (root.as_str(), *want))
        .collect();
    check(kotlin, &all);
}

/// Lists of projects and of their paths, in variables too.
#[test]
fn lists_of_projects_are_followed() {
    check(
        false,
        &[
            (
                "ext.core = subprojects.findAll { it.name != 'c-bom' }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "ext { core = subprojects.findAll { p -> !p.name.endsWith('-bom') } }\nconfigure(project.core) { @D@ }",
                "a b",
            ),
            (
                "def core = subprojects.findAll { it.name != 'c-bom' }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "def core = subprojects.findAll { it.name != 'c-bom' }\ncore.each { it.dependencies { implementation 'g:c:1.4' } }",
                "a b",
            ),
            (
                "ext.core = subprojects.findAll { it.name != 'c-bom' }\next.core = subprojects.findAll { it.name == 'c-bom' }\nconfigure(core) { @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "ext.core = subprojects.findAll { it.file('src').exists() }\nconfigure(core) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def core = x()\nconfigure(core) { @D@ }\ndef x() { [project(':a')] }",
                "a? b? c-bom? root?",
            ),
            ("[':a'].each { project(it) { @D@ } }", "a"),
            ("[':a', ':b'].each { p -> project(p) { @D@ } }", "a b"),
            ("['a', 'b'].each { n -> project(\":$n\") { @D@ } }", "a b"),
            ("['a', 'b'].each { n -> project(':' + n) { @D@ } }", "a b"),
            ("def all = [':a']\nall.each { project(it) { @D@ } }", "a"),
            (
                "ext.all = ['a']\nall.each { project(\":$it\") { @D@ } }",
                "a",
            ),
            (
                "def all = [':a']\nall << ':b'\nall.each { project(it) { @D@ } }",
                "a? b? c-bom? root?",
            ),
            ("for (n in [':a', ':b']) { project(n) { @D@ } }", "a b"),
            (
                "[':a'].collect { project(it) }.each { it.dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom? root?",
            ),
            ("configure([project(':a'), project(':b')]) { @D@ }", "a b"),
            ("configure([project(':a')] + project(':b')) { @D@ }", "a b"),
            ("configure(subprojects - project(':c-bom')) { @D@ }", "a b"),
            ("configure(allprojects - rootProject) { @D@ }", "a b c-bom"),
            (
                "configure(subprojects - [project(':a'), project(':b')]) { @D@ }",
                "c-bom",
            ),
            (
                "def bom = project(':c-bom')\nconfigure(subprojects - bom) { @D@ }",
                "a b",
            ),
            (
                "def bom = project(':c-bom')\nconfigure(subprojects.findAll { it != bom }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def l = []\nl << project(':a')\nconfigure(l) { @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "ext.names = ['a', 'b']\nconfigure(subprojects.findAll { it.name in names }) { @D@ }",
                "a b",
            ),
            (
                "def names = ['a', 'b']\nconfigure(subprojects.findAll { names.contains(it.name) }) { @D@ }",
                "a b",
            ),
            (
                "configure(subprojects.findAll { it.childProjects.isEmpty() }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "configure(subprojects.grep { it.name == 'a' }) { @D@ }",
                "a",
            ),
            (
                "ext.deps = { @D@ }\nconfigure(subprojects.findAll { it.name == 'a' }, deps)",
                "a? b? c-bom? root?",
            ),
            (
                "ext.f = { p -> p.dependencies { implementation 'g:c:1.4' } }\nf(project(':a'))",
                "a? b? c-bom? root?",
            ),
            (
                "def f(p) { if (p.name == 'a') return\n p.dependencies { implementation 'g:c:1.4' } }\nsubprojects { f(it) }",
                "a? b? c-bom? root?",
            ),
            (
                "if (findProject(':a') != null) { project(':a') { @D@ } }",
                "a",
            ),
            (
                "if (findProject(':no') != null) { project(':no') { @D@ } }",
                "root?",
            ),
            (
                "subprojects.each { if (it.plugins.hasPlugin('war')) { it.dependencies { implementation 'g:c:1.4' } } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.plugins.hasPlugin('war')) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') { p.dependencies { implementation 'g:c:1.4' } } }",
                "a",
            ),
            (
                "subprojects { p -> p.dependencies { if (p.name != 'a') { implementation 'g:c:1.4' } } }",
                "b c-bom",
            ),
            (
                "subprojects { p -> [1].each { if (p.name == 'a') return }\n @D@ }",
                "a b c-bom",
            ),
            (
                "subprojects { p -> [1].each { if (p.name == 'a') return\n p.dependencies { implementation 'g:c:1.4' } } }",
                "b c-bom",
            ),
            (
                "allprojects { if (it == rootProject) return\n @D@ }",
                "a b c-bom",
            ),
            (
                "allprojects { if (it != rootProject) { @D@ } }",
                "a b c-bom",
            ),
            ("allprojects { p -> if (p == project(':a')) @D@ }", "a"),
            (
                "allprojects { if (parent == null) return\n @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "for (p in subprojects) { if (p.name == 'a') continue\n p.dependencies { implementation 'g:c:1.4' } }",
                "b c-bom",
            ),
            (
                "for (p in subprojects) { if (p.name == 'b') break\n p.dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom?",
            ),
            (
                "configure(subprojects) { if (name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "configure([project(':a'), project(':b')]) { if (name == 'a') { return }\n @D@ }",
                "b",
            ),
            (
                "subprojects { p -> subprojects { q -> }\n if (p.name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "subprojects { p -> project(':a') { if (p.name == 'b') { @D@ } } }",
                "a",
            ),
            (
                "subprojects { if (name == 'a') return }\nsubprojects { @D@ }",
                "a b c-bom",
            ),
            (
                "subprojects { p -> if (p.name == 'x0') { } else if (p.name == 'x1') { } else if (p.name == 'x2') { } else if (p.name == 'x3') { } else if (p.name == 'x4') { } else if (p.name == 'x5') { } else if (p.name == 'x6') { } else if (p.name == 'x7') { } else if (p.name == 'x8') { } else if (p.name == 'x9') { } else if (p.name == 'x10') { } else if (p.name == 'x11') { } else if (p.name == 'x12') { } else if (p.name == 'x13') { } else if (p.name == 'x14') { } else if (p.name == 'x15') { } else if (p.name == 'x16') { } else if (p.name == 'x17') { } else if (p.name == 'x18') { } else if (p.name == 'x19') { } else if (p.name == 'x20') { } else if (p.name == 'x21') { } else if (p.name == 'x22') { } else if (p.name == 'x23') { } else if (p.name == 'x24') { } else if (p.name == 'x25') { } else if (p.name == 'x26') { } else if (p.name == 'x27') { } else if (p.name == 'x28') { } else if (p.name == 'x29') { } else if (p.name == 'x30') { } else if (p.name == 'x31') { } else if (p.name == 'x32') { } else if (p.name == 'x33') { } else if (p.name == 'x34') { } else if (p.name == 'x35') { } else if (p.name == 'x36') { } else if (p.name == 'x37') { } else if (p.name == 'x38') { } else if (p.name == 'x39') { } else { p.dependencies { implementation 'g:c:1.4' } } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') return\n if (it2(p)) return\n p.dependencies { implementation 'g:c:1.4' } }\ndef it2(p) { p.name == 'b' }",
                "b? c-bom?",
            ),
            (
                "subprojects.each { p -> switch (p.name) { case 'c-bom': if (p.name.size() > 3) break\n p.dependencies { implementation 'g:c:1.4' } } }",
                "c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') return\n if (name == 'b') return\n p.dependencies { implementation 'g:c:1.4' } }",
                "c-bom",
            ),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn lists_of_projects_are_followed_in_kotlin() {
    check(
        true,
        &[
            (
                "val core by extra(subprojects.filter { it.name != \"c-bom\" })\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "val core = subprojects.filter { it.name != \"c-bom\" }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "val core = subprojects.filterNot { it.name == \"c-bom\" }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "extra[\"core\"] = subprojects.filter { it.name != \"c-bom\" }\n@Suppress(\"UNCHECKED_CAST\")\nconfigure(extra[\"core\"] as Iterable<Project>) { @D@ }",
                "a b",
            ),
            (
                "listOf(\":a\", \":b\").forEach { project(it) { @D@ } }",
                "a b",
            ),
            (
                "listOf(\"a\").forEach { n -> project(\":$n\") { @D@ } }",
                "a",
            ),
            ("for (n in listOf(\":a\")) { project(n) { @D@ } }", "a"),
            (
                "val all = listOf(\":a\")\nall.forEach { project(it) { @D@ } }",
                "a",
            ),
            (
                "configure(subprojects - project(\":c-bom\")) { @D@ }",
                "a b",
            ),
            (
                "configure(listOf(project(\":a\"), project(\":b\"))) { @D@ }",
                "a b",
            ),
            (
                "configure(subprojects.filter { it.file(\"no\").exists() }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "fun Project.addC() { @D@ }\nproject(\":a\").addC()",
                "a? b? c-bom? root?",
            ),
            (
                "fun Project.addC() { if (name == \"a\") return\n @D@ }\nsubprojects { addC() }",
                "a? b? c-bom? root?",
            ),
            (
                "val names = setOf(\"a\")\nsubprojects { if (name !in names) { @D@ } }",
                "b c-bom",
            ),
            (
                "val names = setOf(\"a\")\nconfigure(subprojects.filter { it.name in names }) { @D@ }",
                "a",
            ),
            (
                "subprojects.forEach { p -> if (p.name == \"a\") return@forEach\n p.dependencies { \"implementation\"(\"g:c:1.4\") } }",
                "b c-bom",
            ),
            (
                "if (findProject(\":no\") != null) { project(\":no\") { @D@ } }",
                "root?",
            ),
        ],
    );
}

/// `if` and `else`, also in one another.
#[test]
fn a_condition_is_for_the_projects_that_meet_it() {
    check_each(
        false,
        &[
            ("if (it.name == 'a') { @D@ }", "a"),
            ("if (it.name == 'a') @D@", "a"),
            ("if (it.name == 'a') println 'x' else @D@", "b c-bom"),
            ("if (it.name == 'a') { } else { @D@ }", "b c-bom"),
            (
                "if (it.name == 'a') { } else if (it.name == 'b') { @D@ }",
                "b",
            ),
            (
                "if (it.name == 'a') { } else if (it.name == 'b') { } else { @D@ }",
                "c-bom",
            ),
            (
                "if (it.name == 'a') { } else { if (it.name == 'b') { @D@ } }",
                "b",
            ),
            (
                "if (it.name != 'a') { if (project.name == 'b') { @D@ } }",
                "b",
            ),
            ("if (it.name != 'a') { if (project.path == ':b') @D@ }", "b"),
            (
                "if (it.name != 'a') { if (it.plugins.hasPlugin('war')) { } else { @D@ } }",
                "b? c-bom?",
            ),
            ("if (it.plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            ("if (plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            (
                "if (project.plugins.hasPlugin('war')) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "if (pluginManager.hasPlugin('java')) { @D@ }",
                "a? b? c-bom?",
            ),
            ("if (!it.plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            (
                "dependencies { if (project.name == 'a') implementation 'g:c:1.4' }",
                "a",
            ),
            (
                "dependencies { if (project.name == 'a') implementation 'g:c:1.4' else implementation 'g:d:1.4' }",
                "a",
            ),
            ("def is = name == 'a'\n if (is) { @D@ }", "a"),
            (
                "def is = name == 'a'\n is = true\n if (is) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def is = plugins.hasPlugin('war')\n if (!is) { @D@ }",
                "a? b? c-bom?",
            ),
            ("if (it == project(':a')) { @D@ }", "a"),
            ("if (it != project(':a')) { @D@ }", "b c-bom"),
            ("if (it in [project(':a'), project(':b')]) { @D@ }", "a b"),
            ("if (it.name == 'a' || it.name == 'b') { @D@ }", "a b"),
            ("if (it.name == 'a' && it.path == ':b') { @D@ }", "root?"),
            ("if (!(it.name == 'a')) { @D@ }", "b c-bom"),
            ("if (it.name.contains('-')) { @D@ }", "c-bom"),
            (
                "if (it.name == 'a' || it.file('no').exists()) { @D@ }",
                "a b? c-bom?",
            ),
            (
                "if (it.name == 'a' && it.file('no').exists()) { @D@ }",
                "a?",
            ),
            (
                "if (JavaVersion.current().isJava8Compatible()) { @D@ }",
                "a b c-bom",
            ),
            (
                "if (name == 'x0') { } else if (name == 'x1') { } else if (name == 'x2') { } else if (name == 'x3') { } else if (name == 'x4') { } else if (name == 'x5') { } else if (name == 'x6') { } else if (name == 'x7') { } else if (name == 'x8') { } else if (name == 'x9') { } else if (name == 'x10') { } else if (name == 'x11') { } else if (name == 'x12') { } else if (name == 'x13') { } else if (name == 'x14') { } else if (name == 'x15') { } else if (name == 'x16') { } else if (name == 'x17') { } else if (name == 'x18') { } else if (name == 'x19') { } else if (name == 'x20') { } else if (name == 'x21') { } else if (name == 'x22') { } else if (name == 'x23') { } else if (name == 'x24') { } else if (name == 'x25') { } else if (name == 'x26') { } else if (name == 'x27') { } else if (name == 'x28') { } else if (name == 'x29') { } else if (name == 'x30') { } else if (name == 'x31') { } else if (name == 'x32') { } else if (name == 'x33') { } else if (name == 'x34') { } else if (name == 'x35') { } else if (name == 'x36') { } else if (name == 'x37') { } else if (name == 'x38') { } else if (name == 'x39') { } else { @D@ }",
                "a? b? c-bom?",
            ),
            ("\n @D@", "a b c-bom"),
        ],
    );
}

/// `return`, `break` and `continue`, and `switch`.
#[test]
fn what_leaves_the_block_leaves_out_the_rest() {
    check_each(
        false,
        &[
            ("if (it.name == 'c-bom') return\n @D@", "a b"),
            ("if (it.name == 'c-bom') { return }\n @D@", "a b"),
            (
                "if (it.name != 'c-bom') { return } else { println 'x' }\n @D@",
                "c-bom",
            ),
            ("if (it.name == 'c-bom') { } else { return }\n @D@", "c-bom"),
            (
                "if (it.name.startsWith('c')) return\n @D@\n if (it.name == 'a') return\n dependencies { implementation 'g:d:1.4' }",
                "a b",
            ),
            (
                "if (it.plugins.hasPlugin('war')) { return }\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (it.name in ['a', 'b']) { if (it.name == 'a') return\n }\n @D@",
                "b c-bom",
            ),
            (
                "if (it.name == 'a') { if (true) { return } }\n @D@",
                "a? b c-bom",
            ),
            (
                "if (it.name == 'a') { [1].each { return } }\n @D@",
                "a b c-bom",
            ),
            ("[1].each { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("if (System.getenv('NO_X')) return\n @D@", "a b c-bom"),
            ("return\n @D@", "a? b? c-bom?"),
            ("@D@\n return", "a b c-bom"),
            (
                "afterEvaluate { if (it.name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "afterEvaluate { if (project.name == 'a') { return } }\n @D@",
                "a b c-bom",
            ),
            (
                "switch (name) { case 'a': @D@; break\n case 'b': break\n default: break }",
                "a",
            ),
            (
                "switch (it.name) { case 'a': println 'x'\n case 'b': @D@; break\n default: println 'y' }",
                "a b",
            ),
            ("switch (it.name) { case ['a', 'b']: @D@; break }", "a b"),
            (
                "switch (it.name) { case 'a': break\n default: @D@ }",
                "b c-bom",
            ),
            (
                "switch (it.name) { case 'a': if (file('no').exists()) break\n case 'b': @D@ }",
                "a? b",
            ),
            (
                "switch (it.name) { case 'a': return\n case 'b': if (it.path == ':b') break\n }\n @D@",
                "a? b c-bom",
            ),
            (
                "switch (it.name) { case 'a': case 'b': return }\n @D@",
                "a? b? c-bom",
            ),
            ("switch (it.name) { case ~/a.*/: @D@ }", "a? b? c-bom?"),
            ("switch (true) { case it.name == 'a': @D@ }", "a? b? c-bom?"),
            (
                "switch (project.group) { case 'x': @D@; break\n default: println 'x' }",
                "a? b? c-bom?",
            ),
            ("def is = name == 'a'\n if (!is) return\n @D@", "a"),
            ("if (it == rootProject) return\n @D@", "a b c-bom"),
            ("if (it.hasProperty('nope')) return\n @D@", "a b c-bom"),
            (
                "while (true) { if (it.name == 'a') break; @D@; break }",
                "a? b? c-bom?",
            ),
            (
                "for (x in [1]) { if (name == 'a') continue\n dependencies { implementation 'g:c:1.4' } }",
                "b c-bom",
            ),
            (
                "for (x in [1]) { if (name == 'a') break\n dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom?",
            ),
            (
                "try { if (name == 'a') return\n @D@ } finally { println 'x' }",
                "a? b c-bom",
            ),
            (
                "switch (it.name) { case 'a': if (name.size() > 3) break\n @D@ }",
                "a?",
            ),
            (
                "switch (it.name) { case 'a': if (path == ':b') break\n @D@ }",
                "a",
            ),
            ("if (name == 'a') return\n @D@", "b c-bom"),
            ("if (name =~ 'o') return\n @D@", "a? b? c-bom?"),
            ("if (name ==~ /t.*/) { return }\n @D@", "a? b? c-bom?"),
            ("if (!(name in ['a'])) return\n @D@", "a"),
            ("if (name.size() == 3) return\n @D@", "a? b? c-bom?"),
            ("if (project.path[1] == 't') return\n @D@", "a? b? c-bom?"),
            (
                "switch (name) { case ~/o.*/: return }\n @D@",
                "a? b? c-bom?",
            ),
            (
                "switch (name) { case { it == 'a' }: return; break }\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name == 'a') { } else return\n @D@", "a"),
            ("if (name <=> 'a') return\n @D@", "a? b? c-bom?"),
            ("if (name.equals('a')) return\n @D@", "b c-bom"),
            (
                "if (name.equalsIgnoreCase('ONE')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name.is('x')) return\n @D@", "a? b? c-bom?"),
            (
                "if (name.toUpperCase() == 'ONE') return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name - 'o' == 'ne') return\n @D@", "a? b? c-bom?"),
            ("if (\"$name\" == 'a') return\n @D@", "a? b? c-bom?"),
            (
                "if (project.name.hashCode() % 2) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (projectDir.name == 'a') return\n @D@", "a? b? c-bom?"),
            (
                "if (it.toString().contains('a')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (depth > 0 && name == 'b') return\n @D@", "a b? c-bom"),
            (
                "if (rootProject.childProjects.one == it) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (it.is(findProject(':a'))) return\n @D@", "a? b? c-bom?"),
            (
                "if (name == 'a' ? true : false) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if ([one: true][name]) return\n @D@", "a? b? c-bom?"),
            ("if (name.any { it == 'w' }) return\n @D@", "a? b? c-bom?"),
            ("if (name != 'a' && !(name == 'b')) return\n @D@", "a b"),
            (
                "if (name == 'a' ^ path == ':b') return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (group.toString().endsWith('a')) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "try { if (name == 'a') return } finally { }\n @D@",
                "a? b c-bom",
            ),
            (
                "for (x in [1]) { if (name == 'a') return }\n @D@",
                "a? b c-bom",
            ),
            ("[1].each { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("def nn = name; if (nn == 'a') return\n @D@", "b c-bom"),
            ("def nn = 'a'; if (name == nn) return\n @D@", "b c-bom"),
            (
                "def nn = name.take(1); if (nn == 'o') return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (!name.startsWith('o')) return\n @D@", "root?"),
            (
                "if (name.startsWith('o') == false) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name.startsWith('o', 1)) return\n @D@", "a? b? c-bom?"),
            ("if (name.indexOf('o') == 0) return\n @D@", "a? b? c-bom?"),
            (
                "if (name.contains('o') && name.length() > 3) return\n @D@",
                "a b c-bom?",
            ),
            (
                "while (true) { if (name == 'a') return; break }\n @D@",
                "a? b c-bom",
            ),
            ("with { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("if (project == project(':a')) return\n @D@", "b c-bom"),
            (
                "if (project != findProject(':a')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (parent != rootProject) return\n @D@", "a? b? c-bom?"),
            ("if (buildFile.exists()) return\n @D@", "a? b? c-bom?"),
            ("if (childProjects) return\n @D@", "a? b? c-bom?"),
            (
                "if (childProjects.size() == 0) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.tokenize('n').size() > 1) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name.size() > 3) break\n @D@ }",
                "c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name.size() > 3) { break }\n @D@ }",
                "c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': case 'a': if (name.size() > 3) break\n @D@; break\n default: dependencies { implementation 'g:d:1.4' } }",
                "a? c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name == 'c-bom') break\n @D@ }",
                "root?",
            ),
            (
                "switch (it.name) { case 'a': if (name == 'x') return\n @D@; break\n case 'c-bom': if (it.path == ':c-bom') break\n @D@ }",
                "a root?",
            ),
            (
                "switch (it.name) { case 'b': if (name.size() < 3) break\n case 'c-bom': @D@ }",
                "b? c-bom",
            ),
            (
                "if (name == 'x') return\n switch (it.name) { case 'c-bom': if (name.size() > 3) break\n @D@ }",
                "c-bom?",
            ),
            (
                "if (name == 'a') return\n if (name == 'b') return\n @D@",
                "c-bom",
            ),
            (
                "if (name == 'a') return\n if (plugins.hasPlugin('war')) return\n if (name == 'b') return\n @D@",
                "c-bom?",
            ),
        ],
    );
}

/// The same in Kotlin, with `when`.
#[test]
fn conditions_and_when_are_read_in_kotlin() {
    check_each(
        true,
        &[
            (
                "listOf(1).forEach { if (name == \"a\") return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            (
                "listOf(1).forEach { if (name == \"a\") return@forEach }\n @D@",
                "a b c-bom",
            ),
            ("if (name == \"c-bom\") return@subprojects\n @D@", "a b"),
            ("if (name == \"a\") { @D@ }", "a"),
            ("if (name == \"a\") { } else @D@", "b c-bom"),
            ("if (name != \"a\") { if (path == \":b\") { @D@ } }", "b"),
            (
                "if (name == \"a\") { } else { if (name == \"b\") { @D@ } }",
                "b",
            ),
            ("if (plugins.hasPlugin(\"war\")) { @D@ }", "a? b? c-bom?"),
            (
                "if (project.plugins.hasPlugin(\"war\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("when (name) { \"a\" -> { @D@ }\n else -> { } }", "a"),
            ("when (name) { \"a\", \"b\" -> { @D@ } }", "a b"),
            (
                "when (name) { \"a\" -> { }\n \"b\" -> @D@\n else -> println(\"x\") }",
                "b",
            ),
            ("when (name) { in listOf(\"a\", \"b\") -> { @D@ } }", "a b"),
            (
                "when (name) { !in listOf(\"a\", \"b\") -> { @D@ } }",
                "c-bom",
            ),
            (
                "when { name == \"a\" -> { }\n name.startsWith(\"c\") -> { }\n else -> @D@ }",
                "b",
            ),
            (
                "when { name == \"a\" -> return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            (
                "when (name) { \"a\" -> return@subprojects\n else -> { } }\n @D@",
                "a? b c-bom",
            ),
            (
                "when { file(\"no\").exists() -> { @D@ }\n else -> { } }",
                "a? b? c-bom?",
            ),
            (
                "when { file(\"no\").exists() -> { }\n else -> { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "when (val n = name) { \"a\" -> { @D@ }\n else -> println(n) }",
                "a? b? c-bom?",
            ),
            (
                "val isBom = name.endsWith(\"-bom\")\n if (!isBom) { @D@ }",
                "a b",
            ),
            (
                "val isBom by lazy { name.endsWith(\"-bom\") }\n if (!isBom) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "val n = name.takeIf { it == \"a\" } ?: return@subprojects\n println(n)\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (this == rootProject) return@subprojects\n @D@",
                "a b c-bom",
            ),
            (
                "afterEvaluate { if (name == \"a\") return@afterEvaluate\n @D@ }",
                "b c-bom",
            ),
            (
                "name.let { if (it == \"a\") return@subprojects }\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name == \"a\") return@subprojects\n @D@", "b c-bom"),
            (
                "if (name.matches(Regex(\"o.*\"))) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name !in listOf(\"a\")) return@subprojects\n @D@", "a"),
            (
                "if (name in setOf(\"a\", \"b\")) return@subprojects\n @D@",
                "c-bom",
            ),
            (
                "if (name.length == 3) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (path[1] == 't') return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "when (name) { \"a\" -> return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            (
                "when { name == \"a\" -> return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            (
                "when { name.startsWith(\"o\") -> return@subprojects; else -> { } }\n @D@",
                "a b c-bom",
            ),
            ("if (name == \"a\") { } else return@subprojects\n @D@", "a"),
            (
                "if (name.equals(\"ONE\", ignoreCase = true)) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.startsWith(\"O\", true)) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.uppercase() == \"ONE\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.removePrefix(\"o\") == \"ne\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (projectDir.name == \"a\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (this == rootProject.findProject(\":a\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name == \"a\" && path != \":b\") return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if ((name == \"a\") xor (path == \":b\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "val nn = name; if (nn == \"a\") return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "val nn = \"a\"; if (name == nn) return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if (name.any { it == 'w' }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (listOf(\"a\").any { it == name }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (listOf(\"a\").contains(name)) return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if (listOf(\"a\").none { it == name }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.let { it == \"a\" }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.startsWith(\"o\").not()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "run { if (name == \"a\") return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            ("run { if (name == \"a\") return@run }\n @D@", "a b c-bom"),
            (
                "listOf(1).forEach { if (name == \"a\") return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            (
                "for (x in 1..1) { if (name == \"a\") break }\n @D@",
                "a b c-bom",
            ),
            (
                "if (childProjects.isEmpty()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (parent != rootProject) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (buildFile.exists()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name > \"p\") return@subprojects\n @D@", "a? b? c-bom?"),
            (
                "if (name.compareTo(\"p\") > 0) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
        ],
    );
}

/// A script that no project of the settings can have is of none, and what the
/// root says for all of them is not known to be for it. By Gradle 7.6, 8.14
/// and 9.2.
#[test]
fn a_script_that_is_left_over_has_nothing_for_certain() {
    let root = "subprojects { dependencies { api 'g:c:1' } }\n";
    let of = |settings: &str, more: &[&str]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", root)];
        files.extend(more.iter().map(|path| (*path, "")));
        rows_of_c(&files)
    };
    let two = ["a/build.gradle", "old/build.gradle"];
    assert_eq!(
        of("include 'a'\n", &two),
        ["a/build.gradle", "old/build.gradle?"]
    );
    // It was the one of a project that is somewhere else.
    let moved = "include 'a', 'old'\nproject(':old').projectDir = file('new')\n";
    assert_eq!(
        of(
            moved,
            &["a/build.gradle", "old/build.gradle", "new/build.gradle"]
        ),
        ["a/build.gradle", "new/build.gradle", "old/build.gradle?"]
    );
    // One of these can be it, and settings without projects say nothing.
    assert_eq!(of("include 'a', x\n", &two), two);
    assert_eq!(of("\n", &two), two);
    // The project has another script, which is there.
    let named = "include 'a'\nproject(':a').buildFileName = 'a.gradle'\n";
    assert_eq!(of(named, &["a/a.gradle", "a/build.gradle"]), ["a/a.gradle"]);
}

/// A project that may not be there takes nothing for certain.
#[test]
fn what_is_for_a_project_that_may_be_missing_is_open() {
    let of = |settings: &str, root: &str, more: &[&str]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", root)];
        files.extend(more.iter().map(|path| (*path, "")));
        rows_of_c(&files)
    };
    let dep = "dependencies { api 'g:c:1' }";
    let all = format!("subprojects {{ {dep} }}\n");
    let one = |name: &str| format!("project(':{name}') {{ {dep} }}\n");
    let guarded = |name: &str| format!("if (findProject(':{name}') != null) {{ {} }}\n", one(name));
    let a = ["a/build.gradle"];
    // `b` has no script, so its rows stand at the root.
    let both = ["a/build.gradle", "build.gradle"];
    assert_eq!(of("include 'a', 'b'\n", &all, &a), both);
    let perhaps = "include 'a'\nif (x) { include 'b' }\n";
    assert_eq!(of(perhaps, &all, &a), ["a/build.gradle", "build.gradle?"]);
    // What is said of it alone is as it is where it is there.
    assert_eq!(of(perhaps, &one("b"), &a), ["build.gradle"]);
    assert_eq!(of(perhaps, &guarded("b"), &a), ["build.gradle?"]);
    assert_eq!(of("include 'a'\n", &guarded("a"), &a), a);
    // It had this path once.
    let renamed = "include 'a', 'b'\nproject(':b').name = 'z'\n";
    assert_eq!(of(renamed, &guarded("b"), &a), ["build.gradle?"]);
    assert_eq!(of(renamed, &one("z"), &a), ["build.gradle"]);
    // Two projects have one folder, and one script.
    let shared = "include 'a', 'b'\nproject(':b').projectDir = file('a')\n";
    assert_eq!(
        of(shared, &one("b"), &a),
        ["a/build.gradle?", "build.gradle?"]
    );
    // One whose name is not known has its script all the same.
    let unnamed = "include 'a:b'\nproject(':a').children.each { it.name = 'k-b' }\nrootProject.children.find { it.name =~ 'z' }?.name = 'q'\n";
    let rows = of(unnamed, &all, &["a/build.gradle", "a/b/build.gradle"]);
    assert!(!rows.contains(&"build.gradle".to_string()), "{rows:?}");
    // The folder is one of two, or any.
    let two = ["w/build.gradle", "v/build.gradle", "a/build.gradle"];
    let either = "include 'a', 'b'\nproject(':b').projectDir = file(x ? 'w' : 'v')\n";
    assert_eq!(
        of(either, &one("b"), &two),
        ["build.gradle?", "v/build.gradle?", "w/build.gradle?"]
    );
    let any = "include 'a', 'b'\nproject(':b').projectDir = file(x)\n";
    let got = of(any, &one("b"), &two);
    let want = ["v/build.gradle?", "w/build.gradle?"];
    assert!(want.iter().all(|w| got.iter().any(|g| g == w)), "{got:?}");
}

/// Scripts with a name that is computed are read where they can be known, and
/// else it is said that they are not.
#[test]
fn a_script_whose_name_is_not_read_is_told() {
    let of = |settings: &str, script: &str| {
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", ""),
            (script, "dependencies { api 'g:c:1' }\n"),
        ];
        let told = super::run(&files)
            .diagnostics
            .iter()
            .any(|d| d.message.contains("the name of the script of"));
        (rows_of_c(&files), told)
    };
    let none: Vec<String> = Vec::new();
    let recursive = "include 'a:b'\ndef all(p) { p.buildFileName = p.name + '.gradle'; p.children.each { all(it) } }\nrootProject.children.each { all(it) }\n";
    let row = vec!["a/b/b.gradle".to_string()];
    assert_eq!(of(recursive, "a/b/b.gradle"), (row, false));
    let computed = "include 'a'\nproject(':a').buildFileName = x + '.gradle'\n";
    assert_eq!(of(computed, "a/y.gradle"), (none.clone(), true));
    let unnamed =
        "include x\nrootProject.children.each { it.buildFileName = \"${it.name}.gradle\" }\n";
    assert_eq!(of(unnamed, "a/y.gradle"), (none.clone(), true));
    // In a folder that is not known the name of the script is enough.
    let anywhere = "include 'a'\nproject(':a').projectDir = file(x)\nproject(':a').buildFileName = 'y.gradle'\n";
    assert_eq!(of(anywhere, "v/y.gradle").0, ["v/y.gradle"]);
    let of_some = "include 'a'\nrootProject.children.findAll { it.name =~ 'a' }*.setBuildFileName('y.gradle')\n";
    assert!(of(of_some, "a/y.gradle").1);
    // There is no other script that could be it.
    assert!(!of(computed, "z/build.gradle").1);
}

/// The same in the script of a project, which has only that to go by. By Gradle
/// 7.6, 8.14 and 9.2.
#[test]
fn a_condition_in_the_script_of_a_project_is_for_that_one() {
    for (script, want) in [
        ("if (name == 'a') return\n@D@", "b"),
        ("if (project.name != 'a') { return }\n@D@", "a"),
        ("if (name == 'a') { @D@ }", "a"),
        ("if (name == 'a') println 'x' else @D@", "b"),
        ("if (plugins.hasPlugin('war')) return\n@D@", "a b"),
        ("def is = name == 'a'\nif (is) return\n@D@", "b"),
        ("[1].each { if (name == 'a') return }\n@D@", "a b"),
        (
            "switch (name) { case 'a': @D@; break\n default: println 'x' }",
            "a",
        ),
    ] {
        let script = script.replace("@D@", "dependencies { api 'g:c:1' }");
        let files = [
            ("settings.gradle", "include 'a', 'b'\n"),
            ("a/build.gradle", script.as_str()),
            ("b/build.gradle", script.as_str()),
        ];
        let rows = rows_of_c(&files);
        let rows: Vec<&str> = rows.iter().map(|row| &row[..1]).collect();
        assert_eq!(rows.join(" "), want, "{script}");
    }
}

/// `p` of a loop is told apart from the project around it.
#[test]
fn what_a_name_for_each_project_goes_by_is_for_that_one() {
    check(
        true,
        &[
            (
                "subprojects.forEach { p -> val n = p.name.takeIf { it == \"a\" } ?: return@forEach\n println(n)\n p.dependencies { \"implementation\"(\"g:c:1.4\") } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects.forEach { p -> if (\"${p.name}-x\" == \"a-x\") { p.dependencies { \"implementation\"(\"g:c:1.4\") } } }",
                "a? b? c-bom?",
            ),
            (
                "val x = file(\"y\").name\nsubprojects { if (\"${x}-name\" == \"y-name\") { @D@ } }",
                "a b c-bom",
            ),
            (
                "val xs = listOf(project(\":a\"), project(\":b\"))\nsubprojects { if (this in xs) { @D@ } }",
                "a b",
            ),
        ],
    );
    check(
        false,
        &[
            (
                "ext.xs = [project(':a'), project(':b')]\nsubprojects { if (it in xs) { @D@ } }",
                "a b",
            ),
            (
                "def x = project(':a')\nsubprojects { if (it == x) { @D@ } }",
                "a",
            ),
            (
                "ext.xs = [project(':a'), project(':b')]\nsubprojects { if (it == xs) { @D@ } }",
                "a? b? c-bom?",
            ),
        ],
    );
}

/// What a script that is applied by path declares is no row, and that is said.
#[test]
fn a_script_that_is_applied_tells_of_its_dependencies() {
    let of = |applied: &str| {
        let files = [
            ("settings.gradle", "include 'a'\n"),
            ("a/build.gradle", "apply from: '../x.gradle'\n"),
            ("x.gradle", applied),
        ];
        let out = super::run(&files);
        let told = |d: &&crate::model::Diagnostic| d.message.contains("applied by path");
        out.diagnostics.iter().filter(told).count()
    };
    assert_eq!(of("dependencies { api 'g:c:1' }\n"), 1);
    assert_eq!(of("ext.x = 1\n"), 0);
}

/// Blocks, loops and functions in one another take no more time than their
/// length asks for.
#[test]
fn what_stands_in_one_another_is_read_in_time() {
    let many =
        |n: usize, open: &str, inner: &str| format!("{}{inner}{}", open.repeat(n), "}".repeat(n));
    let twice: String = (0..40)
        .map(|i| {
            format!(
                "def f{i}(x) {{ f{}(x + 'a'); f{}(x + 'b') }}\n",
                i + 1,
                i + 1
            )
        })
        .collect();
    let opens: String = (0..5000)
        .map(|i| format!("z{i}(settings)\nproject(':a').name = 'q{i}'\n"))
        .collect();
    let returns: String = (0..5000)
        .map(|i| format!("if (name == 'x{i}') return\n"))
        .collect();
    let dep = "dependencies { api 'g:c:1' }\n";
    let inner = "include y\nproject(':a').name = z\n";
    for (settings, root) in [
        (many(60, "x.each {\n", inner), String::new()),
        (
            many(60, "while (x) {\n", "a = b; b = c; c = a + 'x'\n"),
            String::new(),
        ),
        (format!("{twice}f0('a')\nf0(y)\n"), String::new()),
        (opens, String::new()),
        (
            String::new(),
            format!("subprojects {{ {returns} {dep} }}\n"),
        ),
        (
            String::new(),
            format!(
                "subprojects {{ {} }}\n",
                many(60, "if (name != 'x') { if (path == ':y') return\n", dep)
            ),
        ),
    ] {
        let settings = format!("include 'a', 'b'\n{settings}");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("b/build.gradle", ""),
        ];
        let modules = super::run(&files).modules.len();
        assert_eq!(modules, 3, "{}", &settings[..60.min(settings.len())]);
    }
}

/// A child that is not known is not the root project, and a script plugin that
/// changes projects can be used by any settings.
#[test]
fn what_is_not_known_of_one_project_leaves_the_others() {
    let of = |settings: &str, more: &[(&str, &str)]| {
        let root = "if (name == 'r') { dependencies { api 'g:c:1' } }\nproject(':b') { dependencies { api 'g:c:1' } }\n";
        let mut files = vec![
            ("settings.gradle", settings),
            ("build.gradle", root),
            ("a/build.gradle", ""),
            ("b/build.gradle", ""),
        ];
        files.extend_from_slice(more);
        rows_of_c(&files)
    };
    let known = ["b/build.gradle", "build.gradle"];
    let base = "rootProject.name = 'r'\ninclude 'a', 'b'\n";
    assert_eq!(of(base, &[]), known);
    let one = format!("{base}rootProject.children.find {{ it.name =~ 'a' }}.name = 'z'\n");
    let rows = of(&one, &[]);
    assert!(rows.contains(&"build.gradle".to_string()), "{rows:?}");
    assert!(rows.contains(&"b/build.gradle?".to_string()), "{rows:?}");
    // By its name it is known what the plugin does, and by another way not.
    let plugin = "logic/src/main/groovy/x.settings.gradle";
    let moves = "rootProject.children.each { it.name = 'q-' + it.name }\n";
    let rows = of(base, &[(plugin, moves)]);
    assert!(rows.contains(&"b/build.gradle?".to_string()), "{rows:?}");
    assert_eq!(of(base, &[(plugin, "println 'x'\n")]), known);
}

/// What leaves a block from within another one, or from within a loop over the
/// projects, is for no more and no less than what it leaves. By Gradle 7.6,
/// 8.14 and 9.2.
#[test]
fn what_leaves_one_case_says_nothing_of_the_next_one() {
    let dep = |p: &str, a: &str| format!("{p}dependencies {{ implementation 'g:{a}:1.4' }}\n");
    let (own, of_p) = (dep("", "c"), dep("p.", "c"));
    let war = "plugins.hasPlugin('war')";
    let cases = [
        (
            format!(
                "for (p in subprojects) {{ switch (p.name) {{ case 'a': if (p.{war}) {{ continue }}\n break\n default: {of_p} }} }}"
            ),
            "b c-bom",
        ),
        (
            format!(
                "subprojects {{ for (x in [1]) {{ switch (name) {{ case 'a': if ({war}) {{ return }}\n case 'b': {own} }} }} }}"
            ),
            "a? b",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case 'a': if ({war}) return\n {own} break\n case 'b': {own} }} }}"
            ),
            "a? b",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case 'a': if (name != 'b') {{ if (name.size() == 1) {{ break }}\n {own} }}\n break\n case 'b': {own} }} }}"
            ),
            "a? b",
        ),
        // The projects that come behind the one that ends the loop.
        (
            format!("for (p in subprojects) {{ {of_p} if (p.name == 'b') {{ break }} }}"),
            "a? b? c-bom?",
        ),
        (
            format!(
                "for (p in subprojects) {{ {of_p} for (x in [1]) {{ break }}\n switch (p.name) {{ case 'a': break }}\n [1].each {{ return }} }}"
            ),
            "a b c-bom",
        ),
        (
            format!(
                "def f() {{ for (p in subprojects) {{ {of_p} if (p.name == 'b') {{ return }} }} }}\nf()"
            ),
            "a? b? c-bom?",
        ),
        // The first case that has the name is the one that counts.
        (
            format!(
                "subprojects {{ switch (name) {{ case ['a', 'b']: break\n case 'b': {own} break\n case 'c-bom': {own} }} }}"
            ),
            "c-bom root?",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case ~/a.*/: break\n case 'a': {own} break\n case 'b': {own} }} }}"
            ),
            "a? b?",
        ),
    ];
    let cases: Vec<(&str, &str)> = cases
        .iter()
        .map(|(root, want)| (root.as_str(), *want))
        .collect();
    check(false, &cases);
}

/// A path that is included again after a call that is not read is that of a
/// project which is known from there on.
#[test]
fn a_path_that_is_included_again_is_known() {
    let of = |settings: &str| {
        rows_of_c(&[
            ("settings.gradle", settings),
            (
                "build.gradle",
                "configure(subprojects - findProject(':b')) { dependencies { api 'g:c:1' } }\n",
            ),
            (
                "inc.gradle",
                "include 'a', 'b'\nproject(':a').projectDir = file('here/a')\n",
            ),
            ("here/a/build.gradle", ""),
            ("b/build.gradle", ""),
        ])
    };
    let again = "x(settings)\napply from: 'inc.gradle'\n";
    assert_eq!(of(&again.repeat(2)), ["here/a/build.gradle"]);
    let open = ["b/build.gradle?", "here/a/build.gradle?"];
    assert_eq!(of("apply from: 'inc.gradle'\nx(settings)\n"), open);
}
