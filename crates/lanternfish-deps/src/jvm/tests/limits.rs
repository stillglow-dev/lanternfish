//! What there is a limit of is said when it is reached, and the work grows as the build
//! does.

use super::blocks::read;
use super::coords::of;
use crate::work::steps_of;

type Files = Vec<(String, String)>;

const PUBLISH: &str =
    "publishing { publications { m(MavenPublication) { artifactId = \"x-${project.name}\" } } }\n";
const USE: &str = "dependencies { implementation \"g:v:${project.version}\" }\n";
const HEAD: &str = "allprojects { apply plugin: 'maven-publish'\n group = 'g'\n version = '1' }\n";

fn build(n: usize, root: &str, each: impl Fn(usize) -> String) -> Files {
    let include: String = (0..n).map(|i| format!("include 'p{i:04}'\n")).collect();
    let mut all = vec![
        (
            "settings.gradle".to_string(),
            format!("rootProject.name = 'r'\n{include}"),
        ),
        ("build.gradle".to_string(), format!("{HEAD}{root}\n")),
    ];
    all.extend((0..n).map(|i| (format!("p{i:04}/build.gradle"), each(i))));
    all
}

/// A path without a folder is one from the folder of each project, of however many.
#[test]
fn every_project_applies_its_own_script() {
    let root = "subprojects { apply from: 'x.gradle' }";
    let mut all = build(40, root, |_| USE.to_string());
    for i in 0..40 {
        let text = format!("version = '{i}'\n{PUBLISH}");
        all.push((format!("p{i:04}/x.gradle"), text));
    }
    let names = of(&all);
    let want: Vec<String> = (0..40)
        .map(|i| format!("p{i:04}=g:x-p{i:04}@{i}"))
        .collect();
    assert_eq!(names, want.join(" "));
    // Only the last one says something.
    let mut one = build(40, root, |_| String::new());
    for i in 0..40 {
        let text = if i == 39 { "version = '7'\n" } else { "" };
        one.push((format!("p{i:04}/x.gradle"), format!("{text}{PUBLISH}")));
    }
    assert!(of(&one).ends_with("p0039=g:x-p0039@7"), "{}", of(&one));
}

/// What such a script has for another project is there, whichever one it is of.
#[test]
fn a_script_of_any_project_can_be_for_another_one() {
    for by in [3, 8, 9, 30] {
        let mut all = build(31, "subprojects { apply from: 'x.gradle' }", |_| {
            String::new()
        });
        for i in 0..31 {
            let far = match i == by {
                true => "project(':p0000') { version = '7' }\n",
                false => "project(':p0001') { ext.a = 1 }\n",
            };
            all.push((format!("p{i:04}/x.gradle"), format!("{far}{PUBLISH}")));
        }
        let names = of(&all);
        assert!(names.starts_with("p0000=g:x-p0000@7 "), "{by}: {names}");
    }
}

/// Dependencies of such a script are said to be missing, for each project that has one.
#[test]
fn a_script_of_a_project_with_dependencies_is_noted() {
    let mut all = build(12, "subprojects { apply from: 'x.gradle' }", |_| {
        String::new()
    });
    for i in 0..12 {
        let text = if i == 11 { USE } else { "ext.a = 1\n" };
        all.push((format!("p{i:04}/x.gradle"), text.into()));
    }
    let out = read(&all);
    let noted = |p: &str| {
        let mut all = out.diagnostics.iter();
        all.any(|d| d.provenance.path == p && d.message == crate::model::not_in_full::APPLIED)
    };
    assert!(noted("p0011/build.gradle"));
    assert!(!noted("p0010/build.gradle"));
}

/// So are those of a convention script that a script by its path applies to others.
#[test]
fn a_convention_script_by_an_applied_script_is_noted() {
    let mut all = build(3, "", |i| match i {
        0 => "apply from: rootProject.file('y.gradle')\n".to_string(),
        _ => String::new(),
    });
    all.push((
        "y.gradle".into(),
        "project(':p0002') { plugins.apply('conv') }\n".into(),
    ));
    let conv = "buildSrc/src/main/groovy/conv.gradle";
    all.push((
        conv.into(),
        "dependencies { implementation 'g:v:1' }\n".into(),
    ));
    let out = read(&all);
    let full = |p: &str| {
        let mut all = out.diagnostics.iter();
        let note = crate::model::not_in_full::APPLIED;
        !all.any(|d| d.provenance.path == p && d.message == note)
    };
    let row = |d: &crate::model::Dependency| d.coordinate.name == "g:v";
    assert!(out.dependencies.iter().any(row) || !full("p0002/build.gradle"));
    assert!(full("p0001/build.gradle"));
}

/// Of more scripts with something for any project than each one looks at nothing is
/// certain.
#[test]
fn more_scripts_for_any_project_than_are_looked_at_leave_it_open() {
    let of = |n: usize| {
        let any = "rootProject.subprojects { if (name == 'zz') { version = '3' } }\n";
        let own = |i: usize| {
            if i == 0 {
                PUBLISH.to_string()
            } else {
                any.to_string()
            }
        };
        of(&build(n, "", own))
    };
    assert_eq!(of(100), "p0000=g:x-p0000@1");
    let most = super::super::gradle::MAX_ANY;
    assert!(of(most + 2).contains('!'), "{}", of(most + 2));
}

/// Of more things of publications than are put in their order no name is known.
#[test]
fn more_publications_than_are_ordered_have_no_name() {
    let of = |n: usize| {
        let each: String = (0..n)
            .map(|i| {
                format!(
                    "publishing.publications.m{i}(MavenPublication) {{ artifactId = 'x{i}' }}\n"
                )
            })
            .collect();
        let half = each.lines().count() / 2;
        let (a, b): (Vec<_>, Vec<_>) = each.lines().enumerate().partition(|(i, _)| *i < half);
        let text =
            |l: Vec<(usize, &str)>| -> String { l.iter().map(|x| format!("{}\n", x.1)).collect() };
        let mut all = build(1, "", |_| {
            format!(
                "{}apply from: rootProject.file('y.gradle')\n",
                text(a.clone())
            )
        });
        all.push(("y.gradle".into(), text(b)));
        of(&all)
    };
    let some = of(40);
    assert_eq!(some.split(' ').count(), 40, "{some}");
    assert!(!some.contains('~'), "{some}");
    let many = of(100);
    assert!(!many.contains("=g:"), "{many}");
}

/// The steps of a build of each shape with so many things in it: for twice as many
/// there are not many more than twice as many steps.
#[test]
fn the_work_grows_as_the_build_does() {
    type Shape = fn(usize) -> Files;
    fn with(mut all: Files, more: Vec<(String, String)>) -> Files {
        all.extend(more);
        all
    }
    fn one(path: &str, text: String) -> Vec<(String, String)> {
        vec![(path.to_string(), text)]
    }
    const X: &str = "apply from: rootProject.file('x.gradle')\n";
    let own = |_: usize| USE.to_string();
    let _ = own;
    let shapes: Vec<(&str, usize, Shape)> = vec![
        ("projects", 200, |n| {
            build(n, &format!("subprojects {{ {PUBLISH} }}"), |_| USE.into())
        }),
        ("projects without a script", 200, |n| {
            let mut all = build(n, &format!("subprojects {{ {PUBLISH}{USE} }}"), |_| {
                USE.into()
            });
            all.truncate(2);
            all
        }),
        ("one script for all", 200, |n| {
            let x = format!("version = '2'\n{PUBLISH}{USE}");
            with(build(n, "", |_| format!("{X}{USE}")), one("x.gradle", x))
        }),
        ("one script by the root", 200, |n| {
            let x = format!("version = '2'\n{PUBLISH}");
            with(
                build(n, &format!("subprojects {{ {X} }}"), |_| USE.into()),
                one("x.gradle", x),
            )
        }),
        ("one script with others", 200, |n| {
            let x = format!("subprojects {{ version = '3' }}\n{PUBLISH}");
            with(build(n, "", |_| format!("{X}{USE}")), one("x.gradle", x))
        }),
        ("a script of each", 200, |n| {
            let x = |i: usize| {
                (
                    format!("p{i:04}/x.gradle"),
                    format!("version = '{i}'\n{PUBLISH}"),
                )
            };
            with(
                build(n, "subprojects { apply from: 'x.gradle' }", |_| USE.into()),
                (0..n).map(x).collect(),
            )
        }),
        ("a script of each with others", 200, |n| {
            let text = format!("subprojects {{ version = '3' }}\n{PUBLISH}");
            let x = |i: usize| (format!("p{i:04}/x.gradle"), text.clone());
            with(
                build(n, "subprojects { apply from: 'x.gradle' }", |_| USE.into()),
                (0..n).map(x).collect(),
            )
        }),
        ("a chain of scripts", 200, |n| {
            let x = |i: usize| {
                (
                    format!("s{i}.gradle"),
                    format!(
                        "version = '{i}'\napply from: rootProject.file('s{}.gradle')\n",
                        i + 1
                    ),
                )
            };
            with(
                build(
                    3,
                    "subprojects { apply from: rootProject.file('s0.gradle') }",
                    |_| USE.into(),
                ),
                (0..n).map(x).collect(),
            )
        }),
        ("blocks in blocks", 50, |n| {
            let text = format!(
                "{}version = '2'\n{}",
                "if (true) { ".repeat(n),
                "}".repeat(n)
            );
            build(3, &text, |_| USE.into())
        }),
        ("blocks for projects in blocks", 20, |n| {
            let text = format!(
                "{}version = '2'\n{}",
                "subprojects { ".repeat(n),
                "}".repeat(n)
            );
            build(3, &text, |_| USE.into())
        }),
        ("publications", 200, |n| {
            let all: String = (0..n)
                .map(|i| format!("m{i}(MavenPublication) {{ artifactId = 'a{i}' }}\n"))
                .collect();
            build(
                3,
                &format!("subprojects {{ publishing {{ publications {{ {all} }} }} }}"),
                |_| USE.into(),
            )
        }),
        ("conditions", 100, |n| {
            let all: String = (0..n)
                .map(|i| {
                    format!("subprojects {{ if (name == 'p{i:04}') {{ version = '{i}' }} }}\n")
                })
                .collect();
            build(3, &all, |_| format!("{USE}{PUBLISH}"))
        }),
        ("plugins that are registered", 200, |n| {
            let all: String = (0..n)
                .map(|i| format!("x{i} {{ id = 'my.x{i}'; implementationClass = 'X' }}\n"))
                .collect();
            build(3, "", |_| {
                format!(
                    "apply plugin: 'java-gradle-plugin'\ngradlePlugin {{ plugins {{ {all} }} }}\n"
                )
            })
        }),
        ("a plugin of each", 200, |n| {
            build(n, "", |i| {
                format!(
                    "apply plugin: 'java-gradle-plugin'\ngradlePlugin {{ plugins {{ x {{ id = 'my.x{i}'; implementationClass = 'X' }} }} }}\n"
                )
            })
        }),
        ("a convention script of each", 200, |n| {
            let x = |i: usize| {
                (
                    format!("buildSrc/src/main/groovy/c{i}.gradle"),
                    format!("version = '{i}'\n{PUBLISH}"),
                )
            };
            with(
                build(n, "", |i| format!("plugins {{ id 'c{i}' }}\n{USE}")),
                (0..n).map(x).collect(),
            )
        }),
        ("one convention script", 200, |n| {
            let x = format!("version = '2'\nsubprojects {{ group = 'z' }}\n{PUBLISH}");
            with(
                build(n, "", |_| format!("plugins {{ id 'c' }}\n{USE}")),
                one("buildSrc/src/main/groovy/c.gradle", x),
            )
        }),
        ("one convention script by the root", 200, |n| {
            let x = format!("version = '2'\nsubprojects {{ group = 'z' }}\n{PUBLISH}");
            with(
                build(n, "subprojects { apply plugin: 'c' }", |_| USE.into()),
                one("buildSrc/src/main/groovy/c.gradle", x),
            )
        }),
        ("a later block", 200, |n| {
            let x = format!("version = '2'\n{PUBLISH}");
            with(
                build(
                    n,
                    &format!("subprojects {{ afterEvaluate {{ {X} }} }}"),
                    |_| USE.into(),
                ),
                one("x.gradle", x),
            )
        }),
        ("a block that waits", 200, |n| {
            build(
                n,
                &format!(
                    "subprojects {{ plugins.withId('maven-publish') {{ version = '2'\n{PUBLISH} }} }}"
                ),
                |_| USE.into(),
            )
        }),
        ("a loop", 200, |n| {
            let own = "p.publishing { publications { m(MavenPublication) { version = '2' } } }";
            build(n, &format!("subprojects.each {{ p -> {own} }}"), |_| {
                USE.into()
            })
        }),
        ("versions of others", 200, |n| {
            build(n, "", |i| {
                format!("version = \"${{project(':p{i:04}').version}}-x\"\n{USE}")
            })
        }),
        ("versions", 200, |n| {
            let all: String = (0..n).map(|i| format!("version = '{i}'\n")).collect();
            build(3, "", |_| format!("{all}{USE}"))
        }),
        ("functions", 200, |n| {
            let all: String = (0..n)
                .map(|i| format!("def f{i}() {{ version = '{i}' }}\nf{i}()\n"))
                .collect();
            build(3, "", |_| format!("{all}{USE}"))
        }),
    ];
    let mut wrong = Vec::new();
    for (name, n, shape) in shapes {
        let steps = |n: usize| {
            let files = shape(n);
            steps_of(|| {
                read(&files);
            })
        };
        let (one, two) = (steps(n), steps(2 * n));
        if two * 10 > one * 26 {
            wrong.push(format!("{name}: {one} {two}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Values that are made with each other, in any order, are each worked out once.
#[test]
fn values_made_with_each_other_are_worked_out_once() {
    let steps = |n: usize| {
        let all: String = (0..n)
            .map(|i| format!("configurations.all {{ version = \"${{project.version}}-{i}\" }}\n"))
            .collect();
        let files = build(1, "", |_| format!("{all}{PUBLISH}{USE}"));
        steps_of(|| {
            read(&files);
        })
    };
    let (few, more) = (steps(10), steps(20));
    assert!(more < few * 6, "{few} {more}");
}
