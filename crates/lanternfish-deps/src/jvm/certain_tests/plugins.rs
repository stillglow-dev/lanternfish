//! Maven: which `<plugin>` a module gets its version from, and which ones of a
//! parent it has at all.
//!
//! What is right was measured with Maven 3.8.8, 3.9.11 and 4.0.0-rc-5, which
//! agree on all of this.

use super::*;

const NO: &str = "<inherited>false</inherited>";
const RUNS: &str = "<executions><execution><id>x</id></execution></executions>";

/// The plugin `org.ex:left`, with the version `v`, if any, and `more`.
fn plug(v: &str, more: &str) -> String {
    let v = match v {
        "" => String::new(),
        v => format!("<version>{v}</version>"),
    };
    format!("<plugin><groupId>org.ex</groupId><artifactId>left</artifactId>{v}{more}</plugin>\n")
}

fn build(managed: &str, plugins: &str) -> String {
    format!(
        "<build><pluginManagement><plugins>{managed}</plugins></pluginManagement><plugins>{plugins}</plugins></build>"
    )
}

fn on(body: &str) -> String {
    let body = format!("<activation><jdk>17</jdk></activation>{body}");
    format!("<profiles>{}</profiles>", profile("x", &body))
}

/// The module `r` with the POM `own` below `p` and, above that, `b1`.
fn below(own: &str, p: &str, q: &str) -> Files<'static> {
    let of = |id: &str| {
        format!(
            "<parent><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version></parent>"
        )
    };
    poms(&[
        ("r", of("p") + own),
        ("p", of("b1") + p),
        ("b1", properties("<q>org.ex</q><no>false</no>") + q),
    ])
}

/// What the first POM has for the plugin: every fact without a condition, and
/// `?` for one without a certain version.
fn has(files: &Files<'_>) -> Vec<String> {
    let all = facts_of(files);
    let m = all.iter().find(|m| m.manifest_path == POM).expect("one");
    let of = m
        .facts
        .iter()
        .filter(|f| f.name == LEFT && f.condition.is_none() && f.role == Role::Direct);
    of.map(|f| {
        let v = select_all(&m.sources, f, Slot::Declared);
        v.and_then(|v| v.value).unwrap_or("?".into())
    })
    .collect()
}

/// The `<plugins>` of a parent stands above every `<pluginManagement>`, which
/// makes no difference where all of them say the same.
#[test]
fn a_plugin_that_all_places_give_one_version_has_that() {
    let bare = build("", &plug("", ""));
    let q = |v: &str| plug(v, "").replace("org.ex", "${q}");
    for (what, own, p, want) in [
        (
            "alike",
            bare.clone(),
            build(&plug("3", ""), &plug("3", "")),
            "3",
        ),
        (
            "other",
            bare.clone(),
            build(&plug("4", ""), &plug("3", "")),
            "?",
        ),
        (
            "a child manages",
            build(&plug("4", ""), &plug("", "")),
            build(&plug("3", ""), &plug("3", "")),
            "?",
        ),
        (
            "a child manages the same",
            build(&plug("3", ""), &plug("", "")),
            build("", &plug("3", "")),
            "3",
        ),
        (
            "a profile above",
            bare.clone(),
            build(&plug("3", ""), &plug("3", "")) + &on(&build("", &plug("4", ""))),
            "?",
        ),
        (
            "a profile above manages",
            bare.clone(),
            build(&plug("3", ""), &plug("3", "")) + &on(&build(&plug("4", ""), "")),
            "?",
        ),
        (
            "another name",
            bare.clone(),
            build(&plug("3", ""), &q("3")),
            "?",
        ),
        (
            "another name that is managed",
            bare.clone(),
            build(&q("4"), &plug("3", "")),
            "?",
        ),
        (
            "a property",
            bare.clone() + &properties("<v>5</v>"),
            build(&plug("${v}", ""), &plug("${v}", "")) + &properties("<v>3</v>"),
            "5",
        ),
        (
            "a property and its value",
            bare.clone(),
            build(&plug("${v}", ""), &plug("3", "")) + &properties("<v>3</v>"),
            "?",
        ),
        // One more place, further up.
        ("none in between", bare, String::new(), "?"),
    ] {
        let up = match want {
            "?" => build(&plug("2", ""), &plug("3", "")),
            _ => String::new(),
        };
        assert_eq!(has(&below(&own, &p, &up)), [want], "{what}");
    }
    let bare = build("", &plug("", ""));
    let same = build(&plug("3", ""), &plug("3", ""));
    assert_eq!(has(&below(&bare, &same, &same)), ["3"]);
    let other = build("", &plug("2", ""));
    assert_eq!(has(&below(&bare, &same, &other)), ["?"]);
    // A profile of the module gives the property of all of them.
    let own = bare.clone() + &on(&properties("<v>6</v>"));
    let up = build(&plug("${v}", ""), &plug("${v}", "")) + &properties("<v>3</v>");
    assert_eq!(has(&below(&own, &up, "")), ["?"]);
    // The parent of the parent is not here.
    let files = poms(&[
        (
            "r",
            "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>"
                .to_string()
                + &bare,
        ),
        ("p", AWAY.to_string() + &same),
    ]);
    assert_eq!(has(&files), ["?"]);
}

/// A child has no plugin of a parent that says `<inherited>false</inherited>`,
/// also not its version, unless that has executions.
#[test]
fn a_plugin_that_is_not_inherited_is_none_of_the_children() {
    let one = |more: &str| build("", &plug("1", more));
    let none: &[&str] = &[];
    for (what, p, q, want) in [
        ("false", one(NO), String::new(), none),
        (
            "true",
            one("<inherited>TRUE</inherited>"),
            String::new(),
            &["1"],
        ),
        (
            "yes",
            one("<inherited>yes</inherited>"),
            String::new(),
            none,
        ),
        ("empty", one("<inherited/>"), String::new(), none),
        (
            "a property",
            one("<inherited>${no}</inherited>"),
            String::new(),
            none,
        ),
        (
            "executions",
            one(&format!("{NO}{RUNS}")),
            String::new(),
            &["1"],
        ),
        (
            "no executions",
            one(&format!("{NO}<executions/>")),
            String::new(),
            none,
        ),
        ("of the second parent", String::new(), one(NO), none),
        // Only a profile has the nearer one.
        (
            "a profile alone",
            on(&build("", &plug("2", NO))),
            build("", &plug("2", "")),
            &["?"],
        ),
        // The nearer one says so for both.
        ("of the first", one(NO), build("", &plug("2", "")), none),
        ("of the last", one(""), build("", &plug("2", NO)), &["1"]),
        // Its executions come with it, and so it stays.
        (
            "executions above",
            one(NO),
            build("", &plug("2", RUNS)),
            &["?"],
        ),
        (
            "executions of a profile above",
            one(NO),
            on(&build("", &plug("1", RUNS))),
            &["?"],
        ),
        // They are two for Maven.
        (
            "another name above",
            one(NO),
            build("", &plug("2", "").replace("org.ex", "${q}")),
            &["2"],
        ),
        (
            "a profile says true",
            one(NO) + &on(&build("", &plug("1", "<inherited>true</inherited>"))),
            String::new(),
            &["?"],
        ),
        (
            "a profile has executions",
            one(NO) + &on(&build("", &plug("1", RUNS))),
            String::new(),
            &["?"],
        ),
        (
            "a profile says nothing",
            one(NO) + &on(&build("", &plug("1", ""))),
            String::new(),
            none,
        ),
        (
            "a profile says false",
            one("") + &on(&build("", &plug("1", NO))),
            String::new(),
            &["?"],
        ),
        (
            "a profile says false of one with executions",
            one(RUNS) + &on(&build("", &plug("1", NO))),
            String::new(),
            &["1"],
        ),
    ] {
        assert_eq!(has(&below("", &p, &q)), want, "{what}");
    }
    // The POM itself has it.
    assert_eq!(has(&vec![(POM, pom("r", &one(NO)))]), ["1"]);
    // What is not here can have executions for it.
    let r = "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>";
    let away = poms(&[("r", r.into()), ("p", AWAY.to_string() + &one(NO))]);
    assert_eq!(has(&away), ["?"]);
}

/// The same for `<pluginManagement>`: a plugin of a child gets no version of
/// one that is not inherited.
#[test]
fn a_managed_plugin_that_is_not_inherited_gives_no_version() {
    let own = build("", &plug("", ""));
    let one = |more: &str| build(&plug("1", more), "");
    for (what, p, q, want) in [
        ("inherited", one(""), String::new(), "1"),
        ("false", one(NO), String::new(), "?"),
        (
            "executions",
            one(&format!("{NO}{RUNS}")),
            String::new(),
            "1",
        ),
        ("hides", one(NO), build(&plug("2", ""), ""), "?"),
        ("hidden", one(""), build(&plug("2", NO), ""), "1"),
        (
            "executions above",
            one(NO),
            build(&plug("1", RUNS), ""),
            "?",
        ),
        (
            "a profile says false",
            one("") + &on(&build(&plug("1", NO), "")),
            String::new(),
            "?",
        ),
        // The executions of `<plugins>` are not those of the other list.
        (
            "executions elsewhere",
            build(&plug("1", NO), &plug("", RUNS)),
            String::new(),
            "?",
        ),
    ] {
        assert_eq!(has(&below(&own, &p, &q)), [want], "{what}");
    }
    // A plugin that is inherited without a version is still told.
    let files = below("", &own, &one(NO));
    assert_eq!(has(&files), ["?"]);
}

/// A profile that has a plugin without a version leaves that of its POM, which
/// stands above every `<pluginManagement>`.
#[test]
fn a_plugin_of_a_profile_has_the_version_of_its_pom() {
    let bare = build("", &plug("", ""));
    let two = |more: &str| build(&plug("1", ""), &plug("2", "")) + more;
    let of = |files: &Files<'_>, id: &str| super::profile_fact(files, id);
    let alone = |body: &str| vec![(POM, pom("r", body))];
    let x = |body: &str| of(&alone(body), "x");
    assert_eq!(x(&two(&on(&bare))).as_deref(), Some("2"));
    // Also when the profile manages one.
    let managing = build(&plug("5", ""), &plug("", ""));
    assert_eq!(x(&two(&on(&managing))).as_deref(), Some("2"));
    // The version of the profile itself, and what is managed when the POM has
    // none.
    assert_eq!(
        x(&two(&on(&build("", &plug("3", ""))))).as_deref(),
        Some("3")
    );
    let managed = build(&plug("1", ""), &plug("", "")) + &on(&bare);
    assert_eq!(x(&managed).as_deref(), Some("1"));
    // The property of the version is that of the profile.
    let own = properties("<v>1</v>") + &build(&plug("9", ""), &plug("${v}", ""));
    let more = on(&(properties("<v>6</v>") + &bare));
    assert_eq!(x(&(own + &more)).as_deref(), Some("6"));
    // Another profile that can be active has another version, before or after.
    let gated = |id: &str, body: &str| {
        profile(id, &format!("<activation><jdk>17</jdk></activation>{body}"))
    };
    let three = |v: &str, first: bool| {
        let (a, b) = (gated("x", &bare), gated("y", &build("", &plug(v, ""))));
        let all = if first { a + &b } else { b + &a };
        x(&two(&format!("<profiles>{all}</profiles>")))
    };
    for first in [true, false] {
        assert_eq!(three("7", first), None, "{first}");
        assert_eq!(three("2", first).as_deref(), Some("2"), "{first}");
        assert_eq!(three("", first).as_deref(), Some("2"), "{first}");
    }
    // The POM has two versions.
    let both = build("", &(plug("1", "") + &plug("2", ""))) + &on(&bare);
    assert_eq!(x(&both), None);
    // The profile has two entries.
    let twice = on(&build("", &(plug("", "") + &plug("5", ""))));
    assert_eq!(x(&two(&twice)), None);
    let by_name = twice.replace("<activation><jdk>17</jdk></activation>", "");
    assert_eq!(x(&two(&by_name)), None);
    // It writes the name in another way: Maven 3 keeps both.
    let other = properties("<q>org.ex</q>")
        + &build(&plug("1", ""), &plug("2", "").replace("org.ex", "${q}"))
        + &on(&bare);
    assert_eq!(x(&other), None);
    // A parent that is not here cannot change the version of the POM.
    let away = AWAY.to_string() + &two(&on(&bare));
    assert_eq!(x(&away).as_deref(), Some("2"));
}

/// The list of the child stands in the place of that of a parent, however the
/// names are written, unless one of the two says otherwise. So a parent that is
/// not here can add another version of a processor.
#[test]
fn a_processor_with_a_property_in_its_name_hangs_on_the_parents() {
    let list = |plugin: &str, attr: &str, managed: bool, g: &str| {
        let path = format!(
            "<path><groupId>{g}</groupId><artifactId>left</artifactId><version>1</version></path>"
        );
        let one = format!(
            "<plugin><groupId>{plugin}</groupId><artifactId>plug</artifactId><version>1</version><configuration>\n<annotationProcessorPaths{attr}>{path}</annotationProcessorPaths></configuration></plugin>"
        );
        let all = if managed {
            build(&one, "")
        } else {
            build("", &one)
        };
        let id = "<groupId>org.ex</groupId>";
        let body = format!("{}{all}", properties("<h>com.pl</h><q>org.ex</q>"));
        vec![(
            POM,
            format!(
                "<project>{AWAY}{id}<artifactId>r</artifactId><version>1</version>\n{body}</project>"
            ),
        )]
    };
    for (what, plugin, attr, managed, g, want) in [
        ("plain", "com.pl", "", false, "org.ex", Some("1")),
        ("the group", "com.pl", "", false, "${project.groupId}", None),
        ("a property", "com.pl", "", false, "${q}", None),
        // What the parent has comes before it then.
        (
            "append",
            "com.pl",
            " combine.children=\"append\"",
            false,
            "${project.groupId}",
            None,
        ),
        (
            "append to a plain one",
            "com.pl",
            " combine.children=\"append\"",
            false,
            "org.ex",
            None,
        ),
        // The `<plugins>` of the parent stands above it.
        ("managed", "com.pl", "", true, "${project.groupId}", None),
        // The parent can write the name of the plugin out.
        ("the plugin", "${h}", "", false, "${project.groupId}", None),
    ] {
        let files = list(plugin, attr, managed, g);
        assert_eq!(both(&files, POM).as_deref(), want, "{what}");
    }
    // The item says how it is merged.
    let mut files = list("com.pl", "", false, "${project.groupId}");
    files[0].1 = files[0]
        .1
        .replace("<path>", "<path combine.self=\"remove\">");
    assert_eq!(both(&files, POM), None);
}

/// Of a parent that is here the attribute counts for the child too: Maven has
/// the processors of both then.
#[test]
fn a_processor_that_a_parent_adds_is_there_too() {
    let list = |attr: &str, all: &[(&str, &str)]| {
        let paths: String = all
            .iter()
            .map(|(g, v)| {
                format!("<path><groupId>{g}</groupId><artifactId>left</artifactId><version>{v}</version></path>\n")
            })
            .collect();
        build(
            "",
            &format!(
                "<plugin><groupId>com.pl</groupId><artifactId>plug</artifactId><version>1</version><configuration>\n<annotationProcessorPaths{attr}>{paths}</annotationProcessorPaths></configuration></plugin>"
            ),
        )
    };
    const APPEND: &str = " combine.children=\"append\"";
    let of = |own: &str, p: &str| both(&below(own, p, ""), POM);
    for g in ["org.ex", "${q}"] {
        let own = list("", &[(g, "1")]);
        let last = |attr: &str, v: &str| of(&own, &list(attr, &[("org.ex", v)]));
        assert_eq!(last("", "7").as_deref(), Some("1"), "{g}");
        assert_eq!(last(APPEND, "7"), None, "{g}");
        assert_eq!(last(APPEND, "1").as_deref(), Some("1"), "{g}");
        let own = list(APPEND, &[(g, "1")]);
        assert_eq!(of(&own, &list("", &[("org.ex", "7")])), None, "{g}");
        let other = list("", &[("org.b", "7")]);
        assert_eq!(of(&own, &other).as_deref(), Some("1"), "{g}");
        // Any list for the plugin that says so counts for all of them.
        let more = list("", &[("org.ex", "7")]) + &on(&list(APPEND, &[("org.b", "1")]));
        assert_eq!(of(&list("", &[(g, "1")]), &more), None, "{g}");
        // A profile that can be active adds to it, and one that nothing makes
        // active does not.
        let own = list(APPEND, &[(g, "1")]);
        let auto = own.clone() + &on(&list("", &[("org.ex", "7")]));
        assert_eq!(of(&auto, ""), None, "{g}");
        let named = profile("x", &list("", &[("org.ex", "7")]));
        let named = own + &format!("<profiles>{named}</profiles>");
        assert_eq!(of(&named, "").as_deref(), Some("1"), "{g}");
        // The list of one can take the place of it, and say so by an attribute.
        let own = list("", &[(g, "1")]);
        let takes = list(" combine.self=\"override\"", &[("org.b", "7")]);
        assert_eq!(of(&(own.clone() + &on(&takes)), ""), None, "{g}");
        // That of a parent stands below it.
        assert_eq!(of(&own, &takes).as_deref(), Some("1"), "{g}");
        // One list has it twice.
        let twice = list("", &[(g, "1"), ("org.ex", "7")]);
        assert_eq!(of(&twice, ""), None, "{g}");
    }
}

/// A plugin without a version in the `<plugins>` of a parent has that of a
/// `<plugins>` further up, before any `<pluginManagement>`.
#[test]
fn a_plugin_of_a_parent_has_the_version_of_one_further_up() {
    let bare = build("", &plug("", ""));
    let managed = |v: &str| build(&plug(v, ""), "");
    let of = |own: &str, p: &str, q: &str| has(&below(own, p, q));
    let four = build("", &plug("4", ""));
    assert_eq!(of(&managed("2"), &bare, &four), ["?"]);
    assert_eq!(of(&managed("4"), &bare, &four), ["4"]);
    assert_eq!(of(&managed("2"), &bare, ""), ["2"]);
    assert_eq!(of(&managed("2"), &bare, &managed("4")), ["2"]);
    assert_eq!(of(&managed("2"), &build("", &plug("3", "")), &four), ["3"]);
    // One that no child has.
    assert_eq!(of(&managed("2"), &bare, &build("", &plug("4", NO))), ["2"]);
    // The one further up is not here.
    let away = poms(&[
        (
            "r",
            "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>"
                .to_string()
                + &managed("2"),
        ),
        ("p", AWAY.to_string() + &bare),
    ]);
    assert_eq!(has(&away), ["?"]);
    // Another way to write its name, in the same POM or in a profile here.
    let other = plug("3", "").replace("org.ex", "${q}");
    let two = build("", &(plug("", "") + &other));
    assert_eq!(of(&managed("2"), &two, ""), ["?"]);
    let by_profile = on(&build("", &other));
    assert_eq!(of(&by_profile, &build("", &plug("1", "")), ""), ["?"]);
}

/// A profile can give a property of a name another value, and then an entry
/// that is written elsewhere is for the same file as one of its own. Maven 4
/// takes the last of two dependencies, and an entry of the POM comes first.
#[test]
fn a_profile_can_make_one_file_of_two_entries() {
    let entry = |v: &str, kind: &str| {
        let v = match v {
            "" => String::new(),
            v => format!("<version>{v}</version>"),
        };
        format!(
            "<dependency><groupId>org.ex</groupId><artifactId>left</artifactId>{v}{kind}</dependency>\n"
        )
    };
    let deps = |all: &str| format!("<dependencies>{all}</dependencies>");
    let manages = |all: &str| format!("<dependencyManagement>{}</dependencyManagement>", deps(all));
    const T: &str = "<type>${t}</type>";
    let of = |main: &str, id: &str, body: &str| {
        let body = format!("{id}{body}");
        let pom_ = properties("<t>test-jar</t><u>${t}</u>")
            + main
            + &format!("<profiles>{}</profiles>", profile("x", &body));
        let files = vec![(POM, pom("r", &pom_))];
        (row(&files, POM, LEFT), profile_fact(&files, "x"))
    };
    const ON: &str = "<activation><activeByDefault>true</activeByDefault></activation>";
    let jar = properties("<t>jar</t>");
    let none = (None, None);
    let sure = |v: &str| (Some(v.to_string()), Some(v.to_string()));
    for id in [ON, ""] {
        for t in [T, "<type>${u}</type>"] {
            let main = manages(&entry("2", t));
            let own = deps(&entry("", "")) + &manages(&entry("3", ""));
            assert_eq!(of(&main, id, &(jar.clone() + &own)), none, "{id} {t}");
            // The property stays, or the version does.
            assert_eq!(of(&main, id, &own), sure("3"), "{id} {t}");
            let same = deps(&entry("", "")) + &manages(&entry("2", ""));
            assert_eq!(of(&main, id, &(jar.clone() + &same)), sure("2"), "{id} {t}");
        }
        // Dependencies too.
        let main = deps(&entry("2", T));
        let own = jar.clone() + &deps(&entry("3", ""));
        assert_eq!(of(&main, id, &own).1, None, "{id}");
    }
}

/// Many profiles that give such a property are looked at each by itself; with
/// too many for the size of the POM nothing is certain.
#[test]
fn many_profiles_can_give_a_property_of_a_name() {
    let of = |profiles: usize, more: usize| {
        let entry = |a: &str, v: &str| {
            format!(
                "<dependency><groupId>org.ex</groupId><artifactId>{a}</artifactId><version>{v}</version></dependency>"
            )
        };
        let all: String = (0..more).map(|i| entry(&format!("m{i}"), "1")).collect();
        let deps = entry("left", "1") + &entry("b_${s}", "2") + &all;
        let all: String = (0..profiles)
            .map(|i| profile(&format!("x{i}"), &properties(&format!("<s>{i}</s>"))))
            .collect();
        let body = properties("<s>z</s>")
            + &format!("<dependencies>{deps}</dependencies><profiles>{all}</profiles>");
        both(&vec![(POM, pom("r", &body))], POM)
    };
    assert_eq!(of(40, 0).as_deref(), Some("1"));
    assert_eq!(of(15, 3000).as_deref(), Some("1"));
    assert_eq!(of(90, 3000), None);
}

/// An import brings the `<dependencyManagement>` of a BOM and nothing of its
/// `<pluginManagement>`, nor of that of its parent, and a BOM that is not here
/// is not what a plugin has its version from. A parent is another matter.
#[test]
fn a_bom_gives_a_plugin_no_version() {
    let bare = build("", &plug("", ""));
    let has_plugin = build(&plug("3", ""), "");
    let imports = |id: &str| manages(&import(id));
    let up = |id: &str| {
        format!(
            "<parent><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version></parent>"
        )
    };
    let reason = |files: &Files<'_>| -> (Option<String>, String) {
        let all = facts_of(files);
        let m = all.iter().find(|m| m.manifest_path == POM).expect("one");
        let mut of = m.facts.iter().filter(|f| f.name == LEFT);
        let f = of.next().expect("the plugin");
        assert!(of.next().is_none());
        // A caller who cannot see the BOM is not told of one either.
        let is_bom = |rank: u32| {
            let mut of = m.sources.iter().filter(|s| s.seq == rank);
            of.any(|s| s.kind == crate::facts::SourceKind::Bom)
        };
        assert!(!f.candidates.iter().any(|c| is_bom(c.rank)));
        let v = select_all(&m.sources, f, Slot::Build).expect("a slot");
        (v.value, v.reason.unwrap_or_default())
    };
    let none = reason(&poms(&[("r", bare.clone())]));
    assert_eq!(none.0, None);
    let app = imports("b1") + &bare;
    for (what, files) in [
        (
            "its own",
            poms(&[("r", app.clone()), ("b1", has_plugin.clone())]),
        ),
        (
            "of its parent",
            poms(&[
                ("r", app.clone()),
                ("b1", up("p")),
                ("p", has_plugin.clone()),
            ]),
        ),
        (
            "of a BOM in it",
            poms(&[
                ("r", app.clone()),
                ("b1", imports("b2")),
                ("b2", has_plugin.clone()),
            ]),
        ),
        (
            "of its profile",
            poms(&[("r", app.clone()), ("b1", on(&has_plugin))]),
        ),
        (
            "of the BOM of a parent",
            poms(&[
                ("r", up("p") + &bare),
                ("p", imports("b1")),
                ("b1", has_plugin.clone()),
            ]),
        ),
        ("not here", poms(&[("r", app.clone())])),
        (
            "its parent is not here",
            poms(&[("r", app.clone()), ("b1", up("gone"))]),
        ),
    ] {
        assert_eq!(reason(&files), none, "{what}");
    }
    // Its own and that of a parent count beside a BOM.
    let own = imports("b1") + &build(&plug("2", ""), &plug("", ""));
    let files = poms(&[("r", own), ("b1", has_plugin.clone())]);
    assert_eq!(reason(&files).0.as_deref(), Some("2"));
    let files = poms(&[("r", up("b1") + &app), ("b1", has_plugin)]);
    assert_eq!(reason(&files).0.as_deref(), Some("3"));
    let files = poms(&[("r", up("gone") + &app)]);
    assert!(
        reason(&files).1.starts_with("external_parent"),
        "{:?}",
        reason(&files)
    );
}
