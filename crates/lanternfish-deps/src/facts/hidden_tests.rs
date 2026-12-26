//! What a caller is told of a module does not depend on the snapshots they do
//! not see: facts and module reasons, compared as a whole.

use std::collections::HashSet;

use super::serve::visible_reasons;
use super::tests::{Lcg, Spec, gradle_facts, listing, maven_snaps, module_facts};
use super::*;
use crate::query::Visible;

const MAIN: &str = "refs/heads/main";
const NEXT: &str = "refs/heads/next";

/// What a caller gets of one module: every fact in the stored order, with what
/// is selected for each slot, and the reasons.
#[derive(Debug, Clone, PartialEq)]
struct Told {
    facts: Vec<String>,
    reasons: Vec<String>,
}

impl Told {
    fn has(&self, fact: &str) -> bool {
        self.facts.iter().any(|f| f.starts_with(fact))
    }
}

/// The module `pom.xml` of `app` for who sees these places.
fn told(spec: &[Spec<'_>], sees: &dyn Fn(&str, &str) -> bool) -> Told {
    let m = module_facts(&maven_snaps(spec), "app", MAIN, "pom.xml");
    told_of(&m, spec, sees)
}

/// The same of the module `m`.
fn told_of(m: &ModuleFacts, spec: &[Spec<'_>], sees: &dyn Fn(&str, &str) -> bool) -> Told {
    let refs: HashSet<(String, String)> = spec
        .iter()
        .filter(|(r, f, _)| sees(r, f))
        .map(|(r, f, _)| ((*r).to_string(), (*f).to_string()))
        .collect();
    let mut facts = Vec::new();
    for f in &m.facts {
        for slot in [Slot::Build, Slot::Declared, Slot::Consumer] {
            let given = match slot {
                Slot::Build => select(&m.sources, f, slot, sees),
                _ => select_given(&m.sources, f, slot, sees),
            };
            if let Some(s) = given {
                let s = serde_json::to_string(&s).unwrap();
                facts.push(format!(
                    "{} {:?} {:?} {:?} {} {s}",
                    f.name,
                    f.role,
                    f.scope,
                    f.condition,
                    slot.as_str()
                ));
            }
        }
    }
    Told {
        facts,
        reasons: visible_reasons(m.reasons.clone(), &m.sources, &Visible::Refs(refs)),
    }
}

/// What who does not see the `hidden` places is told: the same with them and
/// without. No marker of the selector is in it.
fn both(spec: &[Spec<'_>], hidden: &dyn Fn(&str, &str) -> bool, of: &str) -> Told {
    let some = told(spec, &|r, f| !hidden(r, f));
    let absent: Vec<Spec<'_>> = spec
        .iter()
        .filter(|(r, f, _)| !hidden(r, f))
        .cloned()
        .collect();
    let without = told(&absent, &|_, _| true);
    assert_eq!(some, without, "hidden != absent: {of}");
    for line in some.facts.iter().chain(&some.reasons) {
        let mark = ["unless ", "given_by ", "publisher_cap", "cap_sentinel"]
            .iter()
            .find(|m| line.contains(*m));
        assert_eq!(mark, None, "{of}: {line}");
    }
    some
}

/// `g:<id>:1`. A parent is `g:<name>:1`, at `at` in the same snapshot or, for
/// an empty `at`, elsewhere.
fn pom_at(id: &str, parent: Option<(&str, &str)>, body: &str) -> String {
    let above = parent.map_or(String::new(), |(name, at)| {
        let at = match at {
            "" => "<relativePath/>".to_string(),
            at => format!("<relativePath>{at}</relativePath>"),
        };
        format!(
            "<parent><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version>{at}</parent>\n"
        )
    });
    format!(
        "<project>\n{above}<groupId>g</groupId><artifactId>{id}</artifactId><version>1</version>\n{body}\n</project>"
    )
}

fn managed(entries: &str) -> String {
    format!("<dependencyManagement><dependencies>{entries}</dependencies></dependencyManagement>\n")
}

fn entry(name: &str, rest: &str) -> String {
    format!("<dependency><groupId>x</groupId><artifactId>{name}</artifactId>{rest}</dependency>\n")
}

fn import(name: &str, version: &str) -> String {
    format!(
        "<dependency><groupId>g</groupId><artifactId>{name}</artifactId><version>{version}</version><type>pom</type><scope>import</scope></dependency>\n"
    )
}

// ------------------------------------------------- imports of a parent

/// What a BOM manages is there only with every publisher on the way to the
/// import, at whatever level of a repository's own chain of parents it stands.
#[test]
fn a_bom_that_a_foreign_parent_imports_is_there_only_with_that_parent() {
    let places = [
        ("one", MAIN),
        ("one", NEXT),
        ("two", MAIN),
        ("far", MAIN),
        ("bom", MAIN),
        ("deep", MAIN),
    ];
    let left = entry("left", "<version>1</version>");
    let deep = pom_at(
        "deep",
        None,
        &managed(&entry("deep", "<version>3</version>")),
    );
    let uses = listing(&(entry("left", "") + &entry("deep", "")));
    // `mid` is published three times. Its own parents `in` and `up` are in
    // the same repository, and the parent of that one, `far`, in another.
    for level in 0..4 {
        for nested in 0..3 {
            // The BOM imports another one itself, in its own parent, or not.
            let own = |on: bool| {
                if on {
                    import("deep", "1")
                } else {
                    String::new()
                }
            };
            let bom = pom_at(
                "bom",
                Some(("bom-in", "in/pom.xml")),
                &managed(&(left.clone() + &own(nested == 1))),
            );
            let bom_in = pom_at("bom-in", None, &managed(&own(nested == 2)));
            let at = |i: usize| match i == level {
                true => managed(&import("bom", "1")),
                false => String::new(),
            };
            let mid = pom_at("mid", Some(("in", "in/pom.xml")), &at(0));
            let within = pom_at("in", Some(("up", "../up/pom.xml")), &at(1));
            let up = pom_at("up", Some(("far", "")), &at(2));
            let far = pom_at("far", None, &at(3));
            let plain = pom_at("mid", None, "");
            let other = pom_at(
                "mid",
                None,
                &managed(&entry("left", "<version>2</version>")),
            );
            for (uses, two) in [
                ("", &mid),
                ("", &plain),
                (uses.as_str(), &mid),
                (uses.as_str(), &other),
            ] {
                let app = pom_at("app", Some(("mid", "")), uses);
                let chain = |mid| {
                    vec![
                        ("pom.xml", mid),
                        ("in/pom.xml", within.as_str()),
                        ("up/pom.xml", up.as_str()),
                    ]
                };
                let spec: Vec<Spec<'_>> = vec![
                    ("app", MAIN, vec![("pom.xml", app.as_str())]),
                    ("one", MAIN, chain(mid.as_str())),
                    ("one", NEXT, chain(mid.as_str())),
                    ("two", MAIN, chain(two.as_str())),
                    ("far", MAIN, vec![("pom.xml", far.as_str())]),
                    (
                        "bom",
                        MAIN,
                        vec![("pom.xml", bom.as_str()), ("in/pom.xml", bom_in.as_str())],
                    ),
                    ("deep", MAIN, vec![("pom.xml", deep.as_str())]),
                ];
                for hidden in 0..64usize {
                    let hide = |r: &str, f: &str| {
                        let i = places.iter().position(|p| *p == (r, f));
                        i.is_some_and(|i| (hidden >> i) & 1 == 1)
                    };
                    let of = format!("level {level}, nested {nested}, hidden {hidden:06b}");
                    let some = both(&spec, &hide, &of);
                    if hidden & 0b111 == 0b111 {
                        assert!(!some.has("x:left Managed"), "{of}: {some:#?}");
                    }
                    if hidden == 0 && uses.is_empty() {
                        assert!(some.has("x:left Managed"), "{of}: {some:#?}");
                        assert_eq!(some.has("x:deep Managed"), nested > 0, "{of}");
                    }
                }
            }
        }
    }
}

/// Which of two imports counts does not rest on a name that a hidden parent
/// gives: they are not one BOM where they are not written alike.
#[test]
fn a_hidden_parent_does_not_discard_an_import() {
    let two = managed(&(import("${n}", "9") + &import("q", "1")));
    let app = pom_at("app", Some(("p", "")), &two);
    let p = pom_at("p", None, "<properties><n>q</n></properties>");
    let q = pom_at("q", None, &managed(&entry("a", "<version>1</version>")));
    let spec: Vec<Spec<'_>> = vec![
        ("app", MAIN, vec![("pom.xml", app.as_str())]),
        ("p", MAIN, vec![("pom.xml", p.as_str())]),
        ("q", MAIN, vec![("pom.xml", q.as_str())]),
    ];
    for (hidden, reason) in [
        (true, "external_parent g:p:1"),
        (false, "external_bom g:q:9"),
    ] {
        let some = both(&spec, &|r, _| hidden && r == "p", "the name");
        let a = some.facts.iter().find(|f| f.starts_with("x:a Managed"));
        assert!(a.is_some_and(|f| f.contains(reason)), "{some:#?}");
    }
}

/// Of one BOM twice in a POM a parent decides which one counts, by whether it
/// has any management. Where that parent is in another repository the answer is
/// that it is not known, whoever sees it. In a parent between, the nearer
/// import counts, also where its version is not known.
#[test]
fn an_import_twice_is_not_decided_by_a_parent_of_another_repository() {
    let q = |v: &str, name: &str| {
        let body = managed(&entry(name, &format!("<version>{v}</version>")));
        pom_at("q", None, &body).replace(
            "<artifactId>q</artifactId><version>1</version>",
            &format!("<artifactId>q</artifactId><version>{v}</version>"),
        )
    };
    let (one, two) = (q("1", "a"), q("2", "b"));
    let other = managed(&entry("z", "<version>1</version>"));
    let value = "<properties><v>2</v></properties>";
    let near = managed(&import("q", "${v}"));
    let far = managed(&import("q", "1"));
    let app = pom_at("app", Some(("mid", "")), &near);
    let mid = pom_at("mid", Some(("p", "")), &far);
    let same = managed(&(import("q", "2") + &import("q", "1")));
    let same = pom_at("app", Some(("p", "")), &same);
    let open = managed(&(import("q", "${v}") + &import("q", "1")));
    let open = pom_at("app", Some(("p", "")), &open);
    for (app, twice) in [(&app, false), (&same, true), (&open, true)] {
        for (first, second) in [("", other.as_str()), (other.as_str(), ""), ("", "")] {
            let first = pom_at("p", None, &format!("{value}{first}"));
            let second = pom_at("p", None, &format!("{value}{second}"));
            let spec: Vec<Spec<'_>> = vec![
                ("app", MAIN, vec![("pom.xml", app.as_str())]),
                ("mid", MAIN, vec![("pom.xml", mid.as_str())]),
                ("p", MAIN, vec![("pom.xml", first.as_str())]),
                ("p", NEXT, vec![("pom.xml", second.as_str())]),
                ("q", MAIN, vec![("pom.xml", one.as_str())]),
                ("q", NEXT, vec![("pom.xml", two.as_str())]),
            ];
            for hidden in [&[][..], &[MAIN], &[NEXT], &[MAIN, NEXT]] {
                let of = format!("twice {twice}, without {hidden:?}");
                let some = both(&spec, &|r, f| r == "p" && hidden.contains(&f), &of);
                let about = |name: &str| -> Vec<&String> {
                    let of = some.facts.iter().filter(|f| f.starts_with(name));
                    of.collect()
                };
                let (a, b) = (about("x:a Managed"), about("x:b Managed"));
                if !twice {
                    assert!(a.is_empty(), "{of}: {some:#?}");
                    assert_eq!(b.is_empty(), hidden.len() == 2, "{of}: {some:#?}");
                    assert!(
                        b.iter().all(|f| f.contains("\"value\":\"2\"")),
                        "{of}: {b:?}"
                    );
                    continue;
                }
                assert!(!a.is_empty(), "{of}: {some:#?}");
                let reason = match hidden.len() {
                    2 => "external_parent g:p:1",
                    _ => "declared_twice g:q",
                };
                for f in a.iter().chain(&b) {
                    assert!(f.contains(reason), "{of}: {f}");
                }
            }
        }
    }
}

/// That too many publish a parent or a BOM is told where the module names it,
/// or a publisher that the caller sees; and nobody else learns that name.
#[test]
fn a_cap_is_told_to_who_sees_what_names_it() {
    let q = pom_at("q", None, "");
    let refs: Vec<String> = (0..=MAX_PUBLISHERS)
        .map(|i| format!("refs/heads/q{i:02}"))
        .collect();
    let imported = managed(&import("q", "1"));
    for by_import in [true, false] {
        let names = |id: &str| match by_import {
            true => pom_at(id, None, &imported),
            false => pom_at(id, Some(("q", "")), ""),
        };
        let (own, by_p) = (names("app"), names("p"));
        let app = pom_at("app", Some(("p", "")), "");
        let plain = pom_at("p", None, "");
        let of = |app: &str, two: &str, hidden: &[&str]| {
            let mut spec: Vec<Spec<'_>> = vec![
                ("app", MAIN, vec![("pom.xml", app)]),
                ("one", MAIN, vec![("pom.xml", by_p.as_str())]),
                ("two", MAIN, vec![("pom.xml", two)]),
            ];
            for rf in &refs {
                spec.push(("q", rf.as_str(), vec![("pom.xml", q.as_str())]));
            }
            let what = format!("import {by_import}, without {hidden:?}");
            let some = both(&spec, &|r, _| hidden.contains(&r), &what);
            some.reasons.contains(&"tie_cap g:q:1".to_string())
        };
        // The module itself.
        assert!(of(&own, &plain, &[]));
        assert!(of(&own, &plain, &["one", "two"]));
        // A parent: seen, hidden, and one of two that name it.
        assert!(of(&app, &plain, &[]));
        assert!(of(&app, &plain, &["two"]));
        assert!(!of(&app, &plain, &["one"]));
        assert!(of(&app, &by_p, &["one"]));
        assert!(of(&app, &by_p, &["two"]));
        assert!(!of(&app, &by_p, &["one", "two"]));
    }
    // The version that the module names comes from a property of its parent.
    let app = pom_at("app", Some(("p", "")), &managed(&import("q", "${v}")));
    let p = pom_at("p", None, "<properties><v>1</v></properties>");
    let mut spec: Vec<Spec<'_>> = vec![
        ("app", MAIN, vec![("pom.xml", app.as_str())]),
        ("one", MAIN, vec![("pom.xml", p.as_str())]),
        ("two", MAIN, vec![("pom.xml", p.as_str())]),
    ];
    for rf in &refs {
        spec.push(("q", rf.as_str(), vec![("pom.xml", q.as_str())]));
    }
    for hidden in [&[][..], &["one"], &["two"], &["one", "two"]] {
        let what = format!("a property, without {hidden:?}");
        let some = both(&spec, &|r, _| hidden.contains(&r), &what);
        let told = some.reasons.contains(&"tie_cap g:q:1".to_string());
        assert_eq!(told, hidden.len() < 2, "{what}: {some:#?}");
    }
}

// ------------------------------------------------------------ profiles

fn profile(rest: &str) -> String {
    format!("<profiles><profile><id>X</id>{rest}</profile></profiles>\n")
}

fn property(name: &str, v: &str) -> String {
    format!("<properties><{name}>{v}</{name}></properties>\n")
}

/// `app` with this in it and `g:p:1` as its parent, and the repositories that
/// publish that: for who does not see `hidden`, and for all.
fn with_parents(app: &str, parents: &[(&str, &str)]) -> (Told, Told) {
    let app = pom_at("app", Some(("p", "")), app);
    let texts: Vec<(&str, String)> = parents
        .iter()
        .map(|(repo, body)| (*repo, pom_at("p", None, body)))
        .collect();
    let mut spec: Vec<Spec<'_>> = vec![("app", MAIN, vec![("pom.xml", app.as_str())])];
    for (repo, text) in &texts {
        spec.push((*repo, MAIN, vec![("pom.xml", text.as_str())]));
    }
    let some = both(&spec, &|r, _| r == "hidden", "profiles");
    (some, both(&spec, &|_, _| false, "nothing"))
}

/// What a profile changes is a fact of its own: that it changes something can
/// rest on a hidden parent, and so can that it does not.
#[test]
fn a_hidden_parent_does_not_change_the_facts_of_a_profile() {
    let under = |t: &Told| t.facts.iter().any(|f| f.contains("profile:X"));
    let uses = entry("a", "<version>${v}</version>");
    // The hidden parent gives the property the value of the profile.
    let app = listing(&uses) + &profile(&property("v", "1"));
    let (some, _) = with_parents(&app, &[("hidden", &property("v", "1"))]);
    assert!(under(&some), "{some:#?}");
    // So for what the module manages.
    let app = managed(&uses) + &profile(&property("v", "1"));
    let (some, _) = with_parents(&app, &[("hidden", &property("v", "1"))]);
    assert!(under(&some), "{some:#?}");
    // It leads from the version to the property of the profile.
    let app = listing(&uses) + &profile(&property("w", "2"));
    let leads = property("v", "${w}");
    let (some, all) = with_parents(&app, &[("hidden", &leads)]);
    assert!(!under(&some), "{some:#?}");
    assert!(under(&all), "{all:#?}");
    // It manages the module's own name through the property.
    let app = managed(&entry("a", "<version>7</version>")) + &profile(&property("v", "2"));
    let secret = property("v", "1") + &managed(&uses);
    let (some, all) = with_parents(&app, &[("hidden", &secret)]);
    assert!(!under(&some), "{some:#?}");
    assert!(under(&all), "{all:#?}");
    // How the fact is known to be there is not told.
    assert!(
        !all.facts.iter().any(|f| f.contains("given_by")),
        "{all:#?}"
    );
}

/// The value under a profile rests on a parent that the default value does
/// not need, and comes to the same with it.
#[test]
fn a_value_that_depends_on_a_profile_does_not_tell_of_a_hidden_parent() {
    let auto = "<activation><activeByDefault>true</activeByDefault></activation>";
    let app = property("v", "1")
        + &listing(&entry("a", "<version>${v}</version>"))
        + &profile(&(auto.to_string() + &property("v", "${w}")));
    let (some, _) = with_parents(&app, &[("hidden", &property("w", "1"))]);
    let says = |f: &String| f.contains("profile_dependent X");
    assert!(some.facts.iter().any(says), "{some:#?}");
}

/// One parent leads to the profile's property, another one has a value of its
/// own: under the profile that value is still there.
#[test]
fn a_profile_replaces_only_what_it_changes() {
    let app = managed(&entry("a", "<version>${v}</version>")) + &profile(&property("w", "2"));
    let (one, two) = (property("v", "${w}"), property("v", "2"));
    let (some, _) = with_parents(&app, &[("seen-1", &one), ("seen-2", &two)]);
    let of = |f: &&String| f.contains("profile:X");
    let under: Vec<&String> = some.facts.iter().filter(of).collect();
    assert!(!under.is_empty(), "{some:#?}");
    assert!(
        under.iter().all(|f| f.contains("\"value\":\"2\"")),
        "{under:#?}"
    );
}

/// The profile gives a package a version itself, and a parent leads another
/// entry of the package to a property of the profile: that entry is under the
/// profile only for who sees the parent.
#[test]
fn what_a_profile_gives_stands_without_what_a_hidden_parent_leads_to() {
    let version = |v: &str| format!("<version>{v}</version>");
    let test = |v: &str| version(v) + "<scope>test</scope>";
    let sets = "<properties><w>2</w></properties>";
    let own = |v: &str| profile(&(sets.to_string() + &managed(&entry("a", &version(v)))));
    let led = entry("a", &test("${v}"));
    let uses = listing(&entry("a", ""));
    for (app, value) in [
        (managed(&led) + &own("7"), "7"),
        (managed(&led) + &uses + &own("7"), "7"),
        (managed(&led) + &own("${w}"), "2"),
        // Another entry leads there by itself.
        (
            managed(&(led.clone() + &entry("a", &version("${w}")))) + &profile(sets),
            "2",
        ),
        (
            managed(&(entry("a", &version("${w}")) + &led)) + &profile(sets),
            "2",
        ),
    ] {
        let leads = property("v", "${w}");
        let (some, _) = with_parents(&app, &[("hidden", &leads)]);
        let under: Vec<&String> = some
            .facts
            .iter()
            .filter(|f| f.contains("Managed") && f.contains("profile:X"))
            .collect();
        assert!(!under.is_empty(), "{app}: {some:#?}");
        let value = format!("\"value\":\"{value}\"");
        assert!(
            under.iter().all(|f| f.contains(&value)),
            "{app}: {under:#?}"
        );
        // Another one that is seen leads nowhere.
        with_parents(&app, &[("hidden", &leads), ("seen", &property("v", "3"))]);
        with_parents(&app, &[("hidden", &property("v", "3")), ("seen", &leads)]);
    }
}

/// Two entries of one package come to the same version, one of them through a
/// parent. Which one is told, with its scope and its line, is the same whatever
/// other publisher of that parent is not seen: also for entries on one line, in
/// an own list, under a profile and in a BOM.
#[test]
fn the_first_of_two_equal_entries_is_told_beside_a_parent_not_seen() {
    let version = |v: &str| format!("<version>{v}</version>");
    let led = entry("a", &version("${v}"));
    let own = entry("a", &(version("2") + "<scope>test</scope>"));
    let plain = entry("a", &version("2"));
    let one_line = |of: String| of.replace('\n', "");
    let sets = "<properties><w>2</w></properties>";
    let mut apps = Vec::new();
    for (one, two) in [(&led, &own), (&own, &led), (&led, &plain), (&plain, &led)] {
        let both = one.clone() + two;
        apps.push(managed(&both));
        apps.push(managed(&one_line(both.clone())));
        apps.push(managed(&both) + &listing(&entry("a", "")));
        apps.push(listing(&one_line(both.clone())));
        apps.push(profile(&managed(&both)));
        // The profile leads to the value of the one, and has the other.
        apps.push(managed(one) + &profile(&(sets.to_string() + &managed(two))));
        apps.push(managed(&both) + &profile(sets));
    }
    for (n, app) in apps.iter().enumerate() {
        for seen in ["2", "${w}"] {
            for other in ["1", "2", "3", "${w}"] {
                let (seen, other) = (property("v", seen), property("v", other));
                // The one that is not seen comes first, or last.
                let app = pom_at("app", Some(("p", "")), app);
                let (p, q) = (pom_at("p", None, &seen), pom_at("p", None, &other));
                for not in ["a-hidden", "z-hidden"] {
                    let spec: Vec<Spec<'_>> = vec![
                        ("app", MAIN, vec![("pom.xml", app.as_str())]),
                        (not, MAIN, vec![("pom.xml", q.as_str())]),
                        ("m-seen", MAIN, vec![("pom.xml", p.as_str())]),
                    ];
                    let of = format!("{n}, {not}, {seen} {other}");
                    let some = both(&spec, &|r, _| r == not, &of);
                    assert!(some.has("x:a "), "{of}: {some:#?}");
                }
            }
        }
    }
    // In a BOM whose parent is at two places.
    for (one, two) in [(&led, &own), (&own, &led)] {
        let app = pom_at("app", None, &managed(&import("q", "1")));
        let bom = pom_at("q", Some(("p", "")), &managed(&(one.clone() + two)));
        let (p, q) = (
            pom_at("p", None, &property("v", "2")),
            pom_at("p", None, &property("v", "1")),
        );
        let spec: Vec<Spec<'_>> = vec![
            ("app", MAIN, vec![("pom.xml", app.as_str())]),
            ("bom", MAIN, vec![("pom.xml", bom.as_str())]),
            ("a-hidden", MAIN, vec![("pom.xml", q.as_str())]),
            ("m-seen", MAIN, vec![("pom.xml", p.as_str())]),
        ];
        let some = both(&spec, &|r, _| r == "a-hidden", "a BOM");
        assert!(some.has("x:a Managed"), "{some:#?}");
    }
}

/// `g:<id>:<version>` with properties, imports, entries and dependencies from
/// few names, so that they meet. The parents and imports it can have lead
/// further on and never back. With `profiles`, `app` has one or two.
fn random_pom(r: &mut Lcg, id: &str, version: &str, profiles: bool) -> String {
    let pick = |r: &mut Lcg, of: &[&str]| of[r.below(of.len() as u64) as usize].to_string();
    let parents: &[&str] = match id {
        "app" => &["p", "p", "p", "s", ""],
        "p" => &["s", "s", "t", ""],
        "s" | "q" => &["t", "t", ""],
        _ => &[""],
    };
    let imports: &[&str] = match id {
        "app" | "p" | "s" => &["q", "q", "r", "${n}"],
        "q" | "t" => &["r", "r", "${n}"],
        _ => &[],
    };
    let mut body = String::from("<properties>");
    for (name, values) in [("v", ["1", "2", "${w}"]), ("w", ["1", "2", "2"])] {
        if r.below(3) == 0 {
            body += &format!("<{name}>{}</{name}>", pick(r, &values));
        }
    }
    // `r` alone where `q` would lead back.
    if r.below(3) == 0 {
        let to = if matches!(id, "q" | "r" | "t") {
            "r"
        } else {
            "q"
        };
        body += &format!("<n>{to}</n>");
    }
    body += "</properties>\n";
    let versions = ["1", "2", "${v}", "${w}"];
    let mut own = String::new();
    if !imports.is_empty() {
        for _ in 0..r.below(4) {
            own += &import(&pick(r, imports), &pick(r, &versions));
        }
    }
    for _ in 0..r.below(3) {
        let scope = pick(r, &["", "<scope>test</scope>"]);
        let rest = format!("<version>{}</version>{scope}", pick(r, &versions));
        own += &entry(&pick(r, &["a", "b", "c"]), &rest);
    }
    body += &managed(&own);
    if matches!(id, "app" | "p" | "s") {
        let mut uses = String::new();
        for _ in 0..r.below(3) {
            let rest = pick(
                r,
                &["", "", "<version>1</version>", "<version>${v}</version>"],
            );
            uses += &entry(&pick(r, &["a", "b", "c"]), &rest);
        }
        body += &listing(&uses);
    }
    if profiles && id == "app" {
        let mut all = String::new();
        for name in ["X", "Y"].iter().take(1 + r.below(2) as usize) {
            let auto = "<activation><activeByDefault>true</activeByDefault></activation>";
            all += &format!(
                "<profile><id>{name}</id>{}<properties>",
                pick(r, &["", auto])
            );
            for property in ["v", "w"] {
                if r.below(2) == 0 {
                    let v = pick(r, &["1", "2", "${w}"]);
                    all += &format!("<{property}>{v}</{property}>");
                }
            }
            all += "</properties>";
            if r.below(3) == 0 {
                let rest = format!("<version>{}</version>", pick(r, &versions));
                all += &managed(&entry(&pick(r, &["a", "b"]), &rest));
            }
            all += "</profile>\n";
        }
        body += &format!("<profiles>{all}</profiles>\n");
    }
    let parent = pick(r, parents);
    let parent = (!parent.is_empty()).then_some((parent.as_str(), ""));
    let has = format!("<artifactId>{id}</artifactId><version>1</version>\n");
    let is = format!("<artifactId>{id}</artifactId><version>{version}</version>\n");
    pom_at(id, parent, &body).replace(&has, &is)
}

/// Made-up parents and BOMs of other repositories: what a caller is told is
/// the same with those they do not see and without. `LF_HIDDEN_WORLDS` says how
/// many worlds, `LF_HIDDEN_FIRST` from which on; `LF_HIDDEN_ROWS` names a file
/// for what who sees everything is told.
#[test]
fn random_imports_of_hidden_parents_equal_absent_ones() {
    random_worlds(false);
}

/// The same with profiles whose properties meet those of the parents.
#[test]
fn random_profiles_with_hidden_parents_equal_absent_ones() {
    random_worlds(true);
}

fn random_worlds(profiles: bool) {
    use std::fmt::Write as _;
    let worlds = std::env::var("LF_HIDDEN_WORLDS").ok();
    let worlds: u64 = worlds.and_then(|n| n.parse().ok()).unwrap_or(300);
    let first = std::env::var("LF_HIDDEN_FIRST").ok();
    let first: u64 = first.and_then(|n| n.parse().ok()).unwrap_or(0);
    let ids = [
        ("p", "1"),
        ("s", "1"),
        ("t", "1"),
        ("q", "1"),
        ("q", "2"),
        ("r", "1"),
        ("r", "2"),
    ];
    let (mut wrong, mut compared, mut facts) = (Vec::new(), 0u64, 0usize);
    let mut rows = String::new();
    for world in first..first + worlds {
        let mut r = Lcg::new(world.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let app = random_pom(&mut r, "app", "1", profiles);
        let mut texts: Vec<(String, &str, String)> = Vec::new();
        for (id, version) in ids {
            for i in 0..r.below(3) {
                let at = if r.below(3) == 0 { NEXT } else { MAIN };
                let text = random_pom(&mut r, id, version, profiles);
                texts.push((format!("{id}{version}-{i}"), at, text));
            }
        }
        let mut spec: Vec<Spec<'_>> = vec![("app", MAIN, vec![("pom.xml", app.as_str())])];
        for (repo, at, text) in &texts {
            spec.push((repo.as_str(), *at, vec![("pom.xml", text.as_str())]));
        }
        let all = told(&spec, &|_, _| true);
        facts += all.facts.len();
        for line in all.facts.iter().chain(&all.reasons) {
            writeln!(rows, "{world} {line}").unwrap();
        }
        for _ in 0..4 {
            let hidden = r.next();
            let hide = |repo: &str, _: &str| {
                let i = texts.iter().position(|t| t.0 == repo);
                i.is_some_and(|i| (hidden >> i) & 1 == 1)
            };
            let some = told(&spec, &|r, f| !hide(r, f));
            let absent: Vec<Spec<'_>> = spec
                .iter()
                .filter(|(r, f, _)| !hide(r, f))
                .cloned()
                .collect();
            let without = told(&absent, &|_, _| true);
            compared += 1;
            if some != without {
                let gone: Vec<&str> = spec.iter().map(|s| s.0).filter(|r| hide(r, "")).collect();
                wrong.push((texts.len(), world, gone.join(" "), some, without));
            }
        }
    }
    writeln!(rows, "END {worlds} worlds").unwrap();
    if let Ok(file) = std::env::var("LF_HIDDEN_ROWS") {
        let file = if profiles { file + ".profiles" } else { file };
        std::fs::write(file, rows).unwrap();
    }
    println!(
        "RANDOM (profiles: {profiles}): {worlds} worlds, {facts} facts, {compared} comparisons, {} differ",
        wrong.len()
    );
    assert!(facts as u64 > worlds, "too few facts to say anything");
    wrong.sort_by_key(|w| w.0);
    if let Some((_, world, gone, some, without)) = wrong.first() {
        let less = |a: &Told, b: &Told| {
            let of = a.facts.iter().chain(&a.reasons);
            let not = |f: &&String| !b.facts.contains(f) && !b.reasons.contains(f);
            of.filter(not).cloned().collect::<Vec<_>>()
        };
        for (of, world, gone, ..) in &wrong {
            println!("WORLD {world}, {of} places, without {gone}");
        }
        panic!(
            "{} of {compared} differ; world {world} without {gone}:\nhidden {:#?}\nabsent {:#?}",
            wrong.len(),
            less(some, without),
            less(without, some)
        );
    }
}

/// Two parents that the caller sees name each other, and another publisher of
/// the first is hidden or not there: the facts are the same.
#[test]
fn a_cycle_beside_a_hidden_publisher_does_not_change_the_facts() {
    let app = pom_at("app", Some(("p", "")), &listing(&entry("a", "")));
    let one = pom_at(
        "p",
        Some(("s", "")),
        &managed(&entry("a", "<version>1</version>")),
    );
    let two = pom_at("s", Some(("p", "")), "");
    let other = pom_at("p", None, "");
    let spec: Vec<Spec<'_>> = vec![
        ("app", MAIN, vec![("pom.xml", app.as_str())]),
        ("one", MAIN, vec![("pom.xml", one.as_str())]),
        ("two", MAIN, vec![("pom.xml", two.as_str())]),
        ("other", MAIN, vec![("pom.xml", other.as_str())]),
    ];
    let some = both(&spec, &|r, _| r == "other", "a cycle");
    assert!(some.has("x:a Direct"), "{some:#?}");
    let all = both(&spec, &|_, _| false, "nothing");
    assert!(
        all.reasons.contains(&"parent_cycle".to_string()),
        "{all:#?}"
    );
}

/// A profile and a parent that is not seen give the same property: the answer is
/// the one without that parent, whatever value it has.
#[test]
fn a_profile_is_answered_alike_whatever_a_parent_not_seen_has() {
    let profile = |v: &str| {
        format!(
            "<profiles><profile><id>x</id><properties><v>{v}</v></properties></profile></profiles>"
        )
    };
    let uses = [
        managed(&entry("a", "<version>${v}</version>")),
        "<dependencies><dependency><groupId>x</groupId><artifactId>a</artifactId><version>${v}</version></dependency></dependencies>".to_string(),
        "<build><plugins><plugin><groupId>x</groupId><artifactId>a</artifactId><version>${v}</version></plugin></plugins></build>".to_string(),
    ];
    for (n, uses) in uses.iter().enumerate() {
        for own in ["1", "2"] {
            let app = pom_at("app", Some(("p", "")), &format!("{uses}{}", profile(own)));
            let answers = ["1", "2", "3"].map(|v| {
                let p = format!("<properties><v>{v}</v></properties>");
                let p = pom_at("p", None, &p);
                let spec: Vec<Spec<'_>> = vec![
                    ("app", MAIN, vec![("pom.xml", app.as_str())]),
                    ("p", MAIN, vec![("pom.xml", p.as_str())]),
                ];
                both(
                    &spec,
                    &|r, _| r == "p",
                    &format!("{n}, profile {own}, parent {v}"),
                )
            });
            assert_eq!(answers[0], answers[1], "{n}, profile {own}");
            assert_eq!(answers[0], answers[2], "{n}, profile {own}");
            assert!(answers[0].has("x:a "), "{n}: {:#?}", answers[0]);
        }
    }
}

/// A cycle or a chain that is too long is told to who sees all POMs of it, and
/// to nobody else, whatever other publisher of the module they do not see.
#[test]
fn a_cycle_is_told_to_who_sees_all_of_it() {
    let list = managed(&import("one", "1"));
    let app = pom_at("app", Some(("p", "")), &list);
    let parent = pom_at("p", None, "");
    let one = pom_at("one", None, &managed(&import("two", "1")));
    let two = pom_at("two", None, &managed(&import("one", "1")));
    let round = pom_at("app", Some(("a", "")), "");
    let (a, b) = (
        pom_at("a", Some(("b", "")), ""),
        pom_at("b", Some(("a", "")), ""),
    );
    for (app, others, reason) in [
        (&app, [("one", &one), ("two", &two)], "bom_cycle"),
        (&round, [("a", &a), ("b", &b)], "parent_cycle"),
    ] {
        let mut spec: Vec<Spec<'_>> = vec![
            ("app", MAIN, vec![("pom.xml", app.as_str())]),
            ("p", MAIN, vec![("pom.xml", parent.as_str())]),
        ];
        for (id, text) in others {
            spec.push((id, MAIN, vec![("pom.xml", text.as_str())]));
            // Another publisher of the same, which no cycle needs.
            spec.push((id, NEXT, vec![("pom.xml", text.as_str())]));
        }
        let ids = ["p", others[0].0, others[1].0];
        for hidden in 0u32..1 << 6 {
            let not = |r: &str, f: &str| {
                let at = ids.iter().position(|id| *id == r);
                at.is_some_and(|i| hidden & (1 << (2 * i + usize::from(f == NEXT))) != 0)
            };
            let some = both(&spec, &not, &format!("{reason}, without {hidden:b}"));
            let seen = |id: &str| !not(id, MAIN) || !not(id, NEXT);
            let whole = seen(ids[1]) && seen(ids[2]);
            assert_eq!(some.reasons == [reason], whole, "{hidden:b}: {some:#?}");
        }
    }
}

/// Of many publishers of a parent and of its parent those that are not seen take
/// no place from the others.
#[test]
fn publishers_that_are_not_seen_take_no_way_from_others() {
    let refs =
        |n: usize| -> Vec<String> { (10..10 + n).map(|i| format!("refs/tags/{i}")).collect() };
    let v = "<properties><v>1</v></properties>";
    let app = "<dependencies><dependency><groupId>x</groupId><artifactId>a</artifactId><version>${v}</version></dependency></dependencies>";
    let app = pom_at("app", Some(("near", "")), app);
    let (near, far) = (
        pom_at("near", Some(("far", "")), ""),
        pom_at("far", None, v),
    );
    let all = refs(18);
    let mut spec: Vec<Spec<'_>> = vec![("app", MAIN, vec![("pom.xml", app.as_str())])];
    for rf in &all {
        spec.push(("near", rf.as_str(), vec![("pom.xml", near.as_str())]));
        spec.push(("far", rf.as_str(), vec![("pom.xml", far.as_str())]));
    }
    let gone = |of: &std::ops::Range<usize>, rf: &str| all[of.clone()].iter().any(|x| x == rf);
    for n in [0..0, 0..1, 0..2, 0..16, 2..18, 9..18, 17..18, 0..18] {
        for f in [0..0, 0..1, 0..16, 2..18, 17..18, 0..18] {
            let not = |r: &str, rf: &str| match r {
                "near" => gone(&n, rf),
                "far" => gone(&f, rf),
                _ => false,
            };
            let some = both(&spec, &not, &format!("without near {n:?} and far {f:?}"));
            if n == (2..18) && f == (2..18) {
                let one = some.facts.iter().find(|l| l.starts_with("x:a "));
                assert!(
                    one.is_some_and(|l| l.contains("\"value\":\"1\"")),
                    "{some:#?}"
                );
            }
        }
    }
}

// ------------------------------------------------- the room of a publisher

/// Nine publishers with as many entries as one may have, all under names that
/// come first.
fn full_publishers(name: &str) -> Vec<(String, String)> {
    let of = |i: usize| {
        let one = |e: usize| {
            let at = format!("<artifactId>h{i}e{e}</artifactId><version>1</version>");
            format!("<dependency><groupId>a</groupId>{at}</dependency>")
        };
        let all: String = (0..maven::MAX_MANAGED_FACTS).map(one).collect();
        (format!("full{i}"), pom_at(name, None, &managed(&all)))
    };
    (0..9).map(of).collect()
}

const PLATFORM: &str =
    "plugins { id 'java-library' }\ndependencies {\n  api platform('g:up:1')\n}\n";

/// `app` as a Maven and as a Gradle module.
fn both_modules(spec: &[Spec<'_>]) -> [ModuleFacts; 2] {
    [
        module_facts(&maven_snaps(spec), "app", MAIN, "pom.xml"),
        gradle_facts(spec, "app", "build.gradle"),
    ]
}

/// However much the publishers of its parent have, the managed entries of a
/// module's own content are there, and nothing is cut.
#[test]
fn publishers_do_not_push_out_what_a_module_manages() {
    let own = entry("own", "<version>1</version>") + &entry("too", "<version>2</version>");
    let app = pom_at("app", Some(("up", "")), &managed(&own));
    let full = full_publishers("up");
    let mut spec: Vec<Spec<'_>> = vec![("app", MAIN, vec![("pom.xml", app.as_str())])];
    for (r, text) in &full {
        spec.push((r, MAIN, vec![("pom.xml", text.as_str())]));
    }
    let some = both(&spec, &|r, _| r.starts_with("full"), "all of them");
    let all = told(&spec, &|_, _| true);
    for told in [&some, &all] {
        assert!(told.has("x:own Managed") && told.has("x:too Managed"));
        assert!(told.reasons.is_empty(), "{:?}", told.reasons);
    }
}

/// The same for what a Gradle script forces, and its platforms.
#[test]
fn publishers_do_not_push_out_what_a_script_forces() {
    let app =
        format!("{PLATFORM}configurations.all {{ resolutionStrategy {{ force 'x:own:1' }} }}\n");
    let full = full_publishers("up");
    let mut spec: Vec<Spec<'_>> = vec![("app", MAIN, vec![("build.gradle", app.as_str())])];
    let alone = told_of(
        &gradle_facts(&spec, "app", "build.gradle"),
        &spec,
        &|_, _| true,
    );
    for (r, text) in &full {
        spec.push((r, MAIN, vec![("pom.xml", text.as_str())]));
    }
    let m = gradle_facts(&spec, "app", "build.gradle");
    let some = told_of(&m, &spec, &|r, _| r == "app");
    assert_eq!(some, alone);
    let all = told_of(&m, &spec, &|_, _| true);
    for told in [&some, &all] {
        assert!(told.has("x:own Managed"));
        assert!(!told.reasons.contains(&"corpus_cap".to_string()));
    }
}

/// What a parent or platform that is seen manages stays, whatever its other
/// publishers have, and no cap is named.
#[test]
fn what_a_seen_parent_manages_stays_whatever_others_have() {
    let app = pom_at("app", Some(("up", "")), "");
    let seen = pom_at("up", None, &managed(&entry("from", "<version>4</version>")));
    let full = full_publishers("up");
    let files = vec![("pom.xml", app.as_str()), ("build.gradle", PLATFORM)];
    let mut spec: Vec<Spec<'_>> = vec![
        ("app", MAIN, files),
        ("seen", MAIN, vec![("pom.xml", seen.as_str())]),
    ];
    let alone = both_modules(&spec).map(|m| told_of(&m, &spec, &|_, _| true));
    for (r, text) in &full {
        spec.push((r, MAIN, vec![("pom.xml", text.as_str())]));
    }
    for (m, alone) in both_modules(&spec).iter().zip(alone) {
        assert!(alone.has("x:from Managed"), "{alone:?}");
        let some = told_of(m, &spec, &|r, _| r == "app" || r == "seen");
        assert_eq!(some, alone);
        let first = told_of(m, &spec, &|r, _| r == "app" || r == "full0");
        let last = told_of(m, &spec, &|r, _| r == "app" || r == "full8");
        assert!(first.has("a:h0e0 Managed") && last.has("a:h8e8191 Managed"));
    }
}

/// What a publisher has past its own limit is left out, whether or not another
/// one lists the same name.
#[test]
fn an_entry_past_the_limit_is_left_out_whoever_else_lists_it() {
    let app = pom_at("app", Some(("up", "")), "");
    let one = |e: usize| entry(&format!("e{e:05}"), "<version>1</version>");
    let most = maven::MAX_MANAGED_FACTS;
    let all: String = (0..=most).map(one).collect();
    let seen = pom_at("up", None, &managed(&all));
    let last = pom_at("up", None, &managed(&one(most)));
    let files = vec![("pom.xml", app.as_str()), ("build.gradle", PLATFORM)];
    let mut spec: Vec<Spec<'_>> = vec![
        ("app", MAIN, files),
        ("seen", MAIN, vec![("pom.xml", seen.as_str())]),
    ];
    let alone = both_modules(&spec).map(|m| told_of(&m, &spec, &|_, _| true));
    spec.push(("other", MAIN, vec![("pom.xml", last.as_str())]));
    let name = |e: usize| format!("x:e{e:05} Managed");
    for (m, alone) in both_modules(&spec).iter().zip(alone) {
        assert!(alone.has(&name(most - 1)) && !alone.has(&name(most)));
        let some = told_of(m, &spec, &|r, _| r != "other");
        assert!(
            some == alone,
            "the last entry is there: {}",
            some.has(&name(most))
        );
        assert!(told_of(m, &spec, &|r, _| r != "seen").has(&name(most)));
    }
}

/// A parent has two entries for one package, and the version of one of them, or
/// of both, comes from a parent above it: where that one is not seen, the two are
/// told as they are without it.
#[test]
fn two_entries_of_one_package_are_told_without_a_parent_not_seen() {
    let version = |v: &str| format!("<version>{v}</version>");
    let test = |v: &str| version(v) + "<scope>test</scope>";
    let list = "<dependencies><dependency><groupId>x</groupId><artifactId>a</artifactId></dependency></dependencies>";
    let app = pom_at("app", Some(("up", "")), list);
    let above = "<properties><v>1</v><w>2</w></properties>";
    let top = pom_at("top", None, above);
    for (first, second) in [
        (version("1"), test("${w}")),
        (test("${w}"), version("1")),
        (version("${v}"), test("${w}")),
        // The first one has the higher version.
        (test("${w}"), version("${v}")),
        (version("${w}"), test("${v}")),
        (version("1"), test("2")),
    ] {
        let up = managed(&(entry("a", &first) + &entry("a", &second)));
        let up = pom_at("up", Some(("top", "")), &up);
        let spec: Vec<Spec<'_>> = vec![
            ("app", MAIN, vec![("pom.xml", app.as_str())]),
            ("up", MAIN, vec![("pom.xml", up.as_str())]),
            ("up", NEXT, vec![("pom.xml", up.as_str())]),
            ("top", MAIN, vec![("pom.xml", top.as_str())]),
            ("top", NEXT, vec![("pom.xml", top.as_str())]),
        ];
        for hidden in 0u32..1 << 4 {
            let not = |r: &str, f: &str| {
                let at = ["up", "top"].iter().position(|id| *id == r);
                at.is_some_and(|i| hidden & (1 << (2 * i + usize::from(f == NEXT))) != 0)
            };
            let of = format!("{first} and {second}, without {hidden:04b}");
            let some = both(&spec, &not, &of);
            assert!(some.has("x:a "), "{of}: {some:#?}");
        }
    }
}
