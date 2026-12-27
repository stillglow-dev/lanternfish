//! Whole builds that were made at random. For each the answer agrees with what Gradle 8.14
//! has, or says that it is not known; what is known of them stays known.

use super::blocks::read;
use super::holders::names;

/// The names of the publications, and the rows: the module, the package with its version,
/// `~` when that is not certain and `?` when the use is not; and how many notes there are.
fn answers(files: &[(String, String)]) -> String {
    let out = read(files);
    let row = |d: &crate::model::Dependency| {
        let c = d.constraint.as_ref();
        let sure = if c.is_some_and(|c| c.parsed) { "" } else { "~" };
        let used = if d.use_unknown { "?" } else { "" };
        let at = &out.modules[d.module.0 as usize].path;
        let raw = c.map_or("", |c| c.raw.as_str());
        format!(
            "{at}>{}{sure}{raw}{used}",
            d.coordinate.name.trim_start_matches("ex:")
        )
    };
    let mut rows: Vec<String> = out.dependencies.iter().map(row).collect();
    rows.sort();
    rows.dedup();
    let notes = out.diagnostics.len();
    format!("{} | {} | {notes}", names(files), rows.join(" "))
}

type Build = (&'static [(&'static str, &'static str)], &'static str);

const BUILDS: &[Build] = &[
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':c_2', ':B:x', ':c_2:c', ':B', ':a')
"#,
            ),
            (
                "B/build.gradle",
                r#"plugins { id 'conv' }
apply plugin: 'maven-publish'
"#,
            ),
            (
                "B/x/build.gradle",
                r#"plugins { id 'conv' }
apply plugin: 'maven-publish'
[1].each {
    version += 'z'
}
"#,
            ),
            (
                "a/build.gradle",
                r#"plugins { id 'k2' }
apply plugin: 'maven-publish'
version '3'
"#,
            ),
            (
                "build.gradle",
                r#"apply plugin: 'maven-publish'
group += 'z'
"#,
            ),
            (
                "buildSrc/build.gradle",
                r#"plugins { id 'groovy-gradle-plugin' }
"#,
            ),
            (
                "buildSrc/settings.gradle",
                r#"
"#,
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                r#"version = "1-${project.name}"
"#,
            ),
            (
                "buildSrc/src/main/groovy/k2.gradle",
                r#"group = 'g2'
publishing.publications {
    m502(MavenPublication) {
        groupId = 'org.late'
        artifactId = "w-${project.name}"
    }
}
version = '2'
pluginManager.apply('conv')
"#,
            ),
            (
                "c_2/build.gradle",
                r#"apply plugin: 'maven-publish'
dependencies { implementation "ex:d1:${version}" }
"#,
            ),
            (
                "c_2/c/build.gradle",
                r#"apply plugin: 'maven-publish'
"#,
            ),
        ],
        ".~*:* a=g2:a@3 a? | c_2>d1~${version} | 7",
    ),
    (
        &[
            (
                "settings.gradle.kts",
                r#"rootProject.name = "r"
include(":a", ":c-1")
"#,
            ),
            (
                "a/build.gradle.kts",
                r#"group = "org.y"
subprojects {
    pluginManager.apply("conv")
    subprojects.filter { it.name == "a" }.forEach { p ->
        gradle.projectsEvaluated {
            p.dependencies.add("implementation", "ex:d13:${rootProject.version}")
        }
        p.tasks.register("t14") {
            doLast {
                p.version = "2"
            }
        }
    }
    the<PublishingExtension>().publications {
        withType<MavenPublication>().all {
            artifactId = "y"
        }
    }
}
version = "3"
"#,
            ),
            (
                "build.gradle.kts",
                r#"allprojects { apply(plugin = "maven-publish") }
allprojects {
    group = "g1"
    version = "4.5"
}
subprojects {
    the<PublishingExtension>().apply {
        publications {
            withType(MavenPublication::class.java) {
                artifactId = "w${project.name}z"
            }
        }
    }
}
apply { from(rootProject.file("gradle/s0.gradle.kts")) }
(extensions.getByName("publishing") as PublishingExtension).publications {
    withType(MavenPublication::class.java) {
        groupId = "org.late"
    }
}
"#,
            ),
            (
                "buildSrc/build.gradle",
                r#"plugins { id 'groovy-gradle-plugin' }
"#,
            ),
            (
                "buildSrc/settings.gradle",
                r#"
"#,
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                r#"group = 'g2'
dependencies { implementation "ex:d502:${project.version}" }
group "${rootProject.group}"
"#,
            ),
            (
                "c-1/build.gradle.kts",
                r#"plugins { id("conv") }
dependencies { add("implementation", "ex:d19:${project.version}") }
"#,
            ),
            (
                "gradle/s0.gradle.kts",
                r#"(extensions.getByName("publishing") as PublishingExtension).publications { create<MavenPublication>("n") { artifactId = "w${project.name}z" } }
version = "9"
"#,
            ),
        ],
        ".=org.late:wrz@9 a=org.y:y@3 a? | a>d13~9? c-1>d194.5 c-1>d5024.5 | 4",
    ),
    (
        &[
            (
                "settings.gradle.kts",
                r#"rootProject.name = "r"
include(":a", ":c-1", ":b", ":c-1:x")
project(":a").name = "A0"
"#,
            ),
            (
                "a/build.gradle.kts",
                r#"subprojects {
    dependencies { add("implementation", "${project(":c-1").group}:d5:1") }
    project.version = "2"
}
"#,
            ),
            (
                "build.gradle.kts",
                r#"allprojects { apply(plugin = "maven-publish") }
extensions.getByType<PublishingExtension>().publications {
    withType(MavenPublication::class.java) {
        groupId = "org.x"
    }
}
"#,
            ),
            (
                "c-1/build.gradle.kts",
                r#"plugins {
    `maven-publish`
}
publishing { }
publishing { publications { create<MavenPublication>("own") { groupId = "g1" } } }
project.group = "${rootProject.group}"
"#,
            ),
            (
                "c-1/x/build.gradle.kts",
                r#"plugins {
    `maven-publish`
}
publishing.publications { }
publishing { publications { create<MavenPublication>("own") {  } } }
version = "2"
"#,
            ),
        ],
        ".~*:b c-1/x~*:x c-1=g1:c-1 | a>${project(\":c-1\").group}:d5~1? | 5",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':a', ':a:x', ':b')
"#,
            ),
            (
                "a/build.gradle",
                r#"extensions.getByType(org.gradle.api.publish.PublishingExtension).publications { m18(MavenPublication) { artifactId = 'x' } }
"#,
            ),
            (
                "a/own.gradle",
                r#"version = '3'
dependencies { implementation "ex:d21:${project.version}" }
"#,
            ),
            (
                "a/x/build.gradle",
                r#"
"#,
            ),
            (
                "a/x/own.gradle",
                r#"if (project.name == "a") {
    version = '2'
    dependencies { implementation "ex:d22:${project.version}" }
    project.version = "${project.version}-q"
}
group 'org.x'
"#,
            ),
            (
                "b/own.gradle",
                r#"extensions.publishing.publications {
    m23(MavenPublication) {
        artifactId = "w${project.name}z"
        groupId = project.group.toString()
    }
}
apply from: "$rootDir/gradle/s0.gradle"
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
allprojects {
    group = 'g2'
    version = '1'
}
subprojects {
    publishing.publications {
        register('m3', MavenPublication) {
            version = project.version.toString()
        }
    }
}
extensions.configure('publishing') {
    it.publications { all {  } }
}
apply(from: rootProject.file('gradle/s0.gradle'))
project.version = '1'
dependencies { implementation "ex:d16:1" }
subprojects { apply from: 'own.gradle' }
"#,
            ),
            (
                "gradle/s0.gradle",
                r#"version = '3'
configure(subprojects.findAll { it.name != 'a' }) {
    extensions.configure(org.gradle.api.publish.PublishingExtension) { e ->
        e.publications {
            create('m', MavenPublication) {
            }
        }
    }
}
tasks.register('t14') {
    doLast {
        project.dependencies { implementation "ex:d15:1" }
        project.tap { version = '1' }
    }
}
"#,
            ),
        ],
        ".=g2:b .=g2:wbz@3 .~g2:r a/x=org.x:x@1 a=g2:a a=g2:x@3 | >d161 | 6",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':c_2', ':c_2:D', ':a', ':a:x')
"#,
            ),
            (
                "a/x/build.gradle",
                r#"plugins { id 'conv' }
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
subprojects {
    group = 'g1'
    version = '9'
}
subprojects {
    publishing {
        publications {
            withType(MavenPublication) {
                groupId = 'org.y'
                version = '9'
            }
        }
    }
}
version = '2'
version += 'z'
"#,
            ),
            (
                "buildSrc/build.gradle",
                r#"plugins { id 'groovy-gradle-plugin' }
"#,
            ),
            (
                "buildSrc/settings.gradle",
                r#"
"#,
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                r#"dependencies { implementation "ex:d501:${project.version}" }
"#,
            ),
            (
                "c_2/D/build.gradle",
                r#"gradle.projectsLoaded {
    project.extensions.publishing.publications {
        each { it.version = '2' }
    }
    project.dependencies { implementation "ex:d13:1" }
}
version = '2'
publishing.publications {
    register('m', MavenPublication) {
        groupId = project.group.toString()
        groupId = project.group.toString()
    }
}
"#,
            ),
            (
                "c_2/build.gradle",
                r#"configurations.all {
    configure(project) {
        apply plugin: 'conv'
        [1].each {
            extensions.configure('publishing') {
                it.publications {
                    withType(MavenPublication) {  }
                }
            }
        }
    }
    [1].each {
        project.version = "2-${project.name}"
    }
}
"#,
            ),
        ],
        ".~g1:a .~org.y:r a/x=g1:x@9 a/x? c_2/D=g1:D@9 c_2=g1:c_2 c_2? | a/x>d501~${project.version} c_2>d501~${project.version}? | 12",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':a10:D', ':a10', ':a')
"#,
            ),
            (
                "a/build.gradle",
                r#"version '4.5'
setVersion('1')
afterEvaluate {
    version += 'z'
}
"#,
            ),
            (
                "a10/D/build.gradle",
                r#"
"#,
            ),
            (
                "a10/build.gradle",
                r#"
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
afterEvaluate {
    group = 'g2'
}
version = "7"; version = "8"
"#,
            ),
        ],
        ".~g2:r a10/D=r.a10:D a10/D? a10=r:a10 a10? a=r:a a? |  | 5",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':a', ':a:x', ':c-1')
"#,
            ),
            (
                "a/build.gradle",
                r#"plugins { id 'k2' }
publishing.publications {
    m(MavenPublication) {
    }
}
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
subprojects {
    extensions.configure(org.gradle.api.publish.PublishingExtension) { e ->
        e.publications {
            withType(MavenPublication).all {
            }
        }
    }
}
gradle.taskGraph.whenReady {
    project.version = "7"; project.version = "8"
    project.version = '9'
}
allprojects {
    extensions.getByType(org.gradle.api.publish.PublishingExtension).publications {
        m6(MavenPublication) {
            groupId = project.group.toString()
        }
    }
}
version = '3'
"#,
            ),
            (
                "buildSrc/build.gradle",
                r#"plugins { id 'groovy-gradle-plugin' }
"#,
            ),
            (
                "buildSrc/settings.gradle",
                r#"
"#,
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                r#"group = 'g1'
"#,
            ),
            (
                "buildSrc/src/main/groovy/k2.gradle",
                r#"publishing.publications {
    withType(MavenPublication) {
    }
}
pluginManager.apply('conv')
"#,
            ),
            (
                "c-1/build.gradle",
                r#"setGroup('org.late')
"#,
            ),
        ],
        ".=r.a:x .~*:* a=g1:a a=r:a c-1=r:c-1 |  | 1",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':Z', ':a')
"#,
            ),
            (
                "a/build.gradle",
                r#"
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
allprojects {
    group = 'org.late'
    version = '9'
}
subprojects {
    publishing.publications.withType(MavenPublication) {
        groupId = 'g1'
    }
}
allprojects {
    def c5 = {
        allprojects.each { p ->
            p.version = '1'
        }
        dependencies { implementation "ex:d6:${project.version}" }
        dependencies { implementation "ex:d7:1" }
    }
    extensions.getByName('publishing').publications {
        m8(MavenPublication) {
            version = "${project.version}-m"
            groupId = project.group.toString()
        }
    }
    c5()
    group += 'z'
    setVersion('2')
}
"#,
            ),
            (
                "buildSrc/build.gradle",
                r#"plugins { id 'groovy-gradle-plugin' }
"#,
            ),
            (
                "buildSrc/settings.gradle",
                r#"
"#,
            ),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                r#"version = "${rootProject.version}"
"#,
            ),
        ],
        ".=org.late:Z .=org.late:r a=org.late:a | >d6~${project.version}? >d7~1? a>d6~${project.version}? a>d7~1? | 8",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':a', ':B', ':a:D', ':b', ':a9')
"#,
            ),
            (
                "B/build.gradle",
                r#"dependencies { implementation "ex:d12:${project.version}" }
dependencies { implementation "ex:d13:1" }
"#,
            ),
            (
                "a/D/build.gradle",
                r#"dependencies { implementation "ex:d14:${version}" }
if (project.hasProperty("nope")) {
    version = '1'
} else {
    project.beforeEvaluate {
        [project].each { p ->
            p.version = '1'
        }
    }
}
def vs14 = project.version
group = 'org.x'
dependencies { implementation "ex:d15:${vs14}" }
"#,
            ),
            (
                "a/build.gradle",
                r#"apply from: "$rootDir/gradle/s0.gradle"
"#,
            ),
            (
                "a9/build.gradle",
                r#"version += 'z'
"#,
            ),
            (
                "b/build.gradle",
                r#"
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
allprojects {
    group = 'g1'
    version = '3'
}
subprojects {
    publishing.publications {
        withType(MavenPublication).configureEach { version = '2' }
    }
}
apply from: "$rootDir/gradle/s0.gradle"
apply(from: rootProject.file('gradle/s1.gradle'))
def act11 = { px ->
    px.apply(from: rootProject.file('gradle/s0.gradle'))
}
subprojects.each(act11)
"#,
            ),
            (
                "gradle/s0.gradle",
                r#"def act4 = {
    version = "${rootProject.version}"
}
afterEvaluate(act4)
tasks.register('t5') {
    doLast { project.apply from: "$rootDir/gradle/s1.gradle" }
}
with(project) {
    apply from: rootProject.file('gradle/s2.gradle')
    apply from: "$rootDir/gradle/s2.gradle"
}
"#,
            ),
            (
                "gradle/s1.gradle",
                r#"extensions.getByName('publishing').publications {
    m8(MavenPublication) {
        version = project.version.toString()
    }
}
def vs9 = project.version
group = 'org.late'
dependencies { implementation "ex:d10:${vs9}" }
"#,
            ),
            (
                "gradle/s2.gradle",
                r#"group = 'org.y' + 'x'
dependencies { implementation "${group}:d11:1" }
"#,
            ),
        ],
        ".=org.late:r .~*:r | B>d12~${project.version} B>d131 a/D>d14~${version} a/D>d15~${vs14} | 16",
    ),
    (
        &[
            (
                "settings.gradle.kts",
                r#"rootProject.name = "r"
include(":c_2:D", ":B", ":Z", ":a", ":c_2", ":b")
"#,
            ),
            (
                "B/build.gradle.kts",
                r#"allprojects.forEach { p ->
    configure(p.subprojects) {
        subprojects.forEach { p ->
            p.dependencies.add("implementation", "ex:d10:${rootProject.version}")
            p.dependencies.add("implementation", "${project(":Z").group}:d11:1")
        }
    }
    p.dependencies.add("implementation", "ex:d12:${p.version}")
    p.apply { from(rootProject.file("gradle/s0.gradle.kts")) }
}
dependencies { add("implementation", "ex:d19:1") }
plugins.withId("maven-publish") {
    project.version = "1"
}
"#,
            ),
            (
                "Z/build.gradle.kts",
                r#"setProperty("group", "g2")
setProperty("group", "org.late")
beforeEvaluate {
    apply(from = rootProject.file("gradle/s2.gradle.kts"))
}
"#,
            ),
            (
                "b/build.gradle.kts",
                r#"tasks.register("t24") {
    doLast {
        project.subprojects.filter { it.name == "a" }.forEach { p ->
            p.dependencies.add("implementation", "ex:d25:${p.version}")
        }
    }
}
dependencies { add("implementation", "ex:d26:1") }
"#,
            ),
            (
                "build.gradle.kts",
                r#"allprojects { apply(plugin = "maven-publish") }
subprojects {
    (extensions.getByName("publishing") as PublishingExtension).publications {
        withType<MavenPublication>().forEach { it.groupId = "${project.group}.m" }
    }
}
the<PublishingExtension>().apply {
    publications {
        create<MavenPublication>("m6") {
            artifactId = "w-${project.name}"
            version = "1"
        }
    }
}
dependencies { add("implementation", "ex:d9:${project(":c_2").version}") }
version = "9"
"#,
            ),
            (
                "c_2/D/build.gradle.kts",
                r#"configurations.all { project.setProperty("version", "2") }
group = "g2"
"#,
            ),
            (
                "gradle/s0.gradle.kts",
                r#"gradle.projectsEvaluated { project.apply { from(rootProject.file("gradle/s1.gradle.kts")) } }
version = rootProject.version
"#,
            ),
            (
                "gradle/s1.gradle.kts",
                r#"configurations.configureEach {
    project.the<PublishingExtension>().apply {
        publications {
            create("m15", MavenPublication::class) {
                groupId = "g2"
            }
        }
    }
}
dependencies.add("implementation", "ex:d17:${project.version}")
plugins.withId("maven-publish") {
    group = "g1"
    dependencies { add("implementation", "${project.group}:d18:1") }
}
"#,
            ),
            (
                "gradle/s2.gradle.kts",
                r#"configure<PublishingExtension> {
    publications {
        withType<MavenPublication>().configureEach {
        }
    }
}
"#,
            ),
        ],
        ".~*:w-r .~r:a .~r:c_2 B~*:* b? c_2/D=g2:D c_2/D? | >d9~${project(\":c_2\").version} B>${project(\":Z\").group}:d11~1? B>d10~9? B>d12~${p.version} B>d191 Z>${project(\":Z\").group}:d11~1? Z>d10~9? b>${project(\":Z\").group}:d11~1? b>d10~9? b>d25~${p.version}? b>d261 c_2/D>${project(\":Z\").group}:d11~1? c_2/D>d10~9? | 22",
    ),
    (
        &[
            (
                "settings.gradle",
                r#"rootProject.name = 'r'
include(':c_2', ':a', ':B', ':b')
"#,
            ),
            (
                "B/build.gradle",
                r#"
"#,
            ),
            (
                "a/build.gradle",
                r#"dependencies { implementation "${project.group}:d12:1" }
"#,
            ),
            (
                "b/build.gradle",
                r#"publishing.with {
    publications {
        withType(MavenPublication).configureEach {
            version = '4.5'
        }
    }
}
"#,
            ),
            (
                "build.gradle",
                r#"allprojects { apply plugin: 'maven-publish' }
subprojects {
    group = 'g2'
    version = '2'
}
project.version = "${project.version}-q"
"#,
            ),
            (
                "c_2/build.gradle",
                r#"extensions.configure('publishing') {
    it.publications {
        register('m4', MavenPublication) {
            artifactId = 'x'
        }
    }
}
apply from: rootProject.file('gradle/s0.gradle')
"#,
            ),
            (
                "gradle/s0.gradle",
                r#"group += 'z'
gradle.taskGraph.whenReady {
    project.apply(from: rootProject.file('gradle/s1.gradle'))
    project.apply(from: rootProject.file('gradle/s2.gradle'))
    project.apply(from: rootProject.file('gradle/s1.gradle'))
}
def pv11 = provider { project.version }
"#,
            ),
            (
                "gradle/s1.gradle",
                r#"version = '3'
['a'].collect { project(":$it") }.each { p ->
    p.dependencies { implementation "${p.group}:d5:1" }
}
version = "${project.version}-q"
"#,
            ),
            (
                "gradle/s2.gradle",
                r#"project(':a') {
    extensions.configure(org.gradle.api.publish.PublishingExtension) {
        it.publications {
            m6(MavenPublication) {
                artifactId = 'y'
            }
        }
    }
}
version = '9'
configure(subprojects) {
    dependencies { implementation "ex:d10:1" }
}
"#,
            ),
        ],
        ".~*:* B=g2:B@2 B? a=g2:y@2 a? b=g2:b@4.5 b? c_2=g2:x c_2~*:x | a>g2:d121 | 11",
    ),
];

#[test]
fn builds_made_at_random_have_the_answers_of_gradle() {
    let mut wrong = Vec::new();
    for (n, (files, want)) in BUILDS.iter().enumerate() {
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let got = answers(&files);
        if got != *want {
            wrong.push(format!("{n}:<<{got}>>"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
