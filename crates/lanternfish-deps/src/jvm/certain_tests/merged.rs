//! Maven: what the POMs of a chain and the BOMs give one package in more than
//! one way.

use super::*;
use crate::work::steps_of;

/// The entry of a package that is written as `g:a`, with `more`.
fn entry(g: &str, a: &str, v: &str, more: &str) -> String {
    format!(
        "<dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>{v}</version>{more}</dependency>"
    )
}

/// [`LEFT`] in the version `v`, by a property.
fn short(v: &str) -> String {
    entry("${ga}", "left", v, "")
}

fn profiles(all: &str) -> String {
    format!("<profiles>{all}</profiles>")
}

/// The profile `id`, which is active when `on`.
fn gated(id: &str, on: bool, body: &str) -> String {
    let on = if on { ON } else { "" };
    profiles(&profile(id, &format!("{on}{body}")))
}

/// What the POM `a` with the parent `r` has, where `ga` is `org.ex`; `b1`
/// manages another package, or `bom`.
fn under(root: &str, a: &str, bom: &str) -> Option<String> {
    let other = manages(&entry("org.ex", "right", "1", ""));
    let bom = if bom.is_empty() { &other } else { bom };
    let files = vec![
        (POM, pom("r", &(properties("<ga>org.ex</ga>") + root))),
        ("a/pom.xml", child("a", "1", a)),
        ("b1/pom.xml", pom("b1", bom)),
    ];
    both(&files, "a/pom.xml")
}

/// Maven 3.9 has the version of the parent for the first of these, when a BOM
/// is imported.
#[test]
fn a_profile_of_a_parent_can_manage_what_a_child_writes_in_another_way() {
    let own = |v: &str| manages(&(short(v) + &import("b1"))) + &uses(&left(""));
    let root = |on: bool, v: &str| gated("p", on, &manages(&version(v)));
    assert_eq!(under(&root(true, "2"), &own("8"), ""), None);
    assert_eq!(
        under(&root(false, "2"), &own("8"), "").as_deref(),
        Some("8")
    );
    assert_eq!(under(&root(true, "8"), &own("8"), "").as_deref(), Some("8"));
    // The same in the profile of the child, and in the BOM.
    let mine = format!("{}{}", own("8"), gated("p", true, &manages(&version("2"))));
    assert_eq!(under("", &mine, ""), None);
    let bom = format!(
        "{}{}{}",
        properties("<ga>org.ex</ga>"),
        manages(&short("8")),
        gated("p", true, &manages(&version("2")))
    );
    let from_bom = manages(&import("b1")) + &uses(&left(""));
    assert_eq!(under("", &from_bom, &bom), None);
    // What is written alike replaces the same further up, in any version.
    let same = manages(&(version("8") + &short("8")));
    let above = manages(&(version("2") + &short("3")));
    assert_eq!(
        under(&above, &(same + &uses(&left(""))), "").as_deref(),
        Some("8")
    );
}

/// Only entries of one type are for one package.
#[test]
fn a_name_that_is_written_in_two_ways_has_one_type() {
    let jar = "<type>test-jar</type>";
    let long = |v: &str| manages(&entry("org.ex", "left", v, jar));
    let of = |more: &str| {
        let own = entry("${ga}", "left", "8", jar);
        manages(&own) + &uses(&left(more))
    };
    assert_eq!(under(&long("2"), &of(jar), ""), None);
    assert_eq!(under(&long("8"), &of(jar), "").as_deref(), Some("8"));
    let plain = manages(&(version("5") + &entry("${ga}", "left", "8", jar)));
    let uses = uses(&left(""));
    assert_eq!(
        under("", &(plain.clone() + &uses), "").as_deref(),
        Some("5")
    );
    assert_eq!(
        under(&long("2"), &(plain + &uses), "").as_deref(),
        Some("5")
    );
}

/// A parent outside of the repository can manage the same package, and only
/// an entry with a property in its name does not stand above that for sure.
#[test]
fn a_parent_that_is_not_here_can_manage_what_has_a_computed_name() {
    let ga = properties("<ga>org.ex</ga>");
    let one = |more: &str, all: &str| {
        let body = format!("{ga}{more}{}{}", manages(all), uses(&left("")));
        both(&[(POM, pom("r", &body))].to_vec(), POM)
    };
    assert_eq!(one("", &short("8")).as_deref(), Some("8"));
    assert_eq!(one(AWAY, &short("8")), None);
    assert_eq!(one(AWAY, &version("8")).as_deref(), Some("8"));
    // Another one with such a name changes nothing.
    let right = entry("${ga}", "right", "3", "");
    assert_eq!(one(AWAY, &(version("8") + &right)).as_deref(), Some("8"));
    let half = entry("org.ex", "le${ft}", "8", "");
    let ft = properties("<ga>org.ex</ga><ft>ft</ft>");
    for (away, want) in [("", Some("8")), (AWAY, None)] {
        let body = format!("{ft}{away}{}{}", manages(&half), uses(&left("")));
        let files = vec![(POM, pom("r", &body))];
        assert_eq!(both(&files, POM).as_deref(), want, "{away}");
    }
    // The entry of the parent that is here, whose own parent is not.
    let own = uses(&left(""));
    let root = |all: String| format!("{AWAY}{}", manages(&all));
    assert_eq!(under(&root(short("8")), &own, ""), None);
    assert_eq!(under(&root(version("8")), &own, "").as_deref(), Some("8"));
    // And that of a BOM with such a parent.
    let use_bom = manages(&import("b1")) + &own;
    let bom = |all: String| format!("{ga}{AWAY}{}", manages(&all));
    assert_eq!(under("", &use_bom, &bom(short("8"))), None);
    assert_eq!(
        under("", &use_bom, &bom(version("8"))).as_deref(),
        Some("8")
    );
}

/// The BOM `b2` gives 2, and one before it another version or none.
#[test]
fn a_bom_that_a_profile_imports_counts_when_that_can_be_active() {
    let run = |root: &str, own: &str, b1: &str| {
        let own = format!("{own}{}", uses(&left("")));
        let files = vec![
            (POM, pom("r", root)),
            ("a/pom.xml", child("a", "1", &own)),
            ("b1/pom.xml", pom("b1", b1)),
            ("b2/pom.xml", pom("b2", &manages(&version("2")))),
        ];
        both(&files, "a/pom.xml")
    };
    let one = manages(&version("1"));
    let by = |id: &str| gated("p", true, &manages(&import(id)));
    // The parent has the later one.
    let root = manages(&import("b2"));
    assert_eq!(run(&root, "", &one).as_deref(), Some("2"));
    assert_eq!(run(&root, &by("b1"), &one), None);
    assert_eq!(run(&root, &by("b2"), &one), None);
    assert_eq!(run(&root, &by("none"), &one), None);
    // One without the package changes nothing.
    assert_eq!(run(&root, &by("b1"), "").as_deref(), Some("2"));
    // What the POM and its parent manage stands above it.
    let direct = manages(&version("3"));
    assert_eq!(
        run(&root, &(direct + &by("b1")), &one).as_deref(),
        Some("3")
    );
    // It comes behind the imports of its own POM.
    let own = manages(&import("b2")) + &by("b1");
    assert_eq!(run("", &own, &one).as_deref(), Some("2"));
    // The BOM can have such a profile itself.
    let inner = by("b2");
    let through = manages(&(import("b1") + &version("9").replace("left", "right")));
    assert_eq!(run("", &through, &inner), None);
    // It is of the same BOM in another version, which is not here.
    let seven = import("b2").replace("<version>1<", "<version>7<");
    let own = manages(&import("b2")) + &gated("p", true, &manages(&seven));
    assert_eq!(run("", &own, ""), None);
    let above = gated("p", true, &manages(&seven));
    assert_eq!(run(&root, &above, ""), None);
    // Which one it is can hang on a profile, too.
    for (name, want) in [("<bn>b2</bn>", Some("2")), ("<bn>b1</bn>", None)] {
        let at = import("${bn}");
        let own = format!(
            "{}{}{}",
            properties("<bn>b2</bn>"),
            manages(&at),
            gated("p", true, &properties(name))
        );
        assert_eq!(run("", &own, &one).as_deref(), want, "{name}");
    }
}

/// A dependency of a profile has what the BOMs of the profile manage, which
/// come before those of a parent.
#[test]
fn a_bom_of_a_profile_counts_for_its_dependencies() {
    for (id, want) in [("b1", None), ("", Some("2"))] {
        let more = if id.is_empty() {
            String::new()
        } else {
            manages(&import(id))
        };
        let own = gated("q", false, &(more + &uses(&left(""))));
        let up =
            "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>";
        let files = poms(&[
            ("r", format!("{up}{own}")),
            ("p", manages(&import("b2"))),
            ("b1", manages(&version("1"))),
            ("b2", manages(&version("2"))),
        ]);
        assert_eq!(profile_fact(&files, "q").as_deref(), want, "{id}");
        assert_eq!(row(&files, POM, LEFT).as_deref(), want, "{id}");
    }
}

/// Of two profiles any can be the one that is active.
#[test]
fn two_profiles_can_manage_other_versions_than_a_bom() {
    let on = |id: &str, on: &str, v: &str| profile(id, &format!("{on}{}", manages(&version(v))));
    for (first, second, want) in [("2", "2", Some("2")), ("5", "2", None), ("2", "5", None)] {
        let all = profiles(&(on("p", ON, first) + &on("q", "", second)));
        let body = format!("{}{all}{}", manages(&import("b2")), uses(&left("")));
        let files = poms(&[("r", body), ("b2", manages(&version("2")))]);
        assert_eq!(row(&files, POM, LEFT).as_deref(), want, "{first} {second}");
    }
}

/// The property of a parent's profile stands below that of a child.
#[test]
fn a_child_names_what_the_profile_of_a_parent_manages() {
    let all = properties("<ga>org.ey</ga>") + &manages(&short("3"));
    let root = gated("p", true, &all);
    let own = format!(
        "{}{}{}",
        properties("<ga>org.ex</ga>"),
        manages(&import("b1")),
        uses(&left(""))
    );
    assert_eq!(under(&root, &own, &manages(&version("2"))), None);
}

/// A parent and a child can declare one package in two ways. Maven takes the
/// version of the parent here, whatever the child manages.
#[test]
fn a_dependency_that_is_written_in_two_ways_is_not_certain() {
    let managed = manages(&version("1"));
    let child = |own: &str| format!("{managed}{}", uses(own));
    let run = |root: &str, own: &str| under(&uses(root), &child(own), "");
    assert_eq!(run(&version("2"), &left("")).as_deref(), Some("1"));
    assert_eq!(run(&short("2"), &left("")), None);
    assert_eq!(run(&short("2"), &version("5")), None);
    assert_eq!(run(&short("5"), &version("5")).as_deref(), Some("5"));
    for (on, want) in [(true, None), (false, Some("1"))] {
        let root = gated("p", on, &uses(&short("2")));
        assert_eq!(under(&root, &child(&left("")), "").as_deref(), want);
    }
}

/// The version of a row without a known name is the text of the POM.
#[test]
fn a_version_with_a_property_is_not_parsed_when_the_name_is_not_known() {
    for (v, want) in [("${v1}", false), ("${v2}", false), ("7", true)] {
        let body = properties("<v1>1</v1>") + &uses(&entry("${none}", "left", v, ""));
        let out = parse_all(&[(POM.to_string(), pom("r", &body))], &[]);
        let c = out.dependencies.first().and_then(|d| d.constraint.as_ref());
        let c = c.expect("a version");
        assert_eq!((c.raw.as_str(), c.parsed), (v, want));
    }
}

/// A chain of parents that is longer than what is read, and as many BOMs.
#[test]
fn what_is_not_read_for_a_cap_can_manage_and_give_a_property() {
    let max = Limits::DEFAULT.max_indirection;
    let chain = |n: usize, body: &str| {
        let mut all: Vec<(String, String)> = (0..n)
            .map(|i| {
                let up = match i + 1 < n {
                    true => format!(
                        "<parent><groupId>g</groupId><artifactId>p{}</artifactId><version>1</version></parent>",
                        i + 1
                    ),
                    false => String::new(),
                };
                let own = if i == 0 { body } else { "" };
                (format!("p{i}/pom.xml"), pom(&format!("p{i}"), &format!("{up}{own}")))
            })
            .collect();
        all.push(("b2/pom.xml".into(), pom("b2", &manages(&version("2")))));
        all
    };
    let of = |n: usize, body: &str| {
        let all = chain(n, body);
        let files: Files<'_> = all.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        both(&files, "p0/pom.xml")
    };
    let bom = manages(&import("b2")) + &uses(&left(""));
    assert_eq!(of(max, &bom).as_deref(), Some("2"));
    assert_eq!(of(max + 2, &bom), None);
    // The same for a BOM with such a parent, and one after it.
    let after = |n: usize| {
        let mut all = chain(n, "");
        let own = manages(&(import("p0") + &import("b2"))) + &uses(&left(""));
        all.push((POM.into(), pom("r", &own)));
        let files: Files<'_> = all.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        both(&files, POM)
    };
    assert_eq!(after(max).as_deref(), Some("2"));
    assert_eq!(after(max + 2), None);
    // `${version}` is that of the POM when no property has the name.
    let own = uses(&version("${version}"));
    assert_eq!(of(max, &own).as_deref(), Some("1"));
    assert_eq!(of(max + 2, &own), None);
    // The fact says that it is the cap, and not that nothing has the name.
    let why = |n: usize| {
        let all = chain(n, &own);
        let files: Files<'_> = all.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        let all = facts_of(&files);
        let m = all.iter().find(|m| m.manifest_path == "p0/pom.xml")?;
        let f = m.facts.iter().find(|f| f.name == LEFT)?;
        select_all(&m.sources, f, Slot::Declared)?.reason
    };
    assert_eq!(why(max), None);
    assert_eq!(why(max + 2).as_deref(), Some("property_depth_cap"));

    let boms = |n: usize| {
        let all: String = (0..n).map(|i| import(&format!("c{i}"))).collect();
        let mut files = poms(&[
            ("r", manages(&(all + &import("b2"))) + &uses(&left(""))),
            ("b2", manages(&version("2"))),
        ]);
        let of = |i: usize| (format!("c{i}/pom.xml"), pom(&format!("c{i}"), ""));
        let more: Vec<(String, String)> = (0..n).map(of).collect();
        files.extend(more.iter().map(|(p, t)| (p.as_str(), t.clone())));
        both(&files, POM)
    };
    assert_eq!(boms(200).as_deref(), Some("2"));
    assert_eq!(boms(256), None);
}

/// The work grows with the size of the POMs, whatever their profiles import.
#[test]
fn the_imports_of_profiles_take_work_like_their_number() {
    // One POM with many profiles, each with an import and an entry.
    let wide = |n: usize| -> Vec<(String, String)> {
        let of = |i: usize| {
            let all = import(&format!("c{i}")) + &short(&i.to_string());
            profile(&format!("p{i}"), &format!("{ON}{}", manages(&all)))
        };
        let all: String = (0..n).map(of).collect();
        let body = properties("<ga>org.ex</ga>") + &profiles(&all) + &uses(&left(""));
        vec![(POM.to_string(), pom("r", &body))]
    };
    let work = |files: Vec<(String, String)>| {
        let of: Files<'_> = files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        steps_of(|| {
            parse_all(&files, &[]);
            facts_of(&of);
        })
    };
    let of = [50, 100, 200].map(|n| work(wide(n)));
    assert!(of.windows(2).all(|w| w[1] <= 3 * w[0]), "{of:?}");
}
