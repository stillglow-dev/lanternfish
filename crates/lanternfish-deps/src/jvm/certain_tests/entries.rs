//! Maven: two entries for one file, what a build runs with, and entries of
//! `dependencyManagement` without a version.
//!
//! What is right was measured with Maven 3.8.8, 3.9.11 and 4.0.0-rc-5. Where
//! these do not agree, no version is certain.

use super::*;
use crate::work::steps_of;

const NAMES: &str = "<q>org.ex</q><c>cc</c><t>zip</t><tj>test-jar</tj><h>com.pl</h>";

/// `org.ex:left` with the version `v`, if any, and `more`, on a line of its
/// own.
fn left_of(v: &str, more: &str) -> String {
    let v = match v {
        "" => String::new(),
        v => format!("<version>{v}</version>"),
    };
    format!(
        "<dependency><groupId>org.ex</groupId><artifactId>left</artifactId>{v}{more}</dependency>\n"
    )
}

fn class(c: &str) -> String {
    format!("<classifier>{c}</classifier>")
}

fn kind(t: &str) -> String {
    format!("<type>{t}</type>")
}

fn parent() -> String {
    "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>".into()
}

fn profiles(all: &[&str]) -> String {
    let all = all.iter().enumerate();
    let all: String = all
        .map(|(i, p)| profile(&format!("x{i}"), &format!("{ON}{p}")))
        .collect();
    format!("<profiles>{all}</profiles>")
}

/// The POM `body`, with the names of [`NAMES`].
fn alone(body: &str) -> Files<'static> {
    vec![(POM, pom("r", &format!("{}{body}", properties(NAMES))))]
}

/// The POM `body` with the parent `above`, which is here and has the names.
fn under(body: &str, above: &str) -> Files<'static> {
    poms(&[
        ("r", format!("{}{body}", parent())),
        ("p", format!("{}{above}", properties(NAMES))),
    ])
}

/// The certain versions of `org.ex:left` in the first POM: the rows, then the
/// facts.
fn certain(files: &Files<'_>) -> [Vec<String>; 2] {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), t.clone()))
        .collect();
    let out = parse_all(&owned, &[]);
    let rows = out
        .dependencies
        .iter()
        .filter(|d| out.modules[d.module.0 as usize].path.is_empty() && d.coordinate.name == LEFT);
    let rows = rows.filter_map(|d| d.constraint.as_ref().filter(|c| c.parsed));
    let mut rows: Vec<String> = rows.map(|c| c.raw.clone()).collect();
    let all = facts_of(files);
    let m = all
        .iter()
        .find(|m| m.manifest_path == POM)
        .expect("a module");
    let facts = m
        .facts
        .iter()
        .filter(|f| f.name == LEFT && f.role == Role::Direct && f.declared_at.is_some());
    let facts = facts.filter_map(|f| select_all(&m.sources, f, Slot::Declared)?.value);
    let mut facts: Vec<String> = facts.collect();
    for all in [&mut rows, &mut facts] {
        all.sort();
        all.dedup();
    }
    [rows, facts]
}

fn is(files: &Files<'_>, want: &[&str], what: &str) {
    let [rows, facts] = certain(files);
    assert_eq!(rows, want, "rows: {what}");
    assert_eq!(facts, want, "facts: {what}");
}

/// Maven 3 takes the higher version of two dependencies for one file, Maven 4
/// the one that comes last when the types and classifiers are alike.
#[test]
fn a_file_that_two_dependencies_name_has_no_certain_version() {
    for (a, b, two) in [
        (class("cc"), class("${c}"), true),
        (class("${c}"), class("cc"), true),
        (kind("zip"), kind("${t}"), true),
        (kind("test-jar"), class("tests"), true),
        (kind("${tj}"), class("tests"), true),
        (kind("java-source"), class("sources"), true),
        (kind("javadoc"), class("javadoc"), true),
        (kind("java-source"), String::new(), false),
        (kind("javadoc"), String::new(), false),
        (kind("ejb"), String::new(), true),
        (class(""), String::new(), true),
        (
            kind("zip") + &class("cc"),
            kind("${t}") + &class("${c}"),
            true,
        ),
        (class("cc"), class("dd"), false),
        (class("cc"), String::new(), false),
        (kind("zip"), String::new(), false),
        (kind("test-jar"), class("cc"), false),
        (class("dd"), class("${c}"), false),
        (kind("pom"), kind("${t}"), false),
    ] {
        let want: &[&str] = if two { &[] } else { &["1", "2"] };
        let (one, other) = (left_of("1", &a), left_of("2", &b));
        is(
            &alone(&uses(&(one.clone() + &other))),
            want,
            &format!("{a} {b}"),
        );
        is(
            &alone(&uses(&(other.clone() + &one))),
            want,
            &format!("{b} {a}"),
        );
        // The one of the parent has no row here.
        let want: &[&str] = if two { &[] } else { &["1"] };
        is(
            &under(&uses(&one), &uses(&other)),
            want,
            &format!("{a}, above {b}"),
        );
        // One version in both.
        let same = left_of("1", &b);
        is(
            &under(&uses(&one), &uses(&same)),
            &["1"],
            &format!("{a}, above {b}"),
        );
        // In a profile that can be active.
        let on = uses(&one) + &profiles(&[&uses(&other)]);
        let want: &[&str] = if two { &[] } else { &["1", "2"] };
        is(&alone(&on), want, &format!("{a}, profile {b}"));
    }
    // The type `jar` is that of an entry without one, and the child has it.
    let of = under(&uses(&left_of("1", &kind("jar"))), &uses(&left_of("2", "")));
    is(&of, &["1"], "jar");
}

/// The same for `dependencyManagement`, where only the same type is the same.
#[test]
fn an_entry_that_is_written_in_two_ways_gives_no_certain_version() {
    let of = |a: &str, b: &str, of: &str| {
        let body = manages(&left_of("1", a)) + &uses(&left_of("", of));
        certain(&under(&body, &manages(&left_of("2", b))))
    };
    let cc = class("cc");
    for (a, b, d, want) in [
        (&cc, &class("${c}"), &cc, None),
        (&class("${c}"), &cc, &cc, None),
        (&kind("zip"), &kind("${t}"), &kind("zip"), None),
        (&cc, &cc, &cc, Some("1")),
        (&cc, &class("dd"), &cc, Some("1")),
        (
            &kind("test-jar"),
            &class("tests"),
            &kind("test-jar"),
            Some("1"),
        ),
        (
            &kind("test-jar"),
            &class("tests"),
            &class("tests"),
            Some("2"),
        ),
        (&class("${c}"), &class("dd"), &cc, Some("1")),
        (&cc, &class("dd"), &class("${c}"), Some("1")),
    ] {
        let want: Vec<String> = want.iter().map(|w| (*w).to_string()).collect();
        assert_eq!(of(a, b, d), [want.clone(), want], "{a} {b} {d}");
    }
}

/// A profile can give the classifier another value, and with that make it
/// another file.
#[test]
fn a_classifier_that_a_profile_changes_makes_another_file() {
    let gate = |p: &str| profiles(&[&properties(p)]);
    let two = left_of("1", &class("${c}")) + &left_of("2", &class("dd"));
    is(&alone(&(uses(&two) + &gate("<c>dd</c>"))), &[], "both");
    is(
        &alone(&(uses(&two) + &gate("<c>cc</c>"))),
        &["1", "2"],
        "the same",
    );
    let managed = manages(&(left_of("1", &class("${c}")) + &left_of("2", &class("dd"))));
    let used = uses(&left_of("", &class("dd")));
    let of = managed + &used + &gate("<c>dd</c>");
    assert_eq!(certain(&alone(&of))[0], [""; 0], "managed");
}

/// What names a dependency can be written in another way in a parent that is
/// not here.
#[test]
fn a_parent_that_is_not_here_can_have_the_same_file() {
    for (of, want) in [
        (class("cc"), true),
        (class("${c}"), false),
        (kind("${t}"), false),
    ] {
        let want: &[&str] = if want { &["1"] } else { &[] };
        let body = format!("{AWAY}{}", uses(&left_of("1", &of)));
        is(&alone(&body), want, &of);
        let managed = manages(&left_of("1", &of)) + &uses(&left_of("", &of));
        is(&alone(&format!("{AWAY}{managed}")), want, &of);
    }
}

/// The plugin `{g}:plug` with the dependencies `all`, or what else it has.
fn plugin(g: &str, all: &str) -> String {
    format!(
        "<plugin><groupId>{g}</groupId><artifactId>plug</artifactId><version>1</version>{all}</plugin>"
    )
}

/// One with `org.ex:left` in each of these versions.
fn with_left(versions: &[&str]) -> String {
    let all: String = versions.iter().map(|v| left_of(v, "")).collect();
    plugin("com.pl", &uses(&all))
}

fn paths(all: &[(&str, &str)]) -> String {
    let one = |(a, v): &(&str, &str)| {
        format!(
            "<path><groupId>org.ex</groupId><artifactId>{a}</artifactId><version>{v}</version></path>\n"
        )
    };
    let all: String = all.iter().map(one).collect();
    plugin(
        "com.pl",
        &format!(
            "<configuration><annotationProcessorPaths>{all}</annotationProcessorPaths></configuration>"
        ),
    )
}

fn runs(plugins: &str) -> String {
    format!("<build><plugins>{plugins}</plugins></build>")
}

fn both_lists(managed: &str, plugins: &str) -> String {
    format!(
        "<build><pluginManagement><plugins>{managed}</plugins></pluginManagement><plugins>{plugins}</plugins></build>"
    )
}

/// Maven 3 makes one plugin of two, with the last version of a dependency.
/// Maven 4 takes no such POM.
#[test]
fn a_dependency_of_a_plugin_that_is_there_twice_is_not_certain() {
    let one = with_left(&["1"]);
    let two = with_left(&["2"]);
    let bare = plugin("com.pl", "");
    let other = plugin("com.other", &uses(&left_of("2", "")));
    let computed = plugin("${h}", &uses(&left_of("2", "")));
    for (what, files, want) in [
        ("once", alone(&runs(&one)), &["1"][..]),
        ("twice", alone(&runs(&(one.clone() + &two))), &[]),
        ("the same", alone(&runs(&(one.clone() + &one))), &["1"]),
        ("one has none", alone(&runs(&(one.clone() + &bare))), &["1"]),
        ("in one list", alone(&runs(&with_left(&["1", "2"]))), &[]),
        (
            "another plugin",
            alone(&runs(&(one.clone() + &other))),
            &["1", "2"],
        ),
        ("two names", alone(&runs(&(one.clone() + &computed))), &[]),
        // `<plugins>` stands above `<pluginManagement>`.
        ("managed", alone(&both_lists(&two, &one)), &["1"]),
        ("managed, not here", alone(&both_lists(&one, &bare)), &["1"]),
        (
            "managed twice",
            alone(&both_lists(&(one.clone() + &two), &bare)),
            &[],
        ),
        ("a child", under(&runs(&one), &runs(&two)), &["1"]),
        (
            "above by another name",
            under(&runs(&one), &runs(&computed)),
            &[],
        ),
        (
            "managed, above",
            under(&both_lists(&one, ""), &runs(&two)),
            &[],
        ),
        (
            "two names, above",
            under(&both_lists(&two, &one), &runs(&plugin("${h}", ""))),
            &[],
        ),
        (
            "one name, above",
            under(&both_lists(&two, &one), &runs(&bare)),
            &["1"],
        ),
        (
            "above managed",
            under(&runs(&one), &both_lists(&two, "")),
            &["1"],
        ),
        (
            "both managed",
            under(&both_lists(&one, ""), &both_lists(&two, "")),
            &["1"],
        ),
        // A profile replaces it.
        (
            "profile",
            alone(&(runs(&one) + &profiles(&[&runs(&two)]))),
            &["2"],
        ),
        (
            "profile, managed",
            alone(&(runs(&one) + &profiles(&[&both_lists(&two, "")]))),
            &["1"],
        ),
        (
            "profile alike",
            alone(&(runs(&one) + &profiles(&[&runs(&one)]))),
            &["1"],
        ),
        (
            "two profiles",
            alone(&profiles(&[&runs(&one), &runs(&two)])),
            &["2"],
        ),
        (
            "above, in a profile",
            under(&runs(&one), &profiles(&[&runs(&computed)])),
            &[],
        ),
        // What is not here.
        ("away", alone(&format!("{AWAY}{}", runs(&one))), &["1"]),
        (
            "away, computed",
            alone(&format!("{AWAY}{}", runs(&computed))),
            &[],
        ),
        (
            "away, managed",
            alone(&format!("{AWAY}{}", both_lists(&one, ""))),
            &[],
        ),
    ] {
        is(&files, want, what);
    }
    let two_there = one.clone() + &two;
    is(
        &alone(&profiles(&[&runs(&two_there)])),
        &[],
        "twice in a profile",
    );
    // One that only `-P` makes active counts for nothing else.
    let off = |b: &str| format!("<profiles>{}</profiles>", profile("off", b));
    let of = alone(&(runs(&one) + &off(&runs(&two))));
    is(&of, &["1", "2"], "a profile of -P");
    let of = under(&runs(&one), &off(&runs(&computed)));
    is(&of, &["1"], "a profile of -P above");
    let other = format!(
        "<profiles>{}</profiles>",
        profile("other", &runs(&computed))
    );
    let of = under(&off(&runs(&one)), &other);
    is(&of, &["1"], "two profiles of -P");
}

/// A dependency of a plugin is a file like others, and its name can be
/// written in two ways.
#[test]
fn the_file_of_a_dependency_of_a_plugin_counts() {
    let of = |a: &str, b: &str| {
        let all = left_of("1", a) + &left_of("2", b);
        alone(&runs(&plugin("com.pl", &uses(&all))))
    };
    is(&of(&class("cc"), &class("dd")), &["1", "2"], "classifiers");
    is(&of(&class("cc"), &class("${c}")), &[], "a property");
    is(&of(&kind("test-jar"), &class("tests")), &[], "a type");
    is(&of(&kind("ejb-client"), &class("client")), &[], "another");
    is(&of(&kind("ejb-client"), ""), &["1", "2"], "the main jar");
    // `${q}` is written alike, and Maven 3 can leave both.
    let q = |v: &str| {
        let d = left_of(v, "").replace("org.ex", "${q}");
        plugin("com.pl", &uses(&d))
    };
    is(&under(&runs(&q("1")), &runs(&q("2"))), &["1"], "alike");
    is(
        &under(&runs(&q("1")), &both_lists(&q("2"), "")),
        &[],
        "alike, managed",
    );
    let plain = plugin("com.pl", &uses(&left_of("1", "")));
    is(
        &under(&runs(&plain), &runs(&q("2"))),
        &[],
        "another way above",
    );
    is(
        &under(&runs(&plain), &runs(&q("1"))),
        &["1"],
        "the same above",
    );
    // A name that is not known can be this one.
    let none = left_of("2", "").replace("org.ex", "org.${none}");
    let all = left_of("1", "") + &none;
    let of = alone(&runs(&plugin("com.pl", &uses(&all))));
    is(&of, &[], "not known");
    // Too many of them are not compared.
    let far = |n: usize| {
        let none = |i: usize| left_of("2", "").replace("org.ex", &format!("y{i}.${{none}}"));
        let all: String = (0..n).map(none).collect();
        let all = left_of("1", "") + &all;
        alone(&runs(&plugin("com.pl", &uses(&all))))
    };
    is(&far(20), &["1"], "some");
    is(&far(40), &[], "many");
}

/// Of two lists of annotation processors one counts, as a whole.
#[test]
fn an_annotation_processor_is_one_of_a_list() {
    let left = paths(&[("left", "1")]);
    let right = paths(&[("right", "2")]);
    for (what, files, want) in [
        ("once", alone(&runs(&left)), &["1"][..]),
        (
            "two in one",
            alone(&runs(&paths(&[("left", "1"), ("right", "2")]))),
            &["1"],
        ),
        (
            "twice",
            alone(&runs(&(left.clone() + &paths(&[("right", "2")])))),
            &[],
        ),
        ("twice alike", alone(&runs(&(left.clone() + &left))), &["1"]),
        (
            "managed",
            alone(&both_lists(&left, &paths(&[("right", "2")]))),
            &[],
        ),
        ("managed, alike", alone(&both_lists(&left, &left)), &["1"]),
        (
            "a child",
            under(&runs(&left), &runs(&paths(&[("right", "2")]))),
            &["1"],
        ),
        (
            "managed, above",
            under(&both_lists(&left, ""), &runs(&paths(&[("right", "2")]))),
            &[],
        ),
        // Named in two ways, each has what is managed before they are one.
        (
            "two names",
            alone(&both_lists(&right, &(left.clone() + &plugin("${h}", "")))),
            &[],
        ),
        (
            "a dependency",
            alone(&runs(&(left.clone() + &with_left(&["2"])))),
            &["1", "2"],
        ),
    ] {
        is(&files, want, what);
    }
    // The name of one is in the parent, which is not here.
    let two = left.clone() + &plugin("com.${none}", "");
    is(
        &alone(&both_lists(&right, &two)),
        &[],
        "a name that is not known",
    );
    let two = left.clone() + &plugin("com.x${none}", "");
    is(
        &alone(&both_lists(&right, &two)),
        &["1"],
        "a name of another one",
    );
    // A long list is one.
    let long: Vec<(String, String)> = (0..40).map(|i| (format!("y{i}"), "1".into())).collect();
    let mut long: Vec<(&str, &str)> = long.iter().map(|(a, v)| (&**a, &**v)).collect();
    long.push(("left", "1"));
    is(&alone(&runs(&paths(&long))), &["1"], "long");
}

#[test]
fn an_extension_that_is_there_twice_is_not_certain() {
    let ext = |v: &[&str]| {
        let all: String = v.iter().map(|v| left_of(v, "")).collect();
        let all = all.replace("dependency>", "extension>");
        format!("<build><extensions>{all}</extensions></build>")
    };
    is(&alone(&ext(&["1"])), &["1"], "once");
    is(&alone(&ext(&["1", "2"])), &[], "twice");
    is(&under(&ext(&["1"]), &ext(&["2"])), &["1"], "a child");
}

/// Many of them are compared with few, and then none is certain.
#[test]
fn the_dependencies_of_plugins_take_work_like_their_number() {
    let many = |n: usize, v: &str| runs(&(with_left(&["1"]).repeat(n) + &with_left(&[v])));
    is(&alone(&many(20, "2")), &[], "one other");
    is(&alone(&many(20, "1")), &["1"], "alike");
    let far = runs(&(with_left(&["1"]).repeat(50) + &with_left(&["2"])));
    is(&alone(&far), &[], "too many");
    let work = |n: usize| {
        let of = |i: usize| left_of("1", &class(&format!("c{}", i % 7)));
        let all: String = (0..n).map(of).collect();
        let loose: String = (0..n).map(|i| of(i).replace("left", "l${none}")).collect();
        let files = alone(&runs(
            &(plugin("com.pl", &uses(&(all + &loose))) + &with_left(&["1"])),
        ));
        steps_of(|| {
            certain(&files);
        })
    };
    let w = [200, 400, 800].map(work);
    assert!(w.windows(2).all(|w| w[1] <= 3 * w[0]), "{w:?}");
}

/// The version of a build plugin, and its name in two POMs.
#[test]
fn a_plugin_has_the_version_of_the_nearest_plugins() {
    let p = |g: &str, v: &str| {
        let d = left_of(v, "").replace("org.ex", g);
        d.replace("dependency>", "plugin>")
    };
    let of = |files: &Files<'_>| fact(files, POM, LEFT);
    let managed = |all: &str| both_lists(all, &p("org.ex", ""));
    // The `<plugins>` of a parent stands above every `<pluginManagement>`.
    assert_eq!(
        of(&alone(&managed(&p("org.ex", "1")))).as_deref(),
        Some("1")
    );
    let above = |all: &str| of(&under(&managed(&p("org.ex", "1")), all));
    assert_eq!(above("").as_deref(), Some("1"));
    assert_eq!(above(&runs(&p("org.ex", ""))).as_deref(), Some("1"));
    assert_eq!(above(&runs(&p("org.ex", "2"))), None);
    assert_eq!(above(&profiles(&[&runs(&p("org.ex", "2"))])), None);
    assert_eq!(
        above(&both_lists(&p("org.ex", "2"), "")).as_deref(),
        Some("1")
    );
    let away = format!("{AWAY}{}", managed(&p("org.ex", "1")));
    assert_eq!(of(&alone(&away)), None);
    // One that is written in another way.
    let own = runs(&p("org.ex", "1"));
    for (up, want) in [
        (runs(&p("org.ex", "2")), Some("1")),
        (runs(&p("${q}", "2")), None),
        (runs(&p("${q}", "1")), Some("1")),
        (runs(&p("${q}", "")), None),
        (both_lists(&p("${q}", "2"), ""), Some("1")),
    ] {
        assert_eq!(both(&under(&own, &up), POM).as_deref(), want, "{up}");
    }
    for (second, want) in [("", None), ("1", Some("1")), ("2", None)] {
        let two = p("org.ex", "1") + &p("${q}", second);
        assert_eq!(both(&alone(&runs(&two)), POM).as_deref(), want, "{second}");
    }
    // Too many of them are not compared.
    let far = |n: usize| {
        let one = |i: usize| p(&format!("org.${{none}}y{i}"), "2");
        let all: String = (0..n).map(one).collect();
        both(&alone(&runs(&(p("org.ex", "1") + &all))), POM)
    };
    assert_eq!(far(20).as_deref(), Some("1"));
    assert_eq!(far(40), None);
    // Of two in one list, the last counts, also with none.
    let two = p("org.ex", "1") + &p("org.ex", "");
    assert_eq!(both(&alone(&runs(&two)), POM), None);
    // One whose name is not known can be this one.
    let loose = p("org.ex", "1") + &p("org.${none}", "2");
    assert_eq!(both(&alone(&runs(&loose)), POM), None);
}

/// A dependency has no version of an entry that has none, and what stands
/// behind that gives it none either: Maven does not build it.
#[test]
fn an_entry_without_a_version_hides_what_is_behind_it() {
    let (none, one) = (left_of("", ""), left_of("1", ""));
    let used = uses(&none);
    let bom = |r: &str, p: &str| {
        poms(&[
            ("r", format!("{}{r}{used}", parent())),
            ("p", p.to_string()),
            ("b1", manages(&one)),
            ("b2", manages(&none)),
        ])
    };
    let on = |all: &str| profiles(&[&manages(all)]);
    for (what, files, want) in [
        (
            "above",
            under(&(manages(&none) + &used), &manages(&one)),
            None,
        ),
        (
            "a child has one",
            under(&(manages(&one) + &used), &manages(&none)),
            Some("1"),
        ),
        (
            "a BOM",
            bom(&manages(&(none.clone() + &import("b1"))), ""),
            None,
        ),
        (
            "a BOM above",
            bom(&manages(&none), &manages(&import("b1"))),
            None,
        ),
        (
            "a BOM below",
            bom(&manages(&import("b1")), &manages(&none)),
            None,
        ),
        (
            "a BOM without one",
            bom(&manages(&import("b2")), &manages(&import("b1"))),
            None,
        ),
        (
            "a BOM with one",
            bom(&manages(&import("b1")), &manages(&import("b2"))),
            Some("1"),
        ),
        (
            "profile",
            alone(&(manages(&one) + &used + &on(&none))),
            None,
        ),
        (
            "profile alone",
            under(&(used.clone() + &on(&none)), &manages(&one)),
            None,
        ),
        (
            "profile above",
            under(&used, &(manages(&one) + &on(&none))),
            None,
        ),
        (
            "child above profile",
            under(&(manages(&one) + &used), &on(&none)),
            Some("1"),
        ),
        (
            "profile with one",
            alone(&(manages(&one) + &used + &on(&one))),
            Some("1"),
        ),
        (
            "twice",
            alone(&(manages(&(one.clone() + &none)) + &used)),
            None,
        ),
        (
            "another type",
            alone(&(manages(&(one.clone() + &left_of("", &class("cc")))) + &used)),
            Some("1"),
        ),
        // Its own version stands above all.
        ("own", alone(&(manages(&none) + &uses(&one))), Some("1")),
    ] {
        assert_eq!(both(&files, POM).as_deref(), want, "{what}");
    }
    // Without one the row has no version at all, not one in doubt.
    let of = |files: &Files<'_>| {
        let all: Vec<_> = files
            .iter()
            .map(|(p, t)| ((*p).to_string(), t.clone()))
            .collect();
        let out = parse_all(&all, &[]);
        let row = out.dependencies.iter().find(|d| d.coordinate.name == LEFT);
        row.expect("a row")
            .constraint
            .as_ref()
            .map(|c| c.raw.clone())
    };
    assert_eq!(of(&under(&(manages(&none) + &used), &manages(&one))), None);
    let kept = alone(&(manages(&one) + &used + &on(&none)));
    assert_eq!(of(&kept).as_deref(), Some("1"));
    // A dependency of the profile that has the entry.
    let inner = |more: &str| {
        let own = manages(&none) + &used;
        let files = alone(&(manages(&one) + &profiles(&[&own, more])));
        row(&files, POM, LEFT)
    };
    assert_eq!(inner(""), None);
    assert_eq!(inner(&manages(&one)), None);
    // A later profile can have the one without a version.
    let first = manages(&one) + &used;
    let two = |second: &str| row(&alone(&profiles(&[&first, second])), POM, LEFT);
    assert_eq!(two("").as_deref(), Some("1"));
    assert_eq!(two(&manages(&one)).as_deref(), Some("1"));
    assert_eq!(two(&manages(&none)), None);
}

/// An entry of the profile and one of the POM, written in two ways.
#[test]
fn a_profile_can_write_an_entry_in_another_way_than_its_pom() {
    let q = left_of("2", "").replace("org.ex", "${q}");
    let inner = manages(&left_of("1", "")) + &uses(&left_of("", ""));
    let of = |main: &str| row(&alone(&(manages(main) + &profiles(&[&inner]))), POM, LEFT);
    assert_eq!(of(&left_of("2", "")).as_deref(), Some("1"));
    assert_eq!(of(&q), None);
}

/// What a module inherits can be written in two other ways below it.
#[test]
fn an_inherited_dependency_can_be_one_of_a_profile_here() {
    let q = |v: &str, l: &str| {
        let d = left_of(v, "").replace("org.ex", "${q}");
        d.replace(">left<", &format!(">{l}<"))
    };
    let of = |own: &str| fact(&under(own, &uses(&left_of("3", ""))), POM, LEFT);
    assert_eq!(of("").as_deref(), Some("3"));
    let two = uses(&(q("4", "left") + &q("5", "le${none}").replace("le${none}", "l${e}")));
    let names = properties("<e>eft</e>");
    assert_eq!(of(&(names + &profiles(&[&two]))), None);
}

/// A `test-jar` with an empty classifier is the main jar for every version of
/// Maven. Maven 4 takes it for the same entry as one without a classifier.
#[test]
fn an_empty_classifier_takes_the_place_of_the_one_of_a_type() {
    for (a, b, two) in [
        (kind("test-jar") + &class(""), String::new(), true),
        (kind("test-jar") + &class(""), class(""), true),
        (kind("ejb-client") + &class(""), String::new(), true),
        (kind("${tj}") + &class(""), String::new(), true),
        (kind("test-jar") + &class(""), kind("test-jar"), true),
        (kind("test-jar") + &class(""), class("cc"), false),
        (kind("test-jar") + &class(""), kind("zip"), false),
        (kind("test-jar"), String::new(), false),
        (kind("zip") + &class(""), String::new(), false),
    ] {
        let want: &[&str] = if two { &[] } else { &["1", "2"] };
        for (x, y) in [(&a, &b), (&b, &a)] {
            let (one, other) = (left_of("1", x), left_of("2", y));
            let what = format!("{x} {y}");
            is(&alone(&uses(&(one.clone() + &other))), want, &what);
            // What a plugin has.
            let all = plugin("com.pl", &uses(&(one.clone() + &other)));
            is(&alone(&runs(&all)), want, &format!("plugin {what}"));
            // The other one is in a parent.
            let want: &[&str] = if two { &[] } else { &["1"] };
            is(
                &under(&uses(&one), &uses(&other)),
                want,
                &format!("parent {what}"),
            );
        }
    }
}
