//! What a caller is told of a module does not depend on the snapshots they do
//! not see: facts and module reasons, compared as a whole.

use std::collections::HashSet;

use super::serve::visible_reasons;
use super::tests::{Spec, listing, maven_snaps, module_facts};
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

/// `visible_reasons` tells these only to who sees every publisher of the module,
/// so [`both`] does not compare them where one of them is missing.
const WITHHELD: [&str; 4] = [
    "bom_cycle",
    "bom_depth_cap",
    "parent_cycle",
    "parent_depth_cap",
];

/// What who does not see the `hidden` places is told: the same with them and
/// without, but for [`WITHHELD`]. No marker of the selector is in it.
fn both(spec: &[Spec<'_>], hidden: &dyn Fn(&str, &str) -> bool, of: &str) -> Told {
    let some = told(spec, &|r, f| !hidden(r, f));
    let absent: Vec<Spec<'_>> = spec
        .iter()
        .filter(|(r, f, _)| !hidden(r, f))
        .cloned()
        .collect();
    let mut without = told(&absent, &|_, _| true);
    let open = |r: &String| WITHHELD.contains(&r.as_str()) && !some.reasons.contains(r);
    without.reasons.retain(|r| !open(r));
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
