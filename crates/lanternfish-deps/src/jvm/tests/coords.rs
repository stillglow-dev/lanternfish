//! The group and the version of a Gradle project, and the names that are made with
//! them. What is wanted is what Gradle 7.6, 8.14 and 9.2 have of the same build:
//! `~g:n` is a name that is not known, and `@!` a version that is not.

use super::*;

/// The publication `m`, with what is in its block.
const P: &str =
    "apply plugin: 'maven-publish'\npublishing { publications { m(MavenPublication) { BODY } } }\n";

/// A build of `:a`, `:a:c` and `:b`, in which each script publishes.
pub(super) fn files(root: &str, own: &str) -> Vec<(String, String)> {
    let script = |more: &str| format!("{}{more}\n", P.replace("BODY", ""));
    let all = [
        (
            "settings.gradle",
            "rootProject.name = 'r'\ninclude 'a', 'b', 'a:c'\n".to_string(),
        ),
        ("build.gradle", format!("{root}\n")),
        ("a/build.gradle", script(own)),
        ("a/c/build.gradle", script("")),
        ("b/build.gradle", script("")),
    ];
    all.map(|(p, t)| (p.to_string(), t)).to_vec()
}

/// The publications by folder, and the names that are not known.
pub(super) fn of(files: &[(String, String)]) -> String {
    let spec: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    let out = run(&spec);
    let notes = |m: &Module, start: &str| -> Vec<String> {
        let own = out.diagnostics.iter();
        let own = own.filter(|d| d.provenance.path == m.manifest_path);
        let own = own.filter_map(|d| d.message.strip_prefix(start));
        own.map(str::to_string).collect()
    };
    let mut all: Vec<String> = Vec::new();
    for p in &out.publications {
        let m = &out.modules[p.module.0 as usize];
        let at = if m.path.is_empty() { "." } else { &m.path };
        let open = !notes(m, "version of ").is_empty();
        let version = match (&p.version, open) {
            (None, true) => "@!".into(),
            (Some(v), true) => format!("@{v}!"),
            (Some(v), false) => format!("@{v}"),
            (None, false) => String::new(),
        };
        let guess = notes(m, crate::model::computed_name::PREFIX);
        let guess = guess.iter().any(|n| n.starts_with('*') || n.ends_with('*'));
        let sign = if guess { "~" } else { "" };
        all.push(format!("{at}={sign}{}{version}", p.coordinate.name));
    }
    all.sort();
    all.join(" ")
}

fn check(cases: &[(&str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (root, own, want) in cases {
        let got = of(&files(root, own));
        if got != *want {
            wrong.push(format!("{root} / {own}:\n  {got}\n  not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same for the script `text` alone, as that of `:a`.
fn alone(text: &str) -> String {
    let mut all = files("", "");
    all[2].1 = text.to_string();
    all.retain(|(p, _)| p != "a/c/build.gradle" && p != "b/build.gradle");
    all[0].1 = "rootProject.name = 'r'\ninclude 'a'\n".into();
    of(&all)
}

/// A group that a script gives one project, in whatever way, is never the one that
/// Gradle has for those without.
#[test]
fn a_group_for_one_project_is_not_the_usual_one() {
    check(&[
        ("", "", "a/c=r.a:c a=r:a b=r:b"),
        (
            "project(':a') { group = 'org.x' }",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "project(':a').group = 'org.x'",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "project(':a').setGroup('org.x')",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "subprojects { if (name == 'a') group = 'org.x' }",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "subprojects { if (name == 'a') { group = 'org.x' } else { group = 'org.y' } }",
            "",
            "a/c=org.y:c a=org.x:a b=org.y:b",
        ),
        (
            "def l = [project(':a')]\nconfigure(l) { group = 'org.x' }",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "def l = subprojects.findAll { it.name == 'a' }\nconfigure(l) { group = 'org.x' }",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "subprojects.each { p -> if (p.name == 'a') { p.group = 'org.x' } }",
            "",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        (
            "project(':a') { subprojects { group = 'org.x' } }",
            "",
            "a/c=org.x:c a=r:a b=r:b",
        ),
        ("", "group 'org.x'", "a/c=r.a:c a=org.x:a b=r:b"),
    ]);
}

/// What is not read leaves the group open for the projects that it can be for.
#[test]
fn a_group_that_is_not_read_is_not_known() {
    check(&[
        (
            "project(':a') { group = q ? 'org.x' : 'org.y' }",
            "",
            "a/c=r.a:c b=r:b",
        ),
        (
            "subprojects { if (q) group = 'org.x' }",
            "",
            "a/c=~org.x:c a=~org.x:a b=~org.x:b",
        ),
        (
            "def l = q()\nconfigure(l) { group = 'org.x' }",
            "",
            "a/c=~r.a:c a=~r:a b=~r:b",
        ),
        (
            "def l = q()\nconfigure(l) { version = '2' }",
            "",
            "a/c=r.a:c@! a=r:a@! b=r:b@!",
        ),
        (
            "subprojects { version = q ? '1' : '2' }",
            "",
            "a/c=r.a:c@! a=r:a@! b=r:b@!",
        ),
        (
            "version = '1'\nsubprojects { version = '1' }\nif (q) { subprojects { version = '2' } }",
            "",
            "a/c=r.a:c@! a=r:a@! b=r:b@!",
        ),
        // The block of a task runs when something asks for the task.
        (
            "subprojects { group = 'org.x' }",
            "tasks.register('t') { project.group = 'org.y' }",
            "a/c=org.x:c a=~org.x:a b=org.x:b",
        ),
        // One that waits for a plugin runs when that is applied.
        (
            "subprojects { pluginManager.withPlugin('maven-publish') { group = 'org.x' } }\nsubprojects { group = 'org.y' }",
            "",
            "a/c=~org.y:c a=~org.y:a b=~org.y:b",
        ),
        // Both ways it is the same one.
        (
            "subprojects { group = 'org.x' }\nif (q) { subprojects { group = 'org.x' } }",
            "",
            "a/c=org.x:c a=org.x:a b=org.x:b",
        ),
    ]);
}

/// The last statement that Gradle runs counts.
#[test]
fn the_last_one_that_runs_gives_the_group() {
    check(&[
        (
            "allprojects { group = 'org.x' }\nsubprojects { group = 'org.y' }",
            "",
            "a/c=org.y:c a=org.y:a b=org.y:b",
        ),
        (
            "subprojects { group = 'org.y' }\nallprojects { group = 'org.x' }",
            "",
            "a/c=org.x:c a=org.x:a b=org.x:b",
        ),
        (
            "allprojects { group = 'org.x' }\nproject(':a') { group = 'org.y' }",
            "",
            "a/c=org.x:c a=org.y:a b=org.x:b",
        ),
        // Its own script runs after that of the root.
        (
            "allprojects { group = 'org.x' }",
            "group = 'org.y'",
            "a/c=org.x:c a=org.y:a b=org.x:b",
        ),
        (
            "",
            "group = 'org.x'\ngroup = 'org.y'",
            "a/c=r.a:c a=org.y:a b=r:b",
        ),
        // And what waits for the end of it after that.
        (
            "subprojects { afterEvaluate { group = 'org.x' } }",
            "group = 'org.y'",
            "a/c=org.x:c a=org.x:a b=org.x:b",
        ),
        (
            "subprojects { afterEvaluate { group = 'org.x' } }",
            "afterEvaluate { group = 'org.y' }",
            "a/c=org.x:c a=org.y:a b=org.x:b",
        ),
        // The end of the root script comes before the others.
        (
            "afterEvaluate { subprojects { group = 'org.x' } }",
            "group = 'org.y'",
            "a/c=org.x:c a=org.y:a b=org.x:b",
        ),
        (
            "gradle.projectsEvaluated { project(':a').group = 'org.x' }",
            "afterEvaluate { group = 'org.y' }",
            "a/c=r.a:c a=org.x:a b=r:b",
        ),
        // `:a` runs before `:b` and `:a:c`, which have the last word for themselves.
        (
            "subprojects { group = 'org.x' }",
            "project(':b').group = 'org.y'\nsubprojects { group = 'org.z' }",
            "a/c=org.z:c a=org.x:a b=org.y:b",
        ),
        // With others evaluated out of their turn the order is open.
        (
            "subprojects { group = 'org.x' }",
            "evaluationDependsOn(':b')\nproject(':b').group = 'org.y'",
            "a/c=org.x:c a=org.x:a b=org.y:b",
        ),
    ]);
    // `:b` runs after `:a`.
    let mut all = files("", "project(':b').group = 'org.x'");
    all[4].1 += "group = 'org.y'\n";
    assert_eq!(of(&all), "a/c=r.a:c a=r:a b=org.y:b");
    all[2].1 += "evaluationDependsOn(':b')\n";
    assert_eq!(of(&all), "a/c=r.a:c a=r:a b=~org.y:b");
}

/// A script that is applied runs in its place, for the projects of that.
#[test]
fn an_applied_script_gives_the_group_in_its_place() {
    let with = |root: &str, own: &str, more: &[(&str, &str)]| {
        let mut all = files(root, own);
        all.extend(more.iter().map(|(p, t)| (p.to_string(), t.to_string())));
        of(&all)
    };
    let x = ("x.gradle", "group = 'org.x'\n");
    let apply = "apply from: rootProject.file('x.gradle')";
    let sub = format!("subprojects {{ {apply} }}");
    let y = "subprojects { group = 'org.y' }";
    let every = |g: &str| format!("a/c={g}:c a={g}:a b={g}:b");
    assert_eq!(with(&format!("{sub}\n{y}"), "", &[x]), every("org.y"));
    assert_eq!(with(&format!("{y}\n{sub}"), "", &[x]), every("org.x"));
    assert_eq!(
        with(y, &format!("group = 'org.z'\n{apply}"), &[x]),
        "a/c=org.y:c a=org.x:a b=org.y:b"
    );
    assert_eq!(
        with(y, &format!("{apply}\ngroup = 'org.z'"), &[x]),
        "a/c=org.y:c a=org.z:a b=org.y:b"
    );
    // One that applies another, with something behind that.
    let chain = [
        (
            "x.gradle",
            "group = 'org.x'\napply from: rootProject.file('y.gradle')\nversion = '1'\n",
        ),
        ("y.gradle", "group = 'org.y'\nversion = '2'\n"),
    ];
    assert_eq!(
        with(&sub, "", &chain),
        "a/c=org.y:c@1 a=org.y:a@1 b=org.y:b@1"
    );
    // A convention script of the `plugins` block runs before the rest.
    let conv = ("buildSrc/src/main/groovy/conv.gradle", "group = 'org.x'\n");
    let mut all = files(y, "group = 'org.z'");
    all.push((conv.0.into(), conv.1.into()));
    all[2].1 = format!("plugins {{ id 'conv' }}\n{}", all[2].1);
    assert_eq!(of(&all), "a/c=org.y:c a=org.z:a b=org.y:b");
    all[2].1 = all[2].1.replace("group = 'org.z'\n", "");
    assert_eq!(of(&all), "a/c=org.y:c a=org.x:a b=org.y:b");
    // One that `apply` names runs in its place.
    all[2].1 = format!("{}\ngroup = 'org.z'\napply plugin: 'conv'\n", all[3].1);
    assert_eq!(of(&all), "a/c=org.y:c a=org.x:a b=org.y:b");
}

/// What code of the build gives a project is not in any script.
#[test]
fn code_of_the_build_leaves_the_group_open() {
    let class = |body: &str| {
        let path = "buildSrc/src/main/java/K.java";
        let text = format!(
            "class K implements Plugin<Project> {{ public void apply(Project project) {{ {body} }} }}"
        );
        (path.to_string(), text)
    };
    let with = |root: &str, body: &str| {
        let mut all = files(root, "");
        all.push(class(body));
        of(&all)
    };
    let root = "subprojects { group = 'org.x'\n version = '1' }\nsubprojects { apply plugin: K }";
    assert_eq!(
        with(root, "project.setVersion(\"2\");"),
        "a/c=org.x:c@! a=org.x:a@! b=org.x:b@!"
    );
    // A task has a group too.
    assert_eq!(
        with(root, "task.setGroup(\"docs\");"),
        "a/c=org.x:c@1 a=org.x:a@1 b=org.x:b@1"
    );
    let mut all = files("subprojects { group = 'g'\n version = '1' }", "");
    all[0].1 += "gradle.beforeProject { version = '2' }\n";
    assert_eq!(of(&all), "a/c=g:c@! a=g:a@! b=g:b@!");
}

/// Something else has a group or a version too.
#[test]
fn a_task_does_not_give_the_group() {
    let own = [
        "tasks.register('t') { group = 'docs' }",
        "task t { group = 'docs' }",
        "task t(type: Copy) { group = 'docs' }",
        "task t\nconfigure(t) { group = 'docs' }",
        "def f(t) { t.group = 'docs'\n t.dependsOn('x') }",
        "def old = project.group\nproject.group = 'docs'\nproject.group = old",
        "tasks.withType(Jar) { group = 'docs' }",
        "configure(jar) { group = 'docs' }",
        "tasks.all { it.group = 'docs' }",
        "jar.group = 'docs'",
        "def group = 'docs'",
        "ext { group2 = 'docs' }",
        "println(group == 'docs')",
        "exclude(group: 'docs')",
        "task t { doLast { project.group = 'docs' } }",
    ];
    for own in own {
        let want = "a/c=org.x:c a=org.x:a b=org.x:b";
        assert_eq!(
            of(&files("subprojects { group = 'org.x' }", own)),
            want,
            "{own}"
        );
    }
}

/// Gradle does not hand the version of the root on.
#[test]
fn a_version_of_the_root_is_its_own() {
    check(&[
        ("version = '1'", "", "a/c=r.a:c a=r:a b=r:b"),
        (
            "allprojects { version = '1' }",
            "",
            "a/c=r.a:c@1 a=r:a@1 b=r:b@1",
        ),
        (
            "version = '1'\nsubprojects { version = rootProject.version }",
            "",
            "a/c=r.a:c@1 a=r:a@1 b=r:b@1",
        ),
        // It has another one when it is asked for.
        (
            "subprojects { version = \"${rootProject.version}\" }\nversion = '1'",
            "",
            "a/c=r.a:c@! a=r:a@! b=r:b@!",
        ),
    ]);
    // The names in a value are those of the code around.
    check(&[
        (
            "group = 'q'\nproject(':a').group = \"${project.group}.x\"",
            "",
            "a/c=r.a:c a=q.x:a b=r:b",
        ),
        (
            "group = 'q'\nproject(':a') { project(':b').group = \"${project.group}.x\" }",
            "",
            "a/c=r.a:c a=r:a b=r.x:b",
        ),
        (
            "subprojects { project(':b').group = \"x.${project.name}\" }",
            "",
            "a/c=r.a:c a=r:a",
        ),
        ("subprojects { p -> p.group = \"x.${p.name}\" }", "", ""),
    ]);
    // That of the property file of the root is for all, and its own comes first.
    let mut all = files("", "");
    all.push(("gradle.properties".into(), "version=1\n".into()));
    all.push(("a/gradle.properties".into(), "version=2\n".into()));
    assert_eq!(of(&all), "a/c=r.a:c@1 a=r:a@2 b=r:b@1");
}

/// A name that is made with others is the whole of it, or not known.
#[test]
fn a_template_is_read_as_a_whole_or_not_at_all() {
    let of = |before: &str, body: &str| alone(&format!("{before}\n{}", P.replace("BODY", body)));
    let given = "group = 'g'\nversion = '1'";
    for (body, want) in [
        ("version = \"${project.version}-jre8\"", "a=g:a@1-jre8"),
        ("version = \"$project.version-jre8\"", "a=g:a@1-jre8"),
        ("version = project.version", "a=g:a@1"),
        ("version = project.version.toString()", "a=g:a@1"),
        ("artifactId = \"${project.name}-x\"", "a=g:a-x@1"),
        ("artifactId = \"x_${project.version}\"", "a=g:x_1@1"),
        ("groupId = \"${project.group}.x\"", "a=g.x:a@1"),
        ("groupId = \"${rootProject.name}.x\"", "a=r.x:a@1"),
        ("version = \"${q()}-jre8\"", "a=g:a@!"),
        ("version = project.property('version') as String", "a=g:a@1"),
        ("version = \"${project.version}-${q}\"", "a=g:a@!"),
        ("version = project.version + '-jre8'", "a=g:a@!"),
        ("artifactId = \"${project.name.toUpperCase()}\"", "a=~g:a@1"),
    ] {
        assert_eq!(of(given, body), want, "{body}");
    }
    assert_eq!(of(given, "groupId = \"${q()}.x\""), "");
    // It has the version of its place, and a block that is run later that of the
    // end.
    let late = |make: &str| {
        let block = format!("{make} {{ version = \"${{project.version}}-x\" }}");
        let script = "group = 'g'\nversion = '1'\napply plugin: 'maven-publish'\n";
        alone(&format!(
            "{script}publishing {{ publications {{ {block} }} }}\nversion = '2'\n"
        ))
    };
    assert_eq!(late("m(MavenPublication)"), "a=g:a@1-x");
    assert_eq!(late("register('m', MavenPublication)"), "a=g:a@!");
}

/// A name that is given outside of the block of the publication.
#[test]
fn a_name_that_is_given_by_the_dots_counts() {
    let own = |s: &str| {
        alone(&format!(
            "group = 'g'\nversion = '1'\n{}{s}\n",
            P.replace("BODY", "")
        ))
    };
    for (s, want) in [
        ("publishing.publications.m.artifactId = 'z'", "a=g:z@1"),
        ("publishing { publications.m.artifactId = 'z' }", "a=g:z@1"),
        (
            "publishing { publications { m.artifactId = 'z' } }",
            "a=g:z@1",
        ),
        ("publishing.publications['m'].artifactId = 'z'", "a=g:z@1"),
        (
            "publishing.publications.getByName('m').groupId = 'z'",
            "a=z:a@1",
        ),
        ("publishing.publications.m.version = '2'", "a=g:a@2"),
        ("publishing.publications.m.setVersion('2')", "a=g:a@2"),
        ("publishing.publications*.artifactId = 'z'", "a=g:z@1"),
        ("publishing.publications.m.artifactId = q", "a=~g:a@1"),
        (
            "publishing { publications { afterEvaluate { named('m', MavenPublication) { artifactId = 'z' } } } }",
            "a=g:z@1",
        ),
        (
            "publishing { publications { afterEvaluate { m { artifactId = 'z' } } } }",
            "a=g:z@1",
        ),
        (
            "if (q) { publishing.publications.m.version = '2' }",
            "a=g:a@!",
        ),
        (
            "println(publishing.publications.m.version == '2')",
            "a=g:a@1",
        ),
    ] {
        assert_eq!(own(s), want, "{s}");
    }
    let root = "subprojects { group = 'g' }\n";
    let other =
        "gradle.projectsEvaluated { project(':a').publishing.publications.m.artifactId = 'z' }";
    check(&[(&format!("{root}{other}"), "", "a/c=g:c a=g:z b=g:b")]);
}

/// Each plugin that a project registers has a publication, beside that of the
/// project itself.
#[test]
fn every_plugin_has_its_marker() {
    let two = "gradlePlugin { plugins { x { id = 'org.x'\n implementationClass = 'X' }\n y { id = 'org.x.y'\n implementationClass = 'Y' } } }\n";
    let own = "apply plugin: 'java-gradle-plugin'\napply plugin: 'maven-publish'\n";
    let given = "group = 'g'\nversion = '1'\n";
    let all = "a=g:a@1 a=org.x.y:org.x.y.gradle.plugin@1 a=org.x:org.x.gradle.plugin@1";
    assert_eq!(alone(&format!("{own}{given}{two}")), all);
    let off = |v: &str| {
        alone(&format!(
            "{own}{given}{two}gradlePlugin {{ automatedPublishing = {v} }}\n"
        ))
    };
    assert_eq!(off("true"), all);
    assert!(!off("false").contains("gradle.plugin"), "{}", off("false"));
    // For a project that the root script says it of, with a script and without.
    let root = format!("project(':a') {{ {given}{own}{two} }}");
    for bare in [false, true] {
        let mut files = files(&root, "");
        files.retain(|(p, _)| !p.starts_with("a/") || !bare && p == "a/build.gradle");
        if let Some(a) = files.iter_mut().find(|(p, _)| p == "a/build.gradle") {
            a.1.clear();
        }
        let want = match bare {
            true => all.replace("a=", ".="),
            false => all.to_string(),
        };
        assert_eq!(of(&files), format!("{want} b=r:b"), "{bare}");
    }
}

/// A convention script with a block for others, in the ways that the root can have
/// it.
#[test]
fn a_convention_script_can_give_others_the_group() {
    let with = |root: &str| {
        let mut all = files(root, "");
        let conv = "subprojects { group = 'org.x' }\n";
        all.push(("buildSrc/src/main/groovy/conv.gradle".into(), conv.into()));
        of(&all)
    };
    let every = |g: &str, sign: &str| {
        let one = |at: &str, n: &str| format!("{at}={sign}{g}:{n}");
        [one("a/c", "c"), one("a", "a"), one("b", "b")].join(" ")
    };
    let y = "subprojects { group = 'org.y' }";
    assert_eq!(with("plugins { id 'conv' }"), every("org.x", ""));
    assert_eq!(with("apply plugin: 'conv'"), every("org.x", ""));
    assert_eq!(
        with(&format!("plugins {{ id 'conv' }}\n{y}")),
        every("org.y", "")
    );
    // It runs in its place.
    assert_eq!(
        with(&format!("{y}\napply plugin: 'conv'")),
        every("org.x", "")
    );
    assert_eq!(
        with(&format!("apply plugin: 'conv'\n{y}")),
        every("org.y", "")
    );
    // It need not run at all.
    let open = with("if (q) { apply plugin: 'conv' }");
    assert!(open.split(' ').all(|p| p.contains('~')), "{open}");
}

/// A chain of scripts that apply each other is followed so far, and behind that
/// nothing is certain.
#[test]
fn a_long_chain_of_scripts_leaves_the_group_open() {
    let with = |n: usize| {
        let apply = |k: usize| format!("apply from: rootProject.file('s{k}.gradle')\n");
        let mut all = files("subprojects { group = 'org.y' }", &apply(0));
        for k in 0..n {
            let next = if k + 1 < n {
                apply(k + 1)
            } else {
                "group = 'org.x'\n".into()
            };
            all.push((format!("s{k}.gradle"), next));
        }
        of(&all)
    };
    assert_eq!(with(8), "a/c=org.y:c a=org.x:a b=org.y:b");
    let far = with(9);
    assert!(far.contains(" a=~"), "{far}");
    assert!(
        far.contains("a/c=org.y:c") && far.contains("b=org.y:b"),
        "{far}"
    );
}

/// A path without a folder in front of it is one from the folder of the project,
/// whatever script applies it.
#[test]
fn a_path_is_one_from_the_folder_of_the_project() {
    let mut all = files("", "apply from: rootProject.file('g/x.gradle')");
    for (path, text) in [
        ("g/x.gradle", "apply from: 'y.gradle'\n"),
        ("g/y.gradle", "group = 'org.g'\n"),
        ("a/y.gradle", "group = 'org.a'\n"),
        ("y.gradle", "group = 'org.r'\n"),
    ] {
        all.push((path.into(), text.into()));
    }
    assert_eq!(of(&all), "a/c=r.a:c a=org.a:a b=r:b");
}

/// What an applied script does for others, in the ways that it can be applied.
#[test]
fn an_applied_script_can_give_others_the_group() {
    let with = |root: &str, own: &str, bare: bool| {
        let mut all = files(root, own);
        let each = "subprojects { group = 'org.x' }\n";
        let two = "subprojects { apply from: rootProject.file('x.gradle') }\n";
        for (path, text) in [
            ("each.gradle", each),
            ("two.gradle", two),
            ("x.gradle", "group = 'org.x'\n"),
        ] {
            all.push((path.into(), text.into()));
        }
        all.retain(|(p, _)| !(bare && p == "a/build.gradle"));
        of(&all)
    };
    let apply = |f: &str| format!("apply from: rootProject.file('{f}.gradle')");
    let every = "a/c=org.x:c a=org.x:a b=org.x:b";
    let open = "a/c=~org.x:c a=~org.x:a b=~org.x:b";
    for f in ["each", "two"] {
        assert_eq!(with(&apply(f), "", false), every, "{f}");
        assert_eq!(
            with(&format!("if (q) {{ {} }}", apply(f)), "", false),
            open,
            "{f}"
        );
    }
    // For those below `:a`, also when that has no script itself.
    let below = "a/c=org.x:c a=r:a b=r:b";
    assert_eq!(with("", &apply("each"), false), below);
    let of_a = format!("project(':a') {{ {} }}", apply("each"));
    assert_eq!(with(&of_a, "", false), below);
    assert_eq!(with(&of_a, "", true), "a/c=~r.a:c@! b=r:b");
    // For those below some, and it is not known below which.
    let some = format!(
        "configure(subprojects.findAll {{ q }}) {{ {} }}",
        apply("each")
    );
    assert_eq!(with(&some, "", false), "a/c=~org.x:c a=r:a b=r:b");
    // Each time that it is applied counts.
    let twice = format!("{0}\ngroup = 'org.y'\n{0}", apply("x"));
    assert_eq!(with("", &twice, false), "a/c=r.a:c a=org.x:a b=r:b");
    let twice = format!("if (q) {{ {0} }}\ngroup = 'org.y'\n{0}", apply("x"));
    assert_eq!(with("", &twice, false), "a/c=r.a:c a=org.x:a b=r:b");
}

/// So many runs of scripts are followed for a project, and with more nothing is
/// certain.
#[test]
fn many_runs_of_scripts_leave_the_group_open() {
    // Each has two parts, with that of the script before it, and the root has one.
    let with = |n: usize| {
        let own = "apply from: rootProject.file('x.gradle')\n".repeat(n);
        let mut all = files(
            "subprojects { version = '0' }",
            &format!("{own}group = 'org.z'"),
        );
        all.push(("x.gradle".into(), "version = '1'\n".into()));
        of(&all)
    };
    assert!(with(20).contains(" a=org.z:a@1 "), "{}", with(20));
    assert!(with(2_047).contains(" a=org.z:a@!"), "{}", with(2_047));
    assert!(with(2_048).contains(" a=~org.z:a@!"), "{}", with(2_048));
}

/// A value that is made with others is worked out so far, and where a script that
/// runs twice reads one is not known.
#[test]
fn a_value_made_with_others_is_that_of_its_place() {
    let with = |own: &str, x: &str| {
        let mut all = files("", own);
        all.push(("x.gradle".into(), format!("{x}\n")));
        of(&all)
    };
    let apply = "apply from: rootProject.file('x.gradle')";
    let reads = "version = project.group";
    let once = format!("group = 'org.x'\n{apply}\ngroup = 'org.y'");
    assert_eq!(with(&once, reads), "a/c=r.a:c a=org.y:a@org.x b=r:b");
    let twice = format!("group = 'org.x'\n{apply}\ngroup = 'org.y'\n{apply}");
    assert_eq!(with(&twice, reads), "a/c=r.a:c a=org.y:a@org.y! b=r:b");
    let chain = |n: usize| {
        let more = "version = \"${project.version}x\"\n".repeat(n);
        with(&format!("version = '1'\n{more}"), "")
    };
    assert_eq!(chain(3), "a/c=r.a:c a=r:a@1xxx b=r:b");
    assert_eq!(chain(12), "a/c=r.a:c a=r:a@! b=r:b");
}

/// Of more statements than are kept the last one is not known.
#[test]
fn many_statements_leave_the_group_open() {
    let with = |n: usize| {
        let all: Vec<String> = (0..n)
            .map(|k| format!("subprojects {{ group = 'g{k}' }}"))
            .collect();
        of(&files(&all.join("\n"), ""))
    };
    assert_eq!(with(20), "a/c=g19:c a=g19:a b=g19:b");
    let got = with(70);
    assert!(got.split(' ').all(|p| p.contains("=~")), "{got}");
    // Also when most of them are for another project.
    let other = "project(':b').group = 'org.x'\n".repeat(300);
    let root =
        format!("subprojects {{ group = 'org.y' }}\n{other}subprojects {{ group = 'org.z' }}");
    let got = of(&files(&root, ""));
    assert!(got.split(' ').all(|p| p.contains("=~")), "{got}");
}

/// A plugin can be registered for others that apply the plugin for it themselves.
#[test]
fn a_marker_of_a_block_for_others_is_theirs() {
    let own = "apply plugin: 'java-gradle-plugin'\ngroup = 'g'";
    let root = "subprojects { pluginManager.withPlugin('java-gradle-plugin') { gradlePlugin { plugins { x { id = 'org.x'; implementationClass = 'X' } } } } }";
    let mut all = files(root, "");
    all[2].1 = format!("apply plugin: 'maven-publish'\n{own}\n");
    assert_eq!(
        of(&all),
        "a/c=r.a:c a=g:a a=org.x:org.x.gradle.plugin b=r:b"
    );
}

/// In Kotlin a function can be one of another type.
#[test]
fn a_function_of_another_type_does_not_give_the_group() {
    let with = |f: &str| {
        let root = "subprojects { group = \"org.x\" }";
        let mut all = files("", "");
        all[1] = ("build.gradle.kts".into(), format!("{root}\n{f}\n"));
        of(&all)
    };
    let every = "a/c=org.x:c a=org.x:a b=org.x:b";
    assert_eq!(with("fun Test.f() { group = \"docs\" }"), every);
    let open = with("fun Project.f() { group = \"docs\" }");
    assert!(open.split(' ').all(|p| p.contains("=~")), "{open}");
}

/// The root project has no group of its own when nothing gives it one.
#[test]
fn the_group_of_the_root_is_empty() {
    check(&[(
        "subprojects { group = \"x${rootProject.group}\" }",
        "",
        "a/c=x:c a=x:a b=x:b",
    )]);
}

/// A publication that need not be there leaves its version open for a later one.
#[test]
fn a_version_of_one_that_need_not_be_there_is_open() {
    let start = "apply plugin: 'maven-publish'\ngroup = 'g'\nversion = '1'\n";
    let make = |body: &str| {
        format!("publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }}\n")
    };
    let both = format!(
        "{start}if (q) {{ {} }}\n{}",
        make("version = '2'"),
        make("")
    );
    assert_eq!(alone(&both), "a=g:a@!");
    let both = format!(
        "{start}if (q) {{ {} }}\n{}",
        make("version = '2'"),
        make("version = '3'")
    );
    assert_eq!(alone(&both), "a=g:a@3");
}

/// A script that the settings give no project is one that others apply.
#[test]
fn a_script_in_the_folder_of_no_project_has_no_certain_name() {
    let mut all = files("allprojects { group = 'g' }", "");
    all.push(("gradle/java/build.gradle".into(), P.replace("BODY", "")));
    assert_eq!(of(&all), "a/c=g:c a=g:a b=g:b gradle/java=~g:java");
}

/// Two builds of one repository can have projects of the same path.
#[test]
fn a_project_of_another_build_gives_nothing() {
    let root = "project(':a') { version = '1'\n apply from: rootProject.file('each.gradle') }";
    let mut all = files(root, "");
    let each = "project(':a:c').group = \"g${project.version}\"\n";
    for (path, text) in [
        ("each.gradle", each),
        (
            "other/settings.gradle",
            "rootProject.name = 'o'\ninclude 'a', 'a:c'\n",
        ),
        ("other/gradle.properties", "version=2\n"),
        ("other/a/build.gradle", ""),
    ] {
        all.push((path.into(), text.into()));
    }
    let got = of(&all);
    assert!(got.contains("a/c=g1:c a=r:a@1 b=r:b"), "{got}");
}

/// The names of the build of `files`, with the scripts `k1`, `k2` and `p` in it, when
/// each project has a script and when only `:a` has one.
fn in_both(cases: &[([&str; 5], &str)]) {
    let mut wrong = Vec::new();
    for ([root, own, k1, k2, p], want) in cases {
        for bare in [false, true] {
            // What is not known of several is one note of the root project.
            if bare && want.contains('~') {
                continue;
            }
            let mut all = files(root, own);
            if bare {
                let publish = format!("subprojects {{ {} }}\n", P.replace("BODY", ""));
                all[1].1.push_str(&publish);
                all.truncate(3);
                all[2].1 = format!("{own}\n");
            }
            let more = [
                ("buildSrc/src/main/groovy/k1.gradle", k1),
                ("buildSrc/src/main/groovy/k2.gradle", k2),
                ("p.gradle", p),
            ];
            let more = more.iter().filter(|(_, t)| !t.is_empty());
            all.extend(more.map(|(p, t)| (p.to_string(), format!("{t}\n"))));
            let got = of(&all);
            let mut got: Vec<&str> = got
                .split(' ')
                .filter_map(|x| Some(x.split_once('=')?.1))
                .collect();
            got.sort_by_key(|n| n.trim_start_matches('~'));
            let mut want: Vec<&str> = want.split(' ').collect();
            want.sort_by_key(|n| n.trim_start_matches('~'));
            if got != want {
                wrong.push(format!(
                    "{root} / {own} / {k1}, {bare}:\n  {got:?}\n  not {want:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A convention script that a block for others applies runs there, also for a project
/// without a script, and once.
#[test]
fn a_convention_script_runs_where_it_is_applied() {
    in_both(&[
        (
            [
                "subprojects { apply plugin: 'k1' }\nsubprojects { group = 'org.y'; version = '2' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.y:a@2 org.y:b@2 org.y:c@2",
        ),
        (
            [
                "subprojects { group = 'org.y'; version = '2' }\nsubprojects { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.x:a@1 org.x:b@1 org.x:c@1",
        ),
        (
            [
                "project(':a') { apply plugin: 'k1'\n group = 'org.y' }\nproject(':b') { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.x:b@1 org.y:a@1 r.a:c",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }\nsubprojects { group = 'org.y'; version = '2' }\nsubprojects { apply plugin: 'k1' }",
                "apply plugin: 'k1'",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.y:a@2 org.y:b@2 org.y:c@2",
        ),
        (
            [
                "subprojects { afterEvaluate { project.apply plugin: 'k1' } }\nsubprojects { apply plugin: 'k1' }",
                "group = 'org.z'",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.x:b@1 org.x:c@1 org.z:a@1",
        ),
        (
            [
                "subprojects { if (q) { apply plugin: 'k1' } }\nsubprojects { group = 'org.y'; version = '2' }\nsubprojects { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "subprojects { group = 'org.y'; version = '2' }",
                "apply plugin: 'k1'",
                "group = 'org.x'\npluginManager.apply('k2')",
                "group = 'org.w'; version = '2'",
                "",
            ],
            "org.w:a@2 org.y:b@2 org.y:c@2",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }",
                "",
                "group = 'org.x'\npluginManager.apply('k2')",
                "group = 'org.w'",
                "",
            ],
            "org.w:a org.w:b org.w:c",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }",
                "",
                "pluginManager.apply('k2')\ngroup = 'org.x'",
                "group = 'org.w'",
                "",
            ],
            "org.x:a org.x:b org.x:c",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }",
                "",
                "subprojects { group = 'org.x' }",
                "",
                "",
            ],
            "org.x:c r:a r:b",
        ),
        (
            [
                "project(':a') { apply plugin: 'k1' }",
                "",
                "subprojects { group = 'org.x' }",
                "",
                "",
            ],
            "r:a r:b ~r.a:c@!",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }\nsubprojects { group = 'org.y' }",
                "",
                "subprojects { group = 'org.x' }",
                "",
                "",
            ],
            "org.y:a org.y:b org.y:c",
        ),
        (
            [
                "apply plugin: 'k1'\nsubprojects { apply plugin: 'k1' }",
                "",
                "group = 'org.x'\nsubprojects { group = 'org.y' }",
                "",
                "",
            ],
            "org.x:a org.x:b ~org.x:c",
        ),
    ]);
}

/// What `afterEvaluate` holds runs in the order in which the blocks were met, and the
/// root project comes first in a block for all.
#[test]
fn late_blocks_run_in_the_order_in_which_they_are_met() {
    in_both(&[
        (
            [
                "version = '1'\nsubprojects { version = '7' }\nsubprojects { apply plugin: 'k2' }\nsubprojects { apply from: rootProject.file('p.gradle') }",
                "",
                "",
                "afterEvaluate { version = \"${rootProject.version}-r\" }",
                "afterEvaluate { version = \"${project.version}-s\" }",
            ],
            "r.a:c@1-r-s r:a@1-r-s r:b@1-r-s",
        ),
        (
            [
                "version = '1'\nsubprojects { version = '7' }\nsubprojects { apply from: rootProject.file('p.gradle') }\nsubprojects { apply plugin: 'k2' }",
                "",
                "",
                "afterEvaluate { version = \"${rootProject.version}-r\" }",
                "afterEvaluate { version = \"${project.version}-s\" }",
            ],
            "r.a:c@1-r r:a@1-r r:b@1-r",
        ),
        (
            [
                "subprojects { version = '7' }\nsubprojects { afterEvaluate { afterEvaluate { version = '8' } } }\nsubprojects { afterEvaluate { version = '9' } }",
                "",
                "",
                "",
                "",
            ],
            "r.a:c@! r:a@! r:b@!",
        ),
        (
            [
                "subprojects { apply plugin: 'k1' }\nsubprojects { afterEvaluate { version = '9' } }",
                "version = '3'",
                "version = '1'\nafterEvaluate { version = '2' }",
                "",
                "",
            ],
            "r.a:c@9 r:a@9 r:b@9",
        ),
        (
            [
                "version = '2'\nallprojects { version = \"${rootProject.version}-r\" }",
                "",
                "",
                "",
                "",
            ],
            "r.a:c@2-r-r r:a@2-r-r r:b@2-r-r",
        ),
        (
            [
                "version = '2'\nallprojects { apply plugin: 'k1' }",
                "",
                "version = \"${rootProject.version}-r\"",
                "",
                "",
            ],
            "r.a:c@2-r! r:a@2-r! r:b@2-r!",
        ),
        (
            [
                "version = '2'\nallprojects { version = \"${project(':a').version}-r\" }",
                "",
                "",
                "",
                "",
            ],
            "r.a:c@! r:a@! r:b@!",
        ),
    ]);
}

/// A project is configured after the one above it, whatever asks for it.
#[test]
fn a_project_comes_after_those_above_it() {
    in_both(&[
        (
            [
                "evaluationDependsOn(':a:c')",
                "subprojects { group = 'org.x' }",
                "",
                "",
                "",
            ],
            "org.x:c r:a r:b",
        ),
        (
            [
                "evaluationDependsOn(':b')",
                "subprojects { afterEvaluate { group = 'org.x' } }",
                "",
                "",
                "",
            ],
            "org.x:c r:a r:b",
        ),
        (
            [
                "",
                "evaluationDependsOnChildren()\nsubprojects { group = 'org.x' }",
                "",
                "",
                "",
            ],
            "org.x:c r:a r:b",
        ),
    ]);
}

/// A convention script that need not run, or whose project is not known.
#[test]
fn a_convention_script_that_need_not_run_gives_nothing_for_certain() {
    in_both(&[
        (
            [
                "project(rootProject.hasProperty('q') ? ':a' : ':b') { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "configure(subprojects.findAll { q }) { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "if (q) { apply from: 'p.gradle' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "subprojects { apply plugin: 'k1' }",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "subprojects { if (q) { apply plugin: 'k1' } }\nsubprojects { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.x:a@1 org.x:b@1 org.x:c@1",
        ),
        (
            [
                "subprojects { if (q) { apply plugin: 'k1' } }\nsubprojects { group = 'org.y'; version = '2' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "org.y:a@2 org.y:b@2 org.y:c@2",
        ),
        (
            [
                "project(':a').afterEvaluate { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "r.a:c r:a r:b",
        ),
        (
            [
                "subprojects.each { it.afterEvaluate { apply plugin: 'k1' } }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "r.a:c r:a r:b",
        ),
        (
            [
                "subprojects.each { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "r.a:c r:a r:b",
        ),
        (
            [
                "subprojects { afterEvaluate { apply plugin: 'k1' } }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "subprojects { afterEvaluate { project.apply plugin: 'k1' } }\nsubprojects { afterEvaluate { version = '9' } }",
                "",
                "version = '1'\nafterEvaluate { version = '2' }",
                "",
                "",
            ],
            "r.a:c@! r:a@! r:b@!",
        ),
        (
            [
                "version = '1'\nsubprojects { version = '7' }\nsubprojects { apply from: rootProject.file('p.gradle') }\nsubprojects { afterEvaluate { version = '3' } }",
                "",
                "",
                "",
                "afterEvaluate { version = \"${project.version}-s\" }",
            ],
            "r.a:c@3 r:a@3 r:b@3",
        ),
        (
            [
                "subprojects { version = '7' }\nsubprojects { afterEvaluate { version = '3' } }\nsubprojects { apply from: rootProject.file('p.gradle') }",
                "",
                "",
                "",
                "afterEvaluate { version = \"${project.version}-s\" }",
            ],
            "r.a:c@3-s r:a@3-s r:b@3-s",
        ),
        (
            [
                "def f = { it.name == 'b' }\nconfigure(subprojects.findAll(f)) { apply plugin: 'k1' }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "",
            ],
            "~org.x:a@! ~org.x:b@! ~org.x:c@!",
        ),
        (
            [
                "subprojects { afterEvaluate { group = 'org.y' } }\nsubprojects { apply from: rootProject.file('p.gradle') }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "afterEvaluate { apply plugin: 'k1' }",
            ],
            "org.x:a@1 org.x:b@1 org.x:c@1",
        ),
        (
            [
                "subprojects { apply from: rootProject.file('p.gradle') }\nsubprojects { afterEvaluate { group = 'org.y' } }",
                "",
                "group = 'org.x'; version = '1'",
                "",
                "afterEvaluate { apply plugin: 'k1' }",
            ],
            "org.y:a@1 org.y:b@1 org.y:c@1",
        ),
        (
            [
                "apply from: 'p.gradle'\nsubprojects { group = 'org.y' }\napply from: 'p.gradle'",
                "",
                "subprojects { group = 'org.x' }",
                "",
                "apply plugin: 'k1'",
            ],
            "org.y:a org.y:b org.y:c",
        ),
    ]);
    // For projects without a script that a filter may leave out.
    let some =
        "def f = { it.name == 'b' }\nconfigure(subprojects.findAll(f)) { apply plugin: 'k1' }";
    let publish = format!("subprojects {{ {} }}", P.replace("BODY", ""));
    let mut all = files(&format!("{some}\n{publish}"), "");
    all.truncate(2);
    let conv = "group = 'org.x'\n".to_string();
    all.push(("buildSrc/src/main/groovy/k1.gradle".into(), conv));
    let spec: Vec<(&str, &str)> = all.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    let notes = run(&spec).diagnostics;
    let open = |n: &str| {
        let note = format!("{}*:{n}", crate::model::computed_name::PREFIX);
        notes.iter().any(|d| d.message == note)
    };
    assert!(open("a") && open("b") && open("c"), "{notes:?}");
    // As a plugin of the catalog, for a project without a script.
    let own = "project(':b') { apply plugin: libs.plugins.k.get().pluginId }";
    let mut all = files(
        &format!("{own}\nproject(':b') {{ {} }}", P.replace("BODY", "")),
        "",
    );
    all.pop();
    let catalog = "[plugins]\nk = { id = \"k1\", version = \"1\" }\n";
    all.push(("gradle/libs.versions.toml".into(), catalog.into()));
    let conv = "group = 'org.x'\n".to_string();
    all.push(("buildSrc/src/main/groovy/k1.gradle".into(), conv));
    assert_eq!(of(&all), ".=org.x:b a/c=r.a:c a=r:a");
}

/// Of many convention scripts in one script the order is not followed; the same one
/// for the same projects counts once.
#[test]
fn many_convention_scripts_in_one_script_leave_the_group_open() {
    let with = |root: &str| {
        let mut all = files(root, "");
        let conv = "group = 'org.x'\n".to_string();
        all.push(("buildSrc/src/main/groovy/k1.gradle".into(), conv));
        of(&all)
    };
    let each = "subprojects { apply plugin: 'k1' }\n".repeat(80);
    let y = "subprojects { group = 'org.y' }";
    assert_eq!(
        with(&format!("{each}{y}")),
        "a/c=org.y:c a=org.y:a b=org.y:b"
    );
    let ones: String = (0..80)
        .map(|i| format!("project(':p{i}') {{ apply plugin: 'k1' }}\n"))
        .collect();
    let last = format!("{ones}project(':b') {{ apply plugin: 'k1' }}");
    assert!(with(&last).contains("b=~"), "{}", with(&last));
}

/// `evaluate()` has a project configured before the one above it, which
/// `evaluationDependsOn` does not.
#[test]
fn a_project_that_is_evaluated_by_itself_can_come_before_the_one_above() {
    let with = |root: &str, code: &str| {
        let mut all = files(root, "subprojects { group = 'org.x' }");
        all[3].1.push_str("group = 'org.y'\n");
        let class = format!(
            "import org.gradle.api.*\nclass K implements Plugin<Project> {{ void apply(Project p) {{ {code} }} }}\n"
        );
        all.push(("buildSrc/src/main/groovy/K.groovy".into(), class));
        let all = of(&all);
        all.split(' ').next().unwrap_or("").to_string()
    };
    assert_eq!(with("", ""), "a/c=org.y:c");
    assert_eq!(with("evaluationDependsOn(':a:c')", ""), "a/c=org.y:c");
    let first = with("project(':a:c').evaluate()", "");
    assert!(first.starts_with("a/c=~"), "{first}");
    let first = with("apply plugin: K", "p.project(':a:c').evaluate()");
    assert!(first.starts_with("a/c=~"), "{first}");
}
