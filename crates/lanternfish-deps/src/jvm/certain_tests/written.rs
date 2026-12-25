//! Maven: names that a chain writes in two ways, and BOMs that replace each
//! other.
//!
//! What is right was measured with Maven 3.9 and 4.

use super::*;

/// The dependency `{g}:{a}` with the version `v`, if any.
fn dep(g: &str, a: &str, v: &str) -> String {
    let v = match v {
        "" => String::new(),
        v => format!("<version>{v}</version>"),
    };
    format!("<dependency><groupId>{g}</groupId><artifactId>{a}</artifactId>{v}</dependency>")
}

fn parent(id: &str) -> String {
    format!(
        "<parent><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version></parent>"
    )
}

const Q: &str = "<q>org.ex</q><l>left</l>";

/// A parent that is not here can declare the same package and write its name
/// out. Then both are left. Maven 3.8 and 3.9 take the higher version, in
/// whatever order, scope and POM they are, and Maven 4 the last one, which is
/// that of the parent furthest up.
#[test]
fn a_dependency_with_a_property_in_its_name_needs_its_parents() {
    let of = |above: &str, d: &str| {
        let body = format!("{above}{}{}", properties(Q), uses(d));
        both(&vec![(POM, pom("r", &body))], POM)
    };
    for (g, a) in [
        ("${q}", "left"),
        ("org.ex", "${l}"),
        ("org.${none}", "left"),
        ("${q}", "le${none}"),
    ] {
        let known = !format!("{g}{a}").contains("none");
        if known {
            assert_eq!(of("", &dep(g, a, "1")).as_deref(), Some("1"), "{g}:{a}");
            assert_eq!(of(AWAY, &dep(g, a, "1")), None, "{g}:{a}");
        }
    }
    // A plain name is replaced only by one that is written with a property,
    // and nothing says that the parent does so.
    let plain = dep("org.ex", "left", "1");
    assert_eq!(of(AWAY, &plain).as_deref(), Some("1"));
    // Without a version, that which is managed here.
    let managed = manages(&version("1"));
    let bare = dep("${q}", "left", "");
    assert_eq!(of(&managed, &bare).as_deref(), Some("1"));
    assert_eq!(of(&format!("{AWAY}{managed}"), &bare), None);
    // The parent further up is not here.
    let files = |p: &str| {
        poms(&[
            (
                "r",
                format!(
                    "{}{}{}",
                    parent("p"),
                    properties(Q),
                    uses(&dep("${q}", "left", "1"))
                ),
            ),
            ("p", p.to_string()),
        ])
    };
    assert_eq!(both(&files(""), POM).as_deref(), Some("1"));
    assert_eq!(both(&files(AWAY), POM), None);
}

/// A dependency whose name is not known can be one for each package that its
/// name fits.
#[test]
fn a_dependency_without_a_known_name_can_be_another_one() {
    let of = |other: &str| {
        let body = uses(&format!("{other}{}", version("2")));
        both(&vec![(POM, pom("r", &body))], POM)
    };
    for (g, a, v, want) in [
        ("${none}", "left", "1", None),
        ("${none}", "left", "2", Some("2")),
        ("${none}", "right", "1", Some("2")),
        ("org.${none}", "left", "1", None),
        ("com.${none}", "left", "1", Some("2")),
        ("org.ex", "l${none}t", "1", None),
        ("org.ex", "l${none}x", "1", Some("2")),
        ("org.ex", "${none}ef${none}", "1", None),
        ("org.ex", "${none}xf${none}", "1", Some("2")),
        ("org.ex", "left${none}", "", None),
    ] {
        assert_eq!(of(&dep(g, a, v)).as_deref(), want, "{g}:{a}:{v}");
    }
    // Only so many are compared.
    let many = |n: usize| {
        let all: String = (0..n)
            .map(|i| dep("${none}", &format!("x{i}"), "1"))
            .collect();
        of(&all)
    };
    assert_eq!(many(32).as_deref(), Some("2"));
    assert_eq!(many(33), None);
}

/// A POM nearer to the module replaces the import of a BOM by another version
/// of it, and leaves one with a classifier beside it. (Only the facts tell
/// these apart.)
#[test]
fn a_nearer_import_replaces_the_same_bom_further_up() {
    let of = |mine: &str, theirs: &str| {
        let r = format!("{}{}{}", parent("p"), manages(mine), uses(&left("")));
        let files = poms(&[
            ("r", r),
            ("p", manages(theirs)),
            ("b1", manages(&version("2"))),
            ("b2", manages(&version("3"))),
            ("b3", String::new()),
        ]);
        fact(&files, POM, LEFT)
    };
    assert_eq!(of(&import("b1"), &import("b2")).as_deref(), Some("2"));
    assert_eq!(of(&import("b2"), &import("b1")).as_deref(), Some("3"));
    // The parent has another version of the BOM, which is not here. It is not
    // looked for.
    let other = import("b1").replace("<version>1<", "<version>9<");
    assert_eq!(of(&import("b1"), &other).as_deref(), Some("2"));
    assert_eq!(of(&other, &import("b1")), None);
    // With a classifier it is another one, and stands above what comes later.
    let class = other.replace(
        "<type>pom</type>",
        "<type>pom</type><classifier>x</classifier>",
    );
    let later = class + &import("b2");
    assert_eq!(of("", &later), None);
    assert_eq!(of(&import("b1"), &later).as_deref(), Some("2"));
    // So it is not replaced by one without, as the same one is.
    let same = import("b3").replace("<version>1<", "<version>9<");
    let class = same.replace(
        "<type>pom</type>",
        "<type>pom</type><classifier>x</classifier>",
    );
    let under_b3 = |theirs: &str| of(&import("b3"), &(theirs.to_string() + &import("b2")));
    assert_eq!(under_b3(&same).as_deref(), Some("3"));
    assert_eq!(under_b3(&class), None);
}

/// A chain of parents that is too long, or goes round, has more above it than
/// is read.
#[test]
fn a_chain_that_is_not_read_to_its_end_leaves_a_computed_name_open() {
    let chain = |n: usize, end: &str| {
        let mut files = vec![(
            "pom.xml".to_string(),
            pom(
                "r",
                &format!(
                    "{}{}{}",
                    parent("p0"),
                    properties(Q),
                    uses(&dep("${q}", "left", "1"))
                ),
            ),
        )];
        for i in 0..n {
            let up = match i + 1 == n {
                true => end.to_string(),
                false => parent(&format!("p{}", i + 1)),
            };
            files.push((format!("p{i}/pom.xml"), pom(&format!("p{i}"), &up)));
        }
        let out = parse_all(&files, &[]);
        let row = out.dependencies.iter().find(|d| {
            let m = &out.modules[d.module.0 as usize];
            m.path.is_empty() && d.coordinate.name == LEFT
        });
        let row = row.expect("a row").constraint.clone().expect("a version");
        let refs: Vec<(&'static str, String)> = files
            .into_iter()
            .map(|(p, t)| (&*Box::leak(p.into_boxed_str()), t))
            .collect();
        let of = fact(&refs, POM, LEFT);
        assert_eq!(of.is_some(), row.parsed, "{n} {end}");
        of
    };
    let max = Limits::DEFAULT.max_indirection;
    assert_eq!(chain(2, "").as_deref(), Some("1"));
    assert_eq!(chain(max, "").as_deref(), Some("1"));
    assert_eq!(chain(max + 2, ""), None);
    // `p0` is the parent of `p1`, too.
    assert_eq!(chain(2, &parent("p0")), None);
}

/// What a name with a property in it can stand for.
#[test]
fn a_name_fits_by_its_plain_parts() {
    use crate::jvm::can_stand_for;
    for (s, of, want) in [
        ("a", "a", true),
        ("a", "ab", false),
        ("${x}", "", true),
        ("${x}", "a", true),
        ("a${x}", "ab", true),
        ("a${x}", "b", false),
        ("${x}b", "ab", true),
        ("${x}b", "ba", false),
        ("a${x}a", "a", false),
        ("a${x}b${y}c", "a1b2c", true),
        ("a${x}b${y}c", "a1c", false),
        ("a${x}b${y}b", "ab", false),
        ("a${x", "a1", true),
    ] {
        assert_eq!(can_stand_for(s, of), want, "{s} {of}");
    }
}

/// Of a build plugin that a POM has twice, the last version counts for Maven
/// 4, and Maven 3.9 runs both when the names are written in two ways.
#[test]
fn a_plugin_that_is_there_twice_has_no_certain_version() {
    let plugin = |g: &str, v: &str| {
        dep(g, "left", v)
            .replace("<dependency>", "<plugin>")
            .replace("</dependency>", "</plugin>")
    };
    let of = |all: &str, more: &str| {
        let body = format!(
            "{}<build><plugins>{all}</plugins></build>{more}",
            properties(Q)
        );
        both(&vec![(POM, pom("r", &body))], POM)
    };
    let one = plugin("org.ex", "1");
    let on = |v: &str| {
        let build = format!(
            "{ON}<build><plugins>{}</plugins></build>",
            plugin("org.ex", v)
        );
        format!("<profiles>{}</profiles>", profile("p", &build))
    };
    assert_eq!(of(&one, "").as_deref(), Some("1"));
    assert_eq!(of(&(one.clone() + &plugin("org.ex", "2")), ""), None);
    assert_eq!(
        row(
            &vec![(
                POM,
                pom(
                    "r",
                    &format!(
                        "{}<build><plugins>{one}{}</plugins></build>",
                        properties(Q),
                        plugin("${q}", "2")
                    )
                )
            )],
            POM,
            LEFT,
        ),
        None
    );
    let same = one.clone() + &plugin("org.ex", "1");
    assert_eq!(of(&same, "").as_deref(), Some("1"));
    assert_eq!(of(&one, &on("2")), None);
    assert_eq!(of(&one, &on("1")).as_deref(), Some("1"));
    let bare = |more: &str| {
        let body = format!("<build><plugins>{one}</plugins></build>{more}");
        row(&vec![(POM, pom("r", &body))], POM, LEFT)
    };
    assert_eq!(bare(&on("")).as_deref(), Some("1"));
}
