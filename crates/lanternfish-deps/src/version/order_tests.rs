//! Hard cases of each order. Every line was checked against the ecosystem's
//! own implementation (named in the module documentation of `order`; Bazel's
//! against its documentation only).

use super::TagRank;
use std::cmp::Ordering;

use super::{Scheme, Version, order};

/// `a < b`, `a = b` or `a > b` per line; `a ? b`: no order. Both directions
/// are checked.
fn check(scheme: Scheme, table: &str) {
    let mut wrong = Vec::new();
    for line in table.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let [a, sign, b] = parts[..] else {
            panic!("{line}");
        };
        let want = match sign {
            "<" => Some(Ordering::Less),
            "=" => Some(Ordering::Equal),
            ">" => Some(Ordering::Greater),
            "?" => None,
            _ => panic!("{line}"),
        };
        let got = (order(scheme, a, b), order(scheme, b, a));
        if got != (want, want.map(Ordering::reverse)) {
            wrong.push(format!("{line}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{scheme:?}:\n{}", wrong.join("\n"));
}

/// Versions from the lowest to the highest: every pair, so that the order is
/// total and transitive on them.
fn ascending(scheme: Scheme, versions: &str) {
    let all: Vec<&str> = versions.split_whitespace().collect();
    for (i, a) in all.iter().enumerate() {
        for (j, b) in all.iter().enumerate() {
            assert_eq!(order(scheme, a, b), Some(i.cmp(&j)), "{scheme:?} {a} {b}");
        }
    }
}

const SEMVER: &str = "
    1.0.0-rc10 < 1.0.0-rc9
    1.0.0-RC.1 < 1.0.0-beta.1
    1.0.0-post.1 < 1.0.0
    1.0.0-final < 1.0.0
    1.0.0-alpha < 1.0.0-alpha.1
    1.0.0-alpha.1 < 1.0.0-alpha.beta
    1.0.0-beta.2 < 1.0.0-beta.11
    1.0.0-1 < 1.0.0-alpha
    1.0.0-0 < 1.0.0--
    1.0.0-a-b > 1.0.0-a
    1.0.0-0.3.7 < 1.0.0-x
    1.0.0+a = 1.0.0+b
    1.0.0-rc.1+a = 1.0.0-rc.1
    1.10.0 > 1.9.9
    1.2.3.4 ? 1.2.3
    01.2.3 ? 1.2.3
    1.2.3-01 ? 1.2.3
    1.2.3- ? 1.2.3
    1.2.3-a..b ? 1.2.3
    1.2.3+ ? 1.2.3
    latest ? 1.2.3
";

#[test]
fn semver() {
    for scheme in [Scheme::Npm, Scheme::Cargo, Scheme::Go] {
        check(scheme, SEMVER);
        ascending(
            scheme,
            "1.0.0-0 1.0.0-1 1.0.0-10 1.0.0-Z 1.0.0-a 1.0.0-a.0 1.0.0-a.a 1.0.0-rc10 \
             1.0.0-rc9 1.0.0 1.0.1-0 1.0.1 1.1.0 2.0.0-beta 2.0.0",
        );
    }
    check(
        Scheme::Npm,
        "v1.2.3 = 1.2.3
         9007199254740991.0.0 > 1.0.0
         9007199254740992.0.0 ? 1.0.0
         1.0.0-9007199254740990 < 1.0.0-9007199254740991
         1.0.0-9007199254740992 ? 1.0.0-9007199254740993
         1.0.0-9007199254740993 = 1.0.0-9007199254740993
         1.0.0-9007199254740992 < 1.0.0-9007199254740995
         1.0.0-9007199254740992.1 ? 1.0.0-9007199254740993.0
         1.2 ? 1.2.0",
    );
    check(
        Scheme::Cargo,
        "v1.2.3 ? 1.2.3
         18446744073709551615.0.0 > 1.0.0
         1.0.0-99999999999999999998 < 1.0.0-99999999999999999999
         18446744073709551616.0.0 ? 1.0.0",
    );
    check(
        Scheme::Go,
        "v1.2.3 = 1.2.3
         v1 = v1.0.0
         v1.2 < v1.2.1
         v1.2-rc1 ? v1.2.0
         v2.0.0+incompatible = v2.0.0
         v1.0.0-99999999999999999998 < v1.0.0-99999999999999999999
         v0.0.0-20190101000000-abcdefabcdef < v0.0.0-20200101000000-000000000000
         v1.2.4-0.20200101000000-abcdefabcdef > v1.2.3
         v18446744073709551616.0.0 > v18446744073709551615.0.0",
    );
}

#[test]
fn pep440() {
    check(
        Scheme::Pypi,
        "1.0.dev1 < 1.0a1
         1.0a1.dev1 < 1.0a1
         1.0.post1.dev1 > 1.0
         1.0-1 > 1.0
         1.0-1 = 1.0.post1
         1.0c1 = 1.0rc1
         1.0rc10 > 1.0rc9
         1.0-ALPHA.1 = 1.0a1
         1.0preview2 = 1.0rc2
         1.0a = 1.0a0
         1.0rc- = 1.0rc0
         1.0.rev3 = 1.0.post3
         1.0.r3 = 1.0.post3
         1.0dev = 1.0.dev0
         1.0rc--1 = 1.0rc0.post1
         v1.0 = 1
         01.0 = 1.0
         1!0.1 > 2024.1
         1.0+abc < 1.0+5
         1.0+a.1 > 1.0+a
         1.0+A-1 = 1.0+a.1
         1.0+cu118 > 1.0
         1.0.1234567890123456789012 > 1.0.1234567890123456789011
         1.0.x ? 1.0
         1.0-SNAPSHOT ? 1.0
         1.0+ ? 1.0
         1.0+a..b ? 1.0
         1.0.post1.post2 ? 1.0
         latest ? 1.0",
    );
    ascending(
        Scheme::Pypi,
        "1.0.dev1 1.0a1.dev1 1.0a1 1.0a1.post1.dev1 1.0a1.post1 1.0a2 1.0b1 1.0rc1 1.0 1.0+a \
         1.0+a.b 1.0+1 1.0.post1.dev1 1.0.post1 1.0.1.dev1 1.0.1 1.1 1!0",
    );
}

#[test]
fn maven() {
    check(
        Scheme::Maven,
        "1.0.0.SP1 > 1.0.0
         1.0-1 > 1.0
         12.2.0.jre8 > 12.2.0
         2.14.1.redhat-00001 > 2.14.1
         32.0.0-jre > 32.0.0-android
         1.0.CR1 > 1.0.M1
         1.0-m1 = 1.0-milestone-1
         1.2.1234567890123456789 > 1.2
         1.2.3.4.5.6.7 < 1.2.3.4.5.6.8
         1.0 = 1
         1.0.0-0 = 1
         1.0.Final = 1.0
         1.0-GA = 1.0.RELEASE
         1.0-cr2 = 1.0-RC2
         1.0-a1 = 1.0-alpha-1
         1.0-a > 1.0-SNAPSHOT
         1.0-SNAPSHOT < 1.0
         1.0-alpha-10 > 1.0-alpha-9
         1.0-alpha10 = 1.0-alpha-10
         1.0-alpha.1 > 1.0-alpha
         1-1 < 1.1
         1-sp < 1-1
         5.2.0.Final-redhat-1 > 5.2.0.Final
         20040616 > 4.13
         1.99999999999999999999 > 1.99999999999999999998
         1.0.x ? LATEST
         v1.0 ? 1.0
         1.+ ? 1.0
         1.0,2.0 ? 1.0
         1.0.${x} ? 1.0",
    );
    ascending(
        Scheme::Maven,
        "1-alpha 1-alpha-1 1-beta 1-milestone 1-rc 1-SNAPSHOT 1 1-sp 1-abc 1-xyz 1-1 1-1.1 1-2 \
         1.1-alpha 1.1 1.1.1 2",
    );
}

/// Maven's own order runs in a circle on these three: each is above the next
/// and the last above the first. The pair that the version between them puts
/// the other way round has no order here.
#[test]
fn where_maven_contradicts_itself_there_is_no_order() {
    check(
        Scheme::Maven,
        "2.14.1.redhat-1 > 2.14.1
         2.14.1 > 2.14.1-alpha
         2.14.1-alpha ? 2.14.1.redhat-1
         2.14.1-jre > 2.14.1.redhat-1
         1.0.0.Alpha-1 < 1.0.0
         1.0.0 < 1.0.0-1
         1.0.0-1 ? 1.0.0.Alpha-1",
    );
}

/// Gradle picks the highest version by an order of its own.
#[test]
fn gradle() {
    check(
        Scheme::Gradle,
        "1.0 < 1.0.0
         1.0-sp < 1.0
         1.0-1 > 1.0
         1.0-jre8 < 1.0
         1.0-alpha < 1.0-beta
         1.0-zeta < 1.0-rc
         1.0-dev < 1.0-alpha
         1.0-rc < 1.0-SNAPSHOT
         1.0-Zeta < 1.0-alpha
         1.0rc1 = 1.0-rc-1
         1.0_1 = 1.0+1
         1.0-RC-1 ? 1.0-rc-2
         1.+ ? 1.0
         latest.release ? 1.0
         1.1234567890123456789 ? 1.0",
    );
    ascending(
        Scheme::Gradle,
        "1.0-dev 1.0-alpha 1.0-rc 1.0-snapshot 1.0-final 1.0-ga 1.0-release 1.0-sp 1.0 1.0.0 1.1",
    );
}

#[test]
fn nuget() {
    check(
        Scheme::Nuget,
        "1.0.0-beta < 1.0.0-RC
         1.0.0-BETA = 1.0.0-beta
         1.0.0.1 > 1.0.0
         1.0.0.0 = 1.0
         1 = 1.0.0
         1.01 = 1.1
         1.0.0-rc10 < 1.0.0-rc9
         1.0.0-rc.10 > 1.0.0-rc.9
         1.0.0-2 < 1.0.0-alpha
         1.0.0--1 < 1.0.0-0
         1.0.0-2147483648 > 1.0.0-2147483647
         1.0.0-2147483648 < 1.0.0-3000000000
         1.0.0+a = 1.0.0+b
         2147483647.0 > 1.0
         2147483648.0 ? 1.0
         1.2.3.4.5 ? 1.2.3.4
         1.0.0-01 ? 1.0.0
         v1.0 ? 1.0",
    );
    ascending(
        Scheme::Nuget,
        "1.0-1 1.0-2 1.0-10 1.0-a 1.0-A.1 1.0-b 1.0 1.0.0.1-x 1.0.0.1 1.0.1 1.1 2",
    );
}

/// From Bazel's documentation of the version format; not compared with Bazel.
#[test]
fn bazel() {
    check(
        Scheme::Bazel,
        "1.0 < 1.0.0
         1.0.0-rc1 < 1.0.0
         1.0.bcr.1 > 1.0
         1.0.bcr.2 > 1.0.bcr.1
         1.0.1 < 1.0.bcr.1
         20230125.3 > 20230125.2
         1.0+a = 1.0+b
         head ? 1.0",
    );
}

#[test]
fn versions_of_two_schemes_have_no_order() {
    let npm = Version::read(Scheme::Npm, "1.0.0").unwrap();
    let nuget = Version::read(Scheme::Nuget, "1.0.0").unwrap();
    assert_eq!(npm.order(&nuget), None);
    assert_eq!(npm.partial_cmp(&nuget), None);
    assert!(npm != nuget);
}

const SCHEMES: [Scheme; 8] = [
    Scheme::Npm,
    Scheme::Cargo,
    Scheme::Go,
    Scheme::Pypi,
    Scheme::Maven,
    Scheme::Gradle,
    Scheme::Nuget,
    Scheme::Bazel,
];

/// Versions built from the parts that the rules treat differently: on all
/// that can be read, the order is antisymmetric and transitive, and only
/// Maven and Gradle leave pairs without one.
#[test]
fn the_orders_are_total_and_transitive() {
    let mut all: Vec<String> = Vec::new();
    for core in ["1", "1.0", "1.0.0", "1.0.1"] {
        for tail in [
            "",
            "-1",
            "-0",
            ".0",
            "-alpha",
            "-ALPHA",
            "-alpha.1",
            ".alpha.1",
            "a1",
            "-rc1",
            "-rc9",
            "-rc10",
            "-RC-1",
            ".rc.1",
            "-sp",
            ".sp.1",
            ".sp-1",
            "-jre8",
            ".jre8",
            ".redhat-1",
            "-dev",
            ".dev1",
            ".post1",
            ".post1.dev1",
            "a1.dev1",
            "-1-1",
            "-1.1",
            "+a",
            "+1",
            "-x.0",
            ".0.alpha.1",
            "-final",
            ".final.1",
            "--1",
        ] {
            all.push(format!("{core}{tail}"));
        }
    }
    for scheme in SCHEMES {
        let read: Vec<(&String, Version)> = all
            .iter()
            .filter_map(|t| Some((t, Version::read(scheme, t)?)))
            .collect();
        assert!(read.len() > 20, "{scheme:?}");
        let n = read.len();
        let orders: Vec<Vec<Option<Ordering>>> = read
            .iter()
            .map(|(_, a)| read.iter().map(|(_, b)| a.order(b)).collect())
            .collect();
        for i in 0..n {
            assert_eq!(orders[i][i], Some(Ordering::Equal));
            for j in 0..n {
                let (a, b) = (read[i].0, read[j].0);
                assert_eq!(orders[i][j], orders[j][i].map(Ordering::reverse), "{a} {b}");
                let partial = matches!(scheme, Scheme::Maven | Scheme::Gradle);
                assert!(partial || orders[i][j].is_some(), "{scheme:?} {a} {b}");
                for k in 0..n {
                    // From `i <= j <= k` follows `i <= k`, and `i < k` when
                    // one of the two is `<`.
                    let (Some(x), Some(y), Some(z)) = (orders[i][j], orders[j][k], orders[i][k])
                    else {
                        continue;
                    };
                    if x != Ordering::Greater && y != Ordering::Greater {
                        assert_eq!(z, x.then(y), "{scheme:?} {a} {b} {}", read[k].0);
                    }
                }
            }
        }
    }
}

#[test]
fn hostile_versions_do_not_panic() {
    let long = "9".repeat(10_000);
    let nested = "1-".repeat(128);
    let changing = "1a".repeat(128);
    for scheme in SCHEMES {
        for s in [
            "",
            " ",
            "-",
            ".",
            "+",
            "!",
            "1!",
            "!1",
            "1-",
            "1.",
            "1..",
            "1+",
            "\u{0}",
            "\u{ffff}",
            "1\u{e9}",
            "\u{661}.0",
            "1.0 beta",
            &long,
            &nested,
            &changing,
        ] {
            if let Some(v) = Version::read(scheme, s) {
                assert_eq!(v.order(&v), Some(Ordering::Equal), "{scheme:?} {s}");
                let _ = v.is_prerelease();
            }
        }
        assert!(Version::read(scheme, &long).is_none());
    }
}

#[test]
fn prereleases() {
    let is = |scheme, s: &str| Version::read(scheme, s).unwrap().is_prerelease();
    for (scheme, pre, not) in [
        (Scheme::Npm, "1.0.0-final", "1.0.0+x"),
        (Scheme::Pypi, "1.0.post1.dev1", "1.0.post1"),
        (Scheme::Maven, "5.0.0-SNAPSHOT", "5.0.0.jre8"),
        (Scheme::Maven, "5.0.0.Alpha-1", "5.0.0.Final"),
        (Scheme::Nuget, "1.0-x", "1.0.0.1"),
        (Scheme::Bazel, "1.0-x", "1.0.bcr.1"),
    ] {
        assert!(is(scheme, pre), "{pre}");
        assert!(!is(scheme, not), "{not}");
    }
}

/// Tags of every shape, for [`TagRank`].
fn tags() -> Vec<String> {
    let mut all = vec!["2.14.1-alpha".to_string(), "2.14.1.redhat-1".to_string()];
    for core in ["1", "v1.0", "1.0.0", "1.0.1", "1.1", "10", "0", "2.14.1"] {
        for end in [
            "",
            "-1",
            "-0",
            "-alpha",
            "-ALPHA",
            "-alpha.1",
            "a1",
            "-rc1",
            "-rc9",
            "-rc10",
            "-RC-1",
            "_rc1",
            "-sp",
            ".SP1",
            "-jre8",
            ".redhat-1",
            "-dev",
            "-1-1",
            "+a",
            ".x",
            "-final",
            "--1",
            "-a-",
            "-snapshot",
        ] {
            all.push(format!("{core}{end}"));
        }
    }
    all
}

#[test]
fn the_rank_of_tags_is_a_total_order() {
    let all = tags();
    let ranks: Vec<TagRank> = all.iter().map(|t| TagRank::read(t).unwrap()).collect();
    for a in &ranks {
        for b in &ranks {
            assert_eq!(a.cmp(b), b.cmp(a).reverse());
            assert_eq!(a.cmp(b) == Ordering::Equal, a == b);
            for c in &ranks {
                assert!(!(a <= b && b <= c) || a <= c);
            }
        }
    }
    let ascending = [
        "0",
        "1.0-alpha",
        "1.0-alpha.1",
        "1.0a2",
        "1.0-beta",
        "1.0-M1",
        "1.0-rc9",
        "1.0_rc10",
        "1.0-SNAPSHOT",
        "1.0",
        "1.0-sp1",
        "1.0-jre",
        "1.0-1",
        "1.0.1",
        "1.9",
        "v1.10",
        "20",
    ];
    for w in ascending.windows(2) {
        assert!(TagRank::read(w[0]) < TagRank::read(w[1]), "{w:?}");
    }
    for same in [
        ["1", "v1.0.0"],
        ["1.0.RELEASE", "1.0"],
        ["1.0-CR1", "1.0rc1"],
    ] {
        assert_eq!(TagRank::read(same[0]), TagRank::read(same[1]), "{same:?}");
    }
    for none in ["", "v", "nightly", "release-1", "1\u{e9}", &"1".repeat(300)] {
        assert!(TagRank::read(none).is_none(), "{none}");
    }
    for odd in [
        "1-",
        "1.",
        "1..",
        "1+",
        "0.0",
        &"1a".repeat(128),
        &"0.".repeat(128),
    ] {
        assert!(TagRank::read(odd).is_some(), "{odd}");
    }
}
