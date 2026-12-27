//! Conditions around the declarations of a Gradle script: which project has the
//! row, and which row is marked. What is wanted is what Gradle 8.14 says of the
//! same build; `x` is a variable of which nothing is known.

use super::blocks::{D, KD, build, groovy, kotlin, read, rows};
use super::*;

fn check(kotlin_script: bool, cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (root, want) in cases {
        let of = match kotlin_script {
            true => kotlin(&root.replace('D', KD)),
            false => groovy(&root.replace('D', D)),
        };
        if of != *want {
            wrong.push(format!("{root}: {of}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The rows of `text` in the script of `:b`.
fn of_b(text: &str) -> String {
    let mut files = build(false, "", "", "");
    files[4].1 = text.replace('D', D);
    rows(&read(&files))
}

#[test]
fn a_condition_on_a_project_gives_the_row_to_those_for_which_it_holds() {
    let cases = [
        ("subprojects { if (name == 'b') { D } }", "b"),
        ("subprojects { if (name != 'b') { D } }", "a a/c"),
        ("subprojects { if ('b' == name) { D } }", "b"),
        ("subprojects { if (project.name == 'b') { D } }", "b"),
        ("subprojects { if (it.name == 'b') { D } }", "b"),
        ("subprojects { p -> if (p.name == 'b') { p.D } }", "b"),
        ("subprojects { if (getName() == 'b') { D } }", "b"),
        ("subprojects { if (project.getPath() == ':b') { D } }", "b"),
        ("subprojects { if (path == ':a:c') { D } }", "a/c"),
        ("subprojects { if (name.equals('b')) { D } }", "b"),
        ("subprojects { if ('b'.equals(name)) { D } }", "b"),
        ("subprojects { if (name in ['a', 'b']) { D } }", "a b"),
        ("subprojects { if (!(name in ['a', 'b'])) { D } }", "a/c"),
        (
            "subprojects { if (['a', 'b'].contains(name)) { D } }",
            "a b",
        ),
        ("subprojects { if (path.startsWith(':a')) { D } }", "a a/c"),
        ("subprojects { if (path.startsWith('a')) { D } }", ""),
        ("subprojects { if (path.endsWith('c')) { D } }", "a/c"),
        ("subprojects { if (path.contains('a:')) { D } }", "a/c"),
        (
            "subprojects { if (name == 'a' || name == 'b') { D } }",
            "a b",
        ),
        (
            "subprojects { if (name != 'a' && name != 'b') { D } }",
            "a/c",
        ),
        (
            "subprojects { if (name == 'a' || name == 'c' && path == ':c') { D } }",
            "a",
        ),
        ("subprojects { if (!(name == 'a')) { D } }", "a/c b"),
        ("subprojects { if (!name.startsWith('a')) { D } }", "a/c b"),
        ("subprojects { if (((name == 'a'))) { D } }", "a"),
        (
            "subprojects { if (rootProject.name == 'r') { D } }",
            "a a/c b",
        ),
        ("allprojects { if (name == 'r') { D } }", "."),
        ("allprojects { if (project == rootProject) { D } }", "."),
        (
            "allprojects { if (project != rootProject) { D } }",
            "a a/c b",
        ),
        ("allprojects { if (it == project(':a')) { D } }", "a"),
        // The rest of an `if`.
        ("subprojects { if (name == 'b') { } else { D } }", "a a/c"),
        (
            "subprojects { if (name == 'b') { } else if (name == 'a') { D } else { } }",
            "a",
        ),
        (
            "subprojects { if (name == 'b') { } else if (name == 'a') { } else { D } }",
            "a/c",
        ),
        ("subprojects { if (name == 'b')\n D\n}", "b"),
        ("subprojects { if (name == 'b') D\n}", "b"),
        (
            "subprojects { if (name == 'b')\n println(1)\nelse\n D\n}",
            "a a/c",
        ),
        (
            "subprojects { if (name != 'b')\n if (name != 'a')\n println(1)\n else\n D\n}",
            "a",
        ),
        (
            "subprojects { if (name != 'b')\n if (name != 'a')\n println(1)\n else\n println(2)\n else\n D\n}",
            "b",
        ),
        ("subprojects { if (name == 'b') { }\n D\n}", "a a/c b"),
        // Another one in it.
        (
            "subprojects { if (name != 'b') { if (name != 'a') { D } } }",
            "a/c",
        ),
        (
            "subprojects { dependencies { if (name == 'b') { implementation 'g:v:1' } } }",
            "b",
        ),
        ("subprojects.each { p -> if (p.name == 'b') { p.D } }", "b"),
        ("subprojects.each { if (it.name == 'b') { it.D } }", "b"),
        (
            "subprojects.each { p -> if (name == 'r') { p.D } }",
            "a a/c b",
        ),
        ("for (p in subprojects) { if (p.name == 'b') { p.D } }", "b"),
        (
            "configure([project(':a'), project(':b')]) { if (name == 'b') { D } }",
            "b",
        ),
        (
            "subprojects { afterEvaluate { if (name == 'b') { D } } }",
            "b",
        ),
        ("project(':a') { if (name == 'a') { D } }", "a"),
        // That of the script itself.
        ("if (name == 'r') { D }", "."),
        ("if (path == ':') { D } else { }", "."),
        ("if (true) { D }", "."),
        ("if (name == 'x') { D }", ""),
        ("if (false) { D }", ""),
        ("subprojects { if (name == 'gone') { D } }", ".?"),
    ];
    check(false, &cases);
}

/// `A` in the first branch, and `D` in the other one, however the lines are.
#[test]
fn an_else_on_the_same_line_has_the_other_condition() {
    const A: &str = "dependencies { implementation 'g:a:1' }";
    let of = |text: &str| {
        let text = text.replace("A;", A).replace("D;", D);
        let out = read(&build(false, "", &format!("subprojects {{ {text} }}"), ""));
        let one = |name: &str| {
            let rows = out
                .dependencies
                .iter()
                .filter(|d| d.coordinate.name == name);
            let rows = rows.map(|d| (out.modules[d.module.0 as usize].path.clone(), d.use_unknown));
            let mut rows: Vec<String> = rows
                .map(|(at, open)| format!("{at}{}", if open { "?" } else { "" }))
                .collect();
            rows.sort();
            rows.join(" ")
        };
        assert!(!has_diag(
            &out,
            DiagCode::UnevaluatedExpression,
            "holds for no project"
        ));
        format!("{} | {}", one("g:a"), one("g:v"))
    };
    for (text, want) in [
        ("if (name == 'b') A; else D;", "b | a a/c"),
        ("if (name == 'b') A;; else D;", "b | a a/c"),
        ("if (name == 'b') A;\n else D;", "b | a a/c"),
        ("if (name == 'b')\n A;\nelse\n D;", "b | a a/c"),
        ("if (name == 'b') { A; } else D;", "b | a a/c"),
        ("if (name == 'b') A; else { D; }", "b | a a/c"),
        ("if (name == 'b') A; else if (name == 'a') D;", "b | a"),
        (
            "if (name == 'b') A; else if (name == 'a') println(1) else D;",
            "b | a/c",
        ),
        ("if (name != 'b') if (name == 'a') A; else D;", "a | a/c"),
        (
            "if (name != 'b') if (name == 'a') A; else println(1) else D;",
            "a | b",
        ),
        (
            "if (name == 'b') println(1 ? 2 : 3) else if (path == ':a') A; else D;",
            "a | a/c",
        ),
        ("if (x) A; else D;", "a/c? a? b? | a/c? a? b?"),
        // What follows is not one of the branches.
        ("if (name == 'b') A;\n D;", "b | a a/c b"),
    ] {
        assert_eq!(of(text), want, "{text}");
    }
    // The `else` of a value is its own.
    let kotlin_of = |text: &str| kotlin(&text.replace("D;", KD));
    for (text, want) in [
        (
            "subprojects { if (name == \"b\") println(if (x) 1 else 2) else D; }",
            "a a/c",
        ),
        (
            "subprojects { if (name == \"b\") y = if (x) 1 else 2 else D; }",
            "a a/c",
        ),
        (
            "subprojects { val y = if (x) 1 else 2; if (name == \"b\") D; else println(1) }",
            "b",
        ),
    ] {
        assert_eq!(kotlin_of(text), want, "{text}");
    }
}

/// A block for projects in one for others runs when the condition around it
/// holds for one of the projects that it is reached from.
#[test]
fn a_loop_in_a_loop_has_the_condition_of_the_outer_one() {
    check(
        false,
        &[
            ("if (project.name != 'a') subprojects { D }", "a a/c b"),
            ("if (project.name == 'a') subprojects { D }", ""),
            // From each of the others all are reached.
            (
                "subprojects { if (project.name != 'a') rootProject.subprojects { D } }",
                "a a/c b",
            ),
            (
                "subprojects { if (project.name == 'q') rootProject.subprojects { D } }",
                "",
            ),
            (
                "rootProject.subprojects { if (name != 'a') { rootProject.subprojects { D } } }",
                "a a/c b",
            ),
            (
                "subprojects.each { s -> if (s.name != 'a') { subprojects.each { t -> t.D } } }",
                "a a/c b",
            ),
            (
                "subprojects { if (name == 'b') { project(':a') { D } } }",
                "a",
            ),
            // Those below, and itself.
            (
                "allprojects { if (name != 'r') allprojects { D } }",
                "a a/c b",
            ),
            (
                "allprojects { if (name == 'a') allprojects { D } }",
                "a a/c",
            ),
            ("allprojects { if (name == 'a') subprojects { D } }", "a/c"),
            ("subprojects { if (name != 'a') subprojects { D } }", ""),
            // The inner one has conditions of its own.
            (
                "subprojects { if (name == 'b') { rootProject.subprojects { if (name == 'a') { D } } } }",
                "a",
            ),
            (
                "subprojects { if (x) { rootProject.subprojects { D } } }",
                "a/c? a? b?",
            ),
            (
                "subprojects { if (x || name == 'b') { rootProject.subprojects { D } } }",
                "a a/c b",
            ),
        ],
    );
}

#[test]
fn a_condition_of_a_kotlin_script_is_read_in_the_same_way() {
    let cases = [
        ("subprojects { if (name == \"b\") { D } }", "b"),
        ("subprojects { if (this.name == \"b\") { D } }", "b"),
        (
            "subprojects { if (name !in listOf(\"a\", \"b\")) { D } }",
            "a/c",
        ),
        (
            "subprojects { if (name in setOf(\"a\", \"b\")) { D } }",
            "a b",
        ),
        (
            "subprojects { if (this != rootProject && name != \"b\") { D } }",
            "a a/c",
        ),
        (
            "subprojects.forEach { p -> if (p.path == \":b\") { p.D } }",
            "b",
        ),
        (
            "subprojects { when (name) { \"a\" -> D\n \"b\", \"c\" -> { } } }",
            "a",
        ),
        (
            "subprojects { when (name) { \"a\", \"c\" -> { D } } }",
            "a a/c",
        ),
        (
            "subprojects { when (name) { \"a\" -> { }\n else -> D } }",
            "a/c b",
        ),
        (
            "subprojects { when (name) { in listOf(\"a\", \"b\") -> { }\n else -> { D } } }",
            "a/c",
        ),
        ("subprojects { when { name == \"a\" -> D } }", "a"),
        (
            "subprojects { when { name == \"a\" -> { }\n path == \":b\" -> { }\n else -> D } }",
            "a/c",
        ),
        (
            "subprojects { when (name) { is String -> D } }",
            "a/c? a? b?",
        ),
        ("subprojects { when (x) { \"a\" -> D } }", "a/c? a? b?"),
        (
            "subprojects { if (name == \"b\") return@subprojects\n D }",
            "a a/c",
        ),
        // This `else` is not that of the `if`.
        (
            "subprojects { when { name == \"b\" -> if (x) println(1)\n else -> D } }",
            "a a/c",
        ),
        ("findProject(\"a\")?.let { D }", ".?"),
        (
            "fun f() { }\nf()\nsubprojects { fun f() { D } }",
            "a/c? a? b?",
        ),
        ("x?.let { D }", ".?"),
        ("(x as String?)?.also { D }", ".?"),
        ("x.let { D }", "."),
        ("findProject(\":a\")?.let { D }", "."),
        ("findProject(\":gone\")?.let { D }", ".?"),
        ("findProject(\":a\")?.parent?.let { D }", ".?"),
        ("findProject(x)?.let { D }", ".?"),
        ("if (x ?: true) { D }", ".?"),
    ];
    check(true, &cases);
}

#[test]
fn a_switch_is_read_with_what_falls_through() {
    let cases = [
        (
            "subprojects { switch (name) { case 'a': D; break; case 'b': break } }",
            "a",
        ),
        (
            "subprojects { switch (name) {\ncase 'a':\ncase 'b':\nD\nbreak\n} }",
            "a b",
        ),
        (
            "subprojects { switch (name) {\ncase 'a':\nprintln(1)\ncase 'b':\nD\n} }",
            "a b",
        ),
        (
            "subprojects { switch (name) {\ncase 'a':\nbreak\ndefault:\nD\n} }",
            "a/c b",
        ),
        (
            "subprojects { switch (path) {\ncase [':a', ':b']:\nD\n} }",
            "a b",
        ),
        (
            "subprojects { switch (name) {\ncase x:\nD\n} }",
            "a/c? a? b?",
        ),
        (
            "subprojects { switch (name) {\ncase ~/a/:\nD\n} }",
            "a/c? a? b?",
        ),
        // `default` in front of another one.
        (
            "subprojects { switch (name) {\ndefault:\nD\nbreak\ncase 'a':\nbreak\n} }",
            "a/c? b?",
        ),
        (
            "subprojects { switch (name) {\ncase 'a':\nif (x) break\ncase 'b':\nD\n} }",
            "a? b?",
        ),
    ];
    check(false, &cases);
}

#[test]
fn a_return_decides_on_what_is_behind_it() {
    let cases = [
        ("subprojects { if (name == 'b') return\n D }", "a a/c"),
        ("subprojects { if (name == 'b') { return }\n D }", "a a/c"),
        ("subprojects { D\n if (name == 'b') return\n }", "a a/c b"),
        (
            "subprojects { if (name != 'b') { if (name != 'a') { return } }\n D }",
            "a b",
        ),
        (
            "subprojects { p -> if (p.name == 'b') return\n p.D }",
            "a a/c",
        ),
        (
            "for (p in subprojects) { if (p.name == 'b') continue\n p.D }",
            "a a/c",
        ),
        (
            "for (p in subprojects) { if (p.name == 'b') break\n p.D }",
            "a/c? a? b?",
        ),
        ("subprojects { if (x) return\n D }", "a/c? a? b?"),
        (
            "subprojects { [1].each { if (it == 1) return }\n D }",
            "a a/c b",
        ),
        ("subprojects { return\n D }", ""),
        ("subprojects { for (i in x) { return }\n D }", "a/c? a? b?"),
        ("if (x) return\n D", ".?"),
        ("if (name == 'r') return\n D", ""),
        ("if (x) { throw new Exception() }\n D", "."),
        ("subprojects { if (name == 'b') { return }\n}\nD", "."),
    ];
    check(false, &cases);
}

/// Behind a condition that is not understood in full every project may have
/// the row, and none has it for sure.
#[test]
fn what_a_condition_that_is_not_read_decides_is_marked() {
    let cases = [
        ("if (x) { D }", ".?"),
        ("if (x) { } else { D }", ".?"),
        ("if (x)\n D", ".?"),
        ("while (x) { D }", ".?"),
        ("try { f() } catch (Exception e) { D }", ".?"),
        ("try { D } finally { }", "."),
        ("x?.with { D }", ".? a/c? a? b?"),
        ("x.y?.z.each { D }", ".?"),
        ("x.each { D }", "."),
        ("x.f(a?.b).each { D }", "."),
        // The block runs later, when `p` is the last one.
        (
            "for (p in subprojects) { p.afterEvaluate { p.D } }",
            "a/c? a? b?",
        ),
        ("if (name == 'r' && x) { D }", ".?"),
        ("if (name == 'x' && x) { D }", ""),
        ("if (name == 'r' || x) { D }", "."),
        ("if (name == \"$x\") { D }", ".?"),
        ("if (name =~ 'r') { D }", ".?"),
        ("if (name.length() > 1) { D }", ".?"),
        ("if (name.toUpperCase() == 'R') { D }", ".?"),
        ("if (x ? true : name == 'r') { D }", ".?"),
        ("if (x ? false : true || true) { D }", ".?"),
        ("if (!name == 'r') { D }", ".?"),
        ("if (it.name == 'r') { D }", ".?"),
        ("if (version == 'r') { D }", ".?"),
        ("if (plugins.hasPlugin('java')) { D }", ".?"),
        ("if (project.hasProperty('x')) { D }", ".?"),
        (
            "subprojects { if (parent.name == 'r') { D } }",
            "a/c? a? b?",
        ),
        // Another thing has the name.
        ("def name = 'x'\nif (name == 'x') { D }", ".?"),
        ("def f(String path) { }\nif (path == ':') { D }", ".?"),
        ("for (name in ['r', 'x']) { if (name == 'r') { D } }", ".?"),
        ("if (name == 'r' == x) { D }", ".?"),
        ("subprojects.each { name -> if (name == 'b') { D } }", ".?"),
        ("tasks.x { if (name == 'r') { D } }", ".?"),
        ("things.each { if (it.name == 'r') { D } }", ".?"),
        (
            "apply plugin: 'y.z'\nsubprojects { pluginManager.withPlugin('x') { if (name == 'b') { D } } }",
            "a/c? a? b?",
        ),
        // It is not said which of the two loops the name is of.
        (
            "subprojects.each { p -> subprojects.each { q -> if (p.name == 'b') { q.D } } }",
            "a/c? a? b?",
        ),
        (
            "subprojects { if (name == 'b') { project(':a') { D } } }",
            "a",
        ),
        (
            "project(\":$x\") { if (name == 'b') { D } }",
            ".? a/c? a? b?",
        ),
    ];
    check(false, &cases);
}

#[test]
fn a_condition_counts_in_the_script_of_a_project() {
    for (b, want) in [
        ("if (name == 'b') { D }", "b"),
        ("if (project.path == ':b') { D }", "b"),
        ("if (name == 'a') { D }", ""),
        ("if (x) { D }", "b?"),
        (
            "if (x) { dependencyManagement { imports { mavenBom 'g:v:1' } } }",
            "b?",
        ),
    ] {
        assert_eq!(of_b(b), want, "{b}");
    }
}

/// A project whose name or path need not be the one that is read.
#[test]
fn a_condition_on_a_name_that_is_not_known_is_not_read() {
    let of = |more: &str, root: &str| rows(&read(&build(false, more, &root.replace('D', D), "")));
    let by_name = "subprojects { if (name == 'b') { D } }";
    let by_path = "subprojects { if (path == ':b') { D } }";
    let renamed = "project(':a').name = 'b'";
    assert_eq!(of(renamed, by_name), "a b");
    assert_eq!(of(renamed, by_path), "a? b?");
    // The path that a script names it by has that name.
    let own = "if (project(':b').name == 'b') { D }";
    assert_eq!(of("project(':a:c').name = 'd'", own), ".");
    let any = "rootProject.children.each { it.name = x }";
    assert_eq!(of(any, by_name), "a/c? a? b?");
    assert_eq!(of(any, by_path), "a/c? a? b?");
    // The name of the root is that of the folder of the checkout.
    let mut files = build(false, "", &"if (name == 'r') { D }".replace('D', D), "");
    files[0].1 = "include 'a', 'b', 'a:c'\n".into();
    assert_eq!(rows(&read(&files)), ".?");
    files[1].1 = "if (rootProject.name == 'r') { D }".replace('D', D);
    assert_eq!(rows(&read(&files)), ".?");
    // One without a script has the row in the module of the script with the block.
    let mut files = build(
        false,
        "",
        &"subprojects { if (name == 'a') { D } }".replace('D', D),
        "",
    );
    files.retain(|(p, _)| !p.contains('/'));
    assert_eq!(rows(&read(&files)), ".");
}

/// The row says why, and what holds for no project is not dropped without a
/// word.
#[test]
fn a_condition_is_said_in_the_row_or_in_a_note() {
    let of = |root: &str| read(&build(false, "", &root.replace('D', D), ""));
    let notes = |out: &ParseOutput, what: &str| {
        let all = out.diagnostics.iter();
        all.filter(|d| d.message.contains(what)).count()
    };
    let out = of("if (x) { D }");
    let row = out.dependencies.iter().find(|d| d.coordinate.name == "g:v");
    assert!(row.is_some_and(|d| d.use_unknown && !d.constraint.as_ref().unwrap().parsed));
    assert_eq!(notes(&out, "needs evaluation: a condition decides it"), 1);
    let out = of("if (x) { dependencies { implementation project(':a') } }");
    assert_eq!(notes(&out, "needs evaluation: a condition decides it"), 1);
    let none = "is behind a condition that holds for no project here";
    for (root, want) in [
        ("subprojects { if (name == 'gone') { D } }", 1),
        ("subprojects { if (name == 'b') { D } }", 0),
        ("if (false) { D }", 1),
        ("if (x) { D }", 0),
    ] {
        assert_eq!(notes(&of(root), none), want, "{root}");
    }
}

/// No fact is served for a declaration that need not be there.
#[test]
fn a_build_fact_behind_a_condition_is_not_certain() {
    for (root, want) in [
        ("if (name == 'r') { D }", Some("1")),
        ("if (name == 'b') { D }", None),
        ("if (x) { D }", Some("1")),
        ("if (x) { }\nD", Some("1")),
        (
            "allprojects.each { if (it.path == ':') { it.D } }",
            Some("1"),
        ),
        ("allprojects.each { if (it.path != ':') { it.D } }", None),
    ] {
        let files = build(false, "", &root.replace('D', D), "");
        let files = files.iter().map(|(p, t)| (&p[..], t.clone())).collect();
        let of = crate::jvm::certain_tests::fact(&files, "build.gradle", "g:v");
        assert_eq!(of.as_deref(), want, "{root}");
    }
}

/// The rows of a convention script that is applied behind a condition.
#[test]
fn a_convention_script_behind_a_condition_is_one_of_its_projects() {
    let of = |root: &str, b: &str, more: &str| {
        let mut files = build(false, "", root, "");
        files[4].1 = b.into();
        let c = "buildSrc/src/main/groovy/c.gradle";
        files.push((c.into(), D.into()));
        files.push(("buildSrc/src/main/groovy/e.gradle".into(), more.into()));
        rows(&read(&files))
    };
    let c = "apply plugin: 'c'";
    for (root, b, more, want) in [
        ("", c.to_string(), "", "b"),
        ("", format!("if (x) {{ {c} }}"), "", "b?"),
        ("", format!("if (name == 'b') {{ {c} }}"), "", "b"),
        ("", format!("if (name == 'a') {{ {c} }}"), "", "b?"),
        ("", format!("if (x) {{ {c} }}\n{c}"), "", "b"),
        (
            "",
            "apply plugin: 'e'".into(),
            "if (x) { apply plugin: 'c' }",
            "b?",
        ),
        ("", "apply plugin: 'e'".into(), c, "b"),
        (
            "subprojects { if (name == 'b') { apply plugin: 'c' } }",
            String::new(),
            "",
            "b",
        ),
        (
            "subprojects { if (x) { apply plugin: 'c' } }",
            String::new(),
            "",
            "a/c? a? b?",
        ),
        (
            "configure(subprojects.findAll { q }) { apply plugin: 'c' }",
            String::new(),
            "",
            "a/c? a? b?",
        ),
        (
            "configure(subprojects.findAll { q }) { apply plugin: 'c' }\nsubprojects { apply plugin: 'c' }",
            String::new(),
            "",
            "a a/c b",
        ),
    ] {
        assert_eq!(of(root, &b, more), want, "{root} {b} {more}");
    }
}

/// Many conditions around one place, and long ones, are not read.
#[test]
fn a_condition_has_its_bounds() {
    let nest = |n: usize, c: &str| {
        let open = format!("if ({c}) {{ ").repeat(n);
        format!("{open}{D}{}", " }".repeat(n))
    };
    assert_eq!(groovy(&nest(40, "name == 'r'")), ".");
    assert_eq!(groovy(&nest(60, "name == 'r'")), ".?");
    let long = |n: usize| vec!["name == 'r'"; n].join(" || ");
    assert_eq!(groovy(&format!("if ({}) {{ {D} }}", long(20))), ".");
    assert_eq!(groovy(&format!("if ({}) {{ {D} }}", long(200))), ".?");
    // The work grows with the size of the script.
    let steps = |n: usize| {
        let chain = "if (name == 'a') { } else ".repeat(n);
        let text = format!("subprojects {{ {chain} {{ {D} }} }}");
        crate::work::steps_of(|| {
            groovy(&text);
        })
    };
    let (one, four) = (steps(200), steps(800));
    assert!(four < 6 * one, "{one} {four}");
}

/// A block that waits for a plugin runs for the projects that have it.
#[test]
fn a_block_that_waits_for_a_plugin_is_for_those_that_have_it() {
    let java = "project(':a') { apply plugin: 'java-library' }\n";
    let block = "subprojects { plugins.withId('java') { D } }";
    for (root, want) in [
        (block.to_string(), ""),
        (format!("{java}{block}"), "a"),
        (format!("{block}\n{java}"), "a"),
        (
            format!("{java}subprojects {{ p -> p.plugins.withId('java') {{ p.D }} }}"),
            "a",
        ),
        (
            format!("{java}subprojects {{ pluginManager.withPlugin('java') {{ D }} }}"),
            "a",
        ),
        (
            format!("{java}subprojects {{ plugins.withType(JavaPlugin) {{ D }} }}"),
            "a",
        ),
        (
            format!("{java}subprojects {{ project.plugins.withType(JavaBasePlugin) {{ D }} }}"),
            "a",
        ),
        (
            format!("{java}subprojects {{ plugins.withId('groovy') {{ D }} }}"),
            "",
        ),
        (format!("{java}plugins.withId('java') {{ D }}"), ""),
        (
            format!("{java}project(':a').plugins.withId('java') {{ D }}"),
            ".",
        ),
        // A script that is not read in full can have more plugins.
        (
            format!("{java}rootProject.plugins.withId('java') {{ D }}"),
            ".?",
        ),
        (
            format!("{java}subprojects.each {{ p -> p.plugins.withId('java') {{ p.D }} }}"),
            "a",
        ),
        // Only one of them has it for sure.
        (
            format!("{java}project(':b') {{ if (x) {{ apply plugin: 'java' }} }}\n{block}"),
            "a b?",
        ),
        (
            format!("{java}subprojects {{ if (name == 'b') {{ apply plugin: 'java' }} }}\n{block}"),
            "a b",
        ),
        (
            format!("configure(subprojects.findAll {{ q }}) {{ apply plugin: 'java' }}\n{block}"),
            "a/c? a? b?",
        ),
        // One that is not known can bring it.
        (
            format!("{java}project(':b') {{ apply plugin: 'y.z' }}\n{block}"),
            "a a/c? b?",
        ),
        (
            format!("{java}apply from: 'more.gradle'\n{block}"),
            "a a/c? b?",
        ),
        (
            format!("{java}subprojects {{ plugins.withId(\"$x\") {{ D }} }}"),
            "a/c? a? b?",
        ),
        (
            format!("{java}subprojects {{ plugins.withType(Some) {{ D }} }}"),
            "a/c? a? b?",
        ),
        (
            format!("{java}subprojects {{ plugins.withId('y.z') {{ D }} }}"),
            "",
        ),
        // Something else of that name.
        (
            "subprojects { tasks.withType(Test) { D } }".to_string(),
            "a a/c b",
        ),
    ] {
        assert_eq!(groovy(&root.replace('D', D)), want, "{root}");
    }
    for (root, want) in [
        ("subprojects { plugins.withType<JavaPlugin> { D } }", "a"),
        ("subprojects { plugins.withType<JavaPlugin>() { D } }", "a"),
        ("subprojects { plugins.withId(\"java\") { D } }", "a"),
    ] {
        let java = "project(\":a\") { apply(plugin = \"org.jetbrains.kotlin.jvm\") }\n";
        assert_eq!(
            kotlin(&format!("{java}{}", root.replace('D', KD))),
            want,
            "{root}"
        );
    }
}

/// The plugins of a project are also those of its own script and of the
/// convention scripts that it applies.
#[test]
fn a_plugin_of_a_script_counts_for_a_block_that_waits() {
    let of = |b: &str, c: &str, settings: &str| {
        let root = format!("subprojects {{ plugins.withId('java') {{ {D} }} }}");
        let mut files = build(false, settings, &root, "");
        files[4].1 = b.into();
        files.push(("buildSrc/src/main/groovy/c.gradle".into(), c.into()));
        rows(&read(&files))
    };
    assert_eq!(of("plugins { id 'java' }", "", ""), "b");
    assert_eq!(of("plugins { id 'application' }", "", ""), "b");
    assert_eq!(of("plugins { id 'maven-publish' }", "", ""), "");
    assert_eq!(of("plugins { id 'java' apply false }", "", ""), "");
    assert_eq!(of("if (x) { apply plugin: 'java' }", "", ""), "b?");
    assert_eq!(of("plugins { id 'c' }", "apply plugin: 'java'", ""), "b");
    assert_eq!(of("plugins { id 'c' }", "apply plugin: 'base'", ""), "");
    assert_eq!(
        of("if (x) { apply plugin: 'c' }", "apply plugin: 'java'", ""),
        "b?"
    );
    let all = "gradle.allprojects { apply plugin: 'java' }";
    assert_eq!(of("", "", all), "a/c? a? b?");
    let any = "gradle.beforeProject { p -> addTo(p) }";
    assert_eq!(of("", "", any), "a/c? a? b?");
}

/// A project that the script works out, or that a function is given.
#[test]
fn a_computed_project_does_not_leave_a_sure_row_with_the_root() {
    check(
        false,
        &[
            ("['a', 'b'].each { n -> project(':' + n) { D } }", "a? b?"),
            ("['a', 'b'].each { n -> project(':' + n).D }", "a? b?"),
            (
                "['a', 'b'].collect { project(\":$it\") }.each { it.D }",
                ".? a/c? a? b?",
            ),
            (
                "['a', 'b'].collect { n -> project(':' + n) }.each { p -> p.D }",
                ".? a/c? a? b?",
            ),
            (
                "for (p in ['a'].collect { findProject(it) }) { p.D }",
                ".? a/c? a? b?",
            ),
            ("def f(p) { p.D }\nf(project(':a'))", ".? a/c? a? b?"),
            (
                "def f(Project p) { p.D }\nf(project(':a'))",
                ".? a/c? a? b?",
            ),
            ("void f(p) { p.with { D } }", ".? a/c? a? b?"),
            ("def f(p) { p.each { q -> D } }", ".?"),
            // That there is one is noted.
            ("def f = { p -> p.D }\nf(project(':a'))", ".? a/c? a? b?"),
            ("def f = { it.D }\nsubprojects.each(f)", ".? a/c? a? b?"),
            ("ext.f = { D }", ".? a/c? a? b?"),
            ("def all = [project(':a')]\nall.each { it.D }", "a"),
            (
                "def all = ['a'].collect { project(it) }\nall.each { it.D }",
                ".? a/c? a? b?",
            ),
            // One without an argument is for the project of the script.
            ("def f() { D }\nf()", "."),
            ("def f() { D }", ".?"),
            ("def f() { D }\nif (x) { f() }", ".?"),
            ("def f() { D }\nif (x) return\nf()", ".?"),
            ("def f = { D }\nf()", ".?"),
            // The first argument is all of the path.
            ("project(':a', { D })", "a"),
            ("things.each { it.D }", "."),
        ],
    );
    check(
        true,
        &[
            (
                "listOf(\"a\").forEach { n -> project(\":\" + n) { D } }",
                "a?",
            ),
            (
                "listOf(\"a\").map { project(\":$it\") }.forEach { it.D }",
                ".? a/c? a? b?",
            ),
            (
                "fun f(p: Project) { p.D }\nf(project(\":a\"))",
                ".? a/c? a? b?",
            ),
            (
                "fun Project.f() { D }\nproject(\":a\").f()",
                ".? a/c? a? b?",
            ),
            (
                "fun Project.f(): Unit { D }\nproject(\":a\").f()",
                ".? a/c? a? b?",
            ),
            ("fun <T> f(p: T) { D }\nf(1)", ".? a/c? a? b?"),
            ("fun f() { D }\nf()", "."),
            ("fun f(): Unit { D }\nf()", "."),
        ],
    );
}

/// What need not be there has no verdict on what is published of it, where the
/// same row beside it has one.
#[test]
fn a_row_that_need_not_be_there_is_not_settled_for_the_artifact() {
    let of = |more: &str| {
        let out = run(&[
            ("settings.gradle.kts", "rootProject.name = \"lib\"\n"),
            ("build.gradle.kts", &format!("{GLIB}\n{more}\n")),
        ]);
        let d = one(&out, "build.gradle.kts", "g:v");
        (verdict(d).0, d.use_unknown)
    };
    let d = "dependencies { api(\"g:v:1\") }";
    assert_eq!(of(d), ("confirmed".into(), false));
    for more in [
        format!("while (x) {{ {d} }}"),
        format!("x?.let {{ {d} }}"),
        format!("if (name == \"no\" || x) {{ {d} }}"),
        format!("for (i in x) {{ if (i == 1) break\n {d} }}"),
    ] {
        assert_eq!(of(&more), ("unchecked".into(), true), "{more}");
    }
}

/// A row for projects that have no script here has the values of these, and not
/// that of the project whose script has it.
#[test]
fn a_row_for_projects_without_a_script_has_their_values() {
    let of = |root: &str| {
        let mut files = build(false, "", root, "");
        files.retain(|(p, _)| !p.contains('/'));
        rows(&read(&files))
    };
    let d = "dependencies { implementation \"g:v:$version\" }";
    assert_eq!(of(&format!("version = '3'\n{d}")), ".=3");
    // That of the root is not handed down.
    assert_eq!(of(&format!("version = '3'\nsubprojects {{ {d} }}")), ".~");
    assert_eq!(
        of(&format!(
            "allprojects {{ version = '3' }}\nsubprojects {{ {d} }}"
        )),
        ".=3"
    );
}

/// A list of one project is that one, for what is in the block too.
#[test]
fn a_block_over_a_list_of_one_is_one_for_that_project() {
    check(
        false,
        &[
            ("configure([project(':a')]) { subprojects { D } }", "a/c"),
            ("configure([project(':a')]) { project('c') { D } }", "a/c"),
            ("configure([project(':a')]) { if (name == 'a') { D } }", "a"),
            ("configure([rootProject]) { subprojects { D } }", "a a/c b"),
            // With two of them it is not said whose projects these are.
            (
                "configure([project(':a'), project(':b')]) { subprojects { D } }",
                "a/c",
            ),
        ],
    );
}

/// What a filter of projects, a loop and a block in a block go over.
#[test]
fn what_a_condition_is_asked_for_has_to_be_known() {
    check(
        false,
        &[
            // Of a project that is not known they are not known either.
            (
                "configure(project(q).subprojects.findAll { it.path != ':b' }) { D }",
                ".? a/c? a? b?",
            ),
            (
                "configure(project(':a').subprojects.findAll { it.name == 'c' }) { D }",
                "a/c",
            ),
            (
                "configure(project(':a').subprojects.findAll { it.name == 'x' }) { D }",
                ".?",
            ),
            (
                "configure([project(':a')].findAll { it.name == 'a' }) { D }",
                "a",
            ),
            (
                "configure([project(':a')].findAll { it.name == 'b' }) { D }",
                ".?",
            ),
            // The project of the block has it too.
            (
                "subprojects { if (name == 'a') { allprojects.each { it.D } } }",
                "a/c? a? b?",
            ),
            // The filter around can leave out the one that has it.
            (
                "configure(subprojects.findAll { q }) { if (name == 'a') { rootProject.subprojects { D } } }",
                "a/c? a? b?",
            ),
        ],
    );
    check(
        true,
        &[
            // Each turn of a loop has a variable of its own.
            (
                "for (p in subprojects) { p.afterEvaluate { p.D } }",
                "a a/c b",
            ),
            // A label that is no function ends there, and not behind that.
            (
                "subprojects lit@{ if (name == \"a\") return@lit }\nsubprojects { D }",
                "a a/c b",
            ),
        ],
    );
}

/// With more than so many conditions, branches or brackets nothing is certain, and
/// no row goes to a project for certain that has none.
#[test]
fn conditions_behind_the_limits_are_not_read() {
    let nested = |n: usize| {
        let open: String = (0..n).map(|k| format!("if (name != 'z{k}') {{ ")).collect();
        let last = "if (name == 'b') { } else { D }";
        format!("subprojects {{ {open}{last}{} }}", " }".repeat(n))
    };
    let labels = |n: usize, falls: bool| {
        let ends = if falls { "" } else { "break\n" };
        let all: String = (0..n)
            .map(|k| format!("case 'z{k}': println(1)\n{ends}"))
            .collect();
        format!("subprojects {{ switch (name) {{ {all}case 'b': D\n }} }}")
    };
    let brackets = |n: usize| {
        let (open, close) = ("(".repeat(n), ")".repeat(n));
        format!("subprojects {{ if ({open}name == 'b'{close}) {{ D }} }}")
    };
    let long = |n: usize| {
        let more = "println(1)\n".repeat(n);
        format!("for (p in subprojects) {{ {more}p.D }}")
    };
    let open = "a/c? a? b?";
    for (root, want) in [
        (nested(20), "a a/c"),
        (nested(47), "a/c? a?"),
        (nested(60), "a/c? a?"),
        (labels(20, false), "b"),
        (labels(40, false), open),
        (labels(5, true), "b"),
        (labels(12, true), "b?"),
        (brackets(5), "b"),
        (brackets(12), open),
        (long(20), "a a/c b"),
        (long(400), open),
    ] {
        check(false, &[(&root, want)]);
    }
    let when = |n: usize| {
        let all: String = (0..n).map(|k| format!("\"z{k}\" -> {{ }}\n")).collect();
        format!("subprojects {{ when (name) {{ {all}\"b\" -> {{ D }}\n }} }}")
    };
    check(true, &[(&when(20), "b"), (&when(40), "b?")]);
    // So many projects are asked for a block in a block.
    let many = |n: usize| {
        let root = "subprojects { if (name == 'a') { rootProject.subprojects { D } } }";
        let mut files = build(false, "", &root.replace('D', D), "");
        let more: String = (0..n).map(|k| format!("include 'p{k}'\n")).collect();
        files[0].1.push_str(&more);
        rows(&read(&files))
    };
    // The row of the root stands for those without a script.
    assert_eq!(many(20), ".? a a/c b");
    assert_eq!(many(300), ".? a/c? a? b?");
}

/// A project without a script can be the one for which a condition holds.
#[test]
fn a_condition_can_hold_for_a_project_without_a_script() {
    let root = "subprojects { if (name == 'a') { rootProject.subprojects { D } } }";
    let mut files = build(false, "", &root.replace('D', D), "");
    files.retain(|(p, _)| !p.starts_with("a/"));
    // The row of the root stands for those without a script.
    assert_eq!(rows(&read(&files)), ".? b");
}

/// Whether a project has a plugin is known when each script is that says so.
#[test]
fn a_plugin_behind_what_is_not_followed_may_be_there() {
    let with = |root: &str, own: &str, more: &[(String, String)]| {
        let waits = "subprojects { plugins.withId('java') { D } }".replace('D', D);
        let mut files = build(false, "", &format!("{waits}\n{root}"), own);
        files.extend(more.iter().cloned());
        rows(&read(&files))
    };
    let two = |c: &str, plugin: &str| {
        let text = format!("subprojects {{ apply plugin: {plugin} }}\n");
        let own = ("two.gradle".into(), text);
        with(&format!("{c}apply from: 'two.gradle'"), "", &[own])
    };
    for plugin in ["'java'", "JavaPlugin"] {
        assert_eq!(two("", plugin), "a a/c b", "{plugin}");
        assert_eq!(two("if (q) ", plugin), "a/c? a? b?", "{plugin}");
    }
    let chain = |n: usize| {
        let apply = |k: usize| format!("apply from: rootProject.file('s{k}.gradle')\n");
        let all = (0..n).map(|k| {
            let last = "apply plugin: 'java'\n".to_string();
            (
                format!("s{k}.gradle"),
                if k + 1 < n { apply(k + 1) } else { last },
            )
        });
        with("", &apply(0), &all.collect::<Vec<_>>())
    };
    assert_eq!(chain(5), "a");
    // One time for certain is enough.
    let apply = "apply from: rootProject.file('s0.gradle')";
    let java = (
        "s0.gradle".to_string(),
        "apply plugin: 'java'\n".to_string(),
    );
    let own = format!("if (q) {{ {apply} }}\n{apply}");
    assert_eq!(with("", &own, &[java]), "a");
    assert_eq!(chain(12), "a?");
}

/// A project whose place is not known need not be below the one that has it.
#[test]
fn a_block_in_a_block_needs_the_place_of_a_project() {
    let of = |more: &str| {
        let root = "allprojects { if (name == 'a') { subprojects { D } } }";
        rows(&read(&build(false, more, &root.replace('D', D), "")))
    };
    assert_eq!(of(""), "a/c");
    let moved = "for (n in [':a:c']) { project(n).projectDir = file(q) }";
    assert_eq!(of(moved), "a/c? a? b?");
}

/// The project that a condition holds for need not be one of the block around.
#[test]
fn a_project_that_may_not_be_in_the_block_around_does_not_settle_it() {
    let of = |moved: &str| {
        let own = "subprojects { plugins.withId('java') { rootProject.subprojects { D } } }";
        let more = format!("include 'a:d'\n{moved}");
        let mut files = build(false, &more, "", &own.replace('D', D));
        files[3].1 = "apply plugin: 'java'\n".into();
        files.push(("a/d/build.gradle".into(), String::new()));
        rows(&read(&files))
    };
    assert_eq!(of(""), "a a/c a/d b");
    assert_eq!(
        of("project(':a:c').projectDir = file(q)"),
        "a/c? a/d? a? b?"
    );
}

/// A script names a project by its path, and settings that are not read in full can
/// have given it another name.
#[test]
fn the_name_of_another_project_can_be_a_given_one() {
    let of = |more: &str, root: &str| {
        let files = build(false, more, &root.replace('D', D), "");
        rows(&read(&files))
    };
    let named = "rootProject.children.each { it.name = \"x-${it.name}\" }\n";
    let is = "if (project(':a').name == 'a') { D }";
    assert_eq!(of("", is), ".");
    assert_eq!(of(named, is), ".?");
    let each = format!("subprojects {{ {is} }}");
    assert_eq!(of("", &each), "a a/c b");
    assert_eq!(of(named, &each), "a/c? a? b?");
}

/// What a package has together is compared with a range, so it has no version for
/// certain where the row of the declaration has none, or need not be there.
#[test]
fn what_a_package_has_together_follows_its_rows() {
    let of = |files: &[(&str, &str)]| {
        let files: Vec<(String, String)> = (files.iter())
            .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
            .collect();
        let out = read(&files);
        let mut all = out.together.iter().filter(|t| t.1 == "g:c");
        let ways = all.next().expect("the package").2.clone();
        assert!(all.next().is_none());
        let sorted = |mut all: Vec<String>| {
            all.sort();
            all.join(" ")
        };
        let ways = ways.into_iter();
        ways.map(|w| (sorted(w.all), sorted(w.maybe)))
            .collect::<Vec<_>>()
    };
    let pair = |all: &str, maybe: &str| vec![(all.to_string(), maybe.to_string())];
    // The settings can give the catalog another version.
    let catalog = |settings: &str| {
        of(&[
            ("settings.gradle.kts", settings),
            (
                "gradle/libs.versions.toml",
                "[versions]\nc = \"2\"\n[libraries]\nc = { module = \"g:c\", version.ref = \"c\" }\n",
            ),
            (
                "build.gradle.kts",
                "plugins { `java-library` }\ndependencies { api(\"g:c:1\") }\ndependencies { api(libs.c) }\n",
            ),
        ])
    };
    assert_eq!(catalog(""), pair("1 2", ""));
    let sets = "dependencyResolutionManagement { versionCatalogs { create(\"libs\") { version(\"c\", foo()) } } }\n";
    assert_eq!(catalog(sets), pair("", "force=?"));
    // A script that need not be applied, beside a version that it forces.
    let applied = |apply: &str| {
        of(&[
            ("settings.gradle", "include 'a'\n"),
            (
                "a/build.gradle",
                &format!("plugins {{ id 'java-library' }}\n{apply}\n"),
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                "configurations.all { resolutionStrategy { force 'g:c:3' } }\ndependencies { api 'g:c:2' }\n",
            ),
        ])
    };
    let surely = "apply plugin: 'conv'";
    assert_eq!(applied(surely), pair("2 force=3", ""));
    assert_eq!(applied(&format!("if (q) {surely}")), pair("", "2 force=3"));
}
