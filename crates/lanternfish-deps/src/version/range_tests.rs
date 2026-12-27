//! Ranges against versions, and [`compat`].

use super::*;

fn r(e: Ecosystem, s: &str) -> Range {
    parse_range(e, s).unwrap_or_else(|| panic!("{e:?} {s}"))
}

/// Whether a version lies in a range, which must be certain.
fn within(e: Ecosystem, range: &str, version: &str) -> bool {
    let v = Version::parse(e, version).unwrap_or_else(|| panic!("{e:?} {version}"));
    r(e, range)
        .place(&v)
        .unwrap_or_else(|| panic!("{e:?} {range} {version}"))
}

fn place(e: Ecosystem, range: &str, version: &str) -> Option<bool> {
    r(e, range).place(&Version::parse(e, version)?)
}

fn admits(e: Ecosystem, range: &str, version: &str) -> Option<bool> {
    r(e, range).admits(&Version::parse(e, version)?)
}

#[test]
fn npm_ranges() {
    let n = Ecosystem::Npm;
    assert!(within(n, "^1.6.0", "1.7.9"));
    assert!(!within(n, "^1.6.0", "2.0.0"));
    assert!(within(n, "^0.2.3", "0.2.9"));
    assert!(!within(n, "^0.2.3", "0.3.0"));
    assert!(within(n, "~1.2.3", "1.2.9"));
    assert!(!within(n, "~1.2.3", "1.3.0"));
    assert!(within(n, ">=1.0.0 <2", "1.5.0"));
    assert!(within(n, ">= 1.0.0 < 2", "1.5.0"));
    assert!(within(n, "1.x || ^3", "3.1.0"));
    assert!(!within(n, "1.x || ^3", "2.1.0"));
    assert!(within(n, "1.2.3 - 2.3", "2.3.9"));
    assert!(within(n, "*", "9.9.9"));
    assert!(within(n, "1.2.3", "1.2.3"));
    assert!(parse_range(n, "workspace:*").is_none());
    assert!(parse_range(n, "latest").is_none());
}

#[test]
fn cargo_go_pypi_maven_nuget() {
    assert!(within(Ecosystem::Cargo, "1.0", "1.0.219"));
    assert!(!within(Ecosystem::Cargo, "1.0", "2.0.0"));
    assert!(within(Ecosystem::Cargo, ">=1.2, <1.5", "1.4.0"));
    assert!(within(Ecosystem::Cargo, "=1.2.3", "1.2.3"));
    assert!(within(Ecosystem::Go, "v0.17.0", "v0.18.0"));
    assert!(!within(Ecosystem::Go, "v0.17.0", "v0.16.0"));
    let p = Ecosystem::Pypi;
    assert!(within(p, ">=2.31,<3", "2.32.3"));
    assert!(within(p, "~=2.2", "2.9"));
    assert!(!within(p, "~=2.2", "3.0"));
    assert!(within(p, "==1.4.*", "1.4.7"));
    assert!(!within(p, ">=1, !=1.5", "1.5"));
    let m = Ecosystem::Maven;
    assert!(within(m, "[4.12,)", "5.0"));
    assert!(!within(m, "(,1.0]", "1.0.1"));
    assert!(within(m, "[1.5]", "1.5.0"));
    assert!(within(m, "[1,2),[3,4)", "3.5"));
    assert!(!within(m, "[1,2),[3,4)", "2.5"));
    assert!(within(m, "5.5.1", "5.5.1"));
    assert!(parse_range(m, "${okhttp.version}").is_none());
    let g = Ecosystem::Nuget;
    assert!(within(g, "13.0.1", "13.0.3"));
    assert!(within(g, "[13.0.1]", "13.0.1"));
    assert!(!within(g, "[13.0.1]", "13.0.3"));
    assert!(within(g, "13.*", "13.0.3"));
}

#[test]
fn intersections() {
    let n = Ecosystem::Npm;
    assert!(r(n, "^1.2").intersects(&r(n, ">=1.5 <3")));
    assert!(!r(n, "^1.2").intersects(&r(n, ">=2")));
    assert!(!r(n, "<1").intersects(&r(n, ">=1")));
    assert!(r(n, "<=1").intersects(&r(n, ">=1")));
}

#[test]
fn compat_notes() {
    let (c, note) = compat(
        Ecosystem::Maven,
        Rules::Ecosystem,
        Some("4.12.0"),
        None,
        Some("5.0.0-SNAPSHOT"),
    );
    assert_eq!(c, Compat::Outside);
    assert!(note.unwrap().contains("pre-release"));
    let (c, _) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some("^5.0.0"),
        Some("5.1.0"),
        Some("5.1.0"),
    );
    assert_eq!(c, Compat::Satisfies);
    let (c, _) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some("^4"),
        None,
        Some("5.1.0"),
    );
    assert_eq!(c, Compat::Outside);
    let (c, _) = compat(Ecosystem::Go, Rules::Ecosystem, Some("v0.10.0"), None, None);
    assert_eq!(c, Compat::Unknown);
    let (c, _) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some("catalog:"),
        None,
        Some("1.0.0"),
    );
    assert_eq!(c, Compat::Unknown);
}

#[test]
fn hostile_inputs_do_not_panic() {
    let long = "9".repeat(10_000);
    let deep = "[".repeat(1000);
    let weird = [
        "",
        " ",
        "^",
        "~",
        ">=",
        "||",
        " - ",
        "[,]",
        "(,)",
        "[1,",
        "1.2.3.4.5.6.7.8.9",
        "99999999999999999999",
        "^18446744073709551615",
        ".*",
        "==.*",
        "~=1",
        "\u{0}\u{ffff}",
        &long,
        &deep,
    ];
    for e in Ecosystem::ALL {
        for s in weird {
            let _ = parse_range(e, s);
            let _ = parse_query_range(e, s);
            let _ = compat(e, Rules::Ecosystem, Some(s), Some(s), Some(s));
        }
    }
    // Bumping u64::MAX fails cleanly.
    assert!(parse_range(Ecosystem::Npm, "^18446744073709551615").is_none());
}

#[test]
fn prerelease_identifiers_compare_numerically() {
    // SemVer §11: beta.15 > beta.8 (was a text comparison).
    assert!(within(Ecosystem::Npm, "^1.2.0-beta.8", "1.2.0-beta.15"));
    assert!(within(Ecosystem::Cargo, "2.0.0-rc.9", "2.0.0-rc.15"));
    assert!(!within(Ecosystem::Npm, "^1.2.0-beta.8", "1.2.0-beta.7"));
}

#[test]
fn partial_versions_after_le_gt_eq_cover_what_they_name() {
    // Cargo / npm: `<=1` is `<2.0.0`, `>1.2` is `>=1.3.0`, `=1.80` is 1.80.x.
    assert!(within(Ecosystem::Cargo, ">=0.9, <=1", "1.0.6"));
    assert!(!within(Ecosystem::Cargo, ">=0.9, <=1", "2.0.0"));
    assert!(within(Ecosystem::Npm, ">1.2", "1.3.0"));
    assert!(!within(Ecosystem::Npm, ">1.2", "1.2.9"));
    assert!(within(Ecosystem::Cargo, "=1.80", "1.80.1"));
    assert!(!within(Ecosystem::Cargo, "=1.80", "1.81.0"));
    // PEP 440 pads with zeros instead: `<=1` is `<=1.0`.
    assert!(!within(Ecosystem::Pypi, "<=1", "1.0.6"));
}

#[test]
fn an_operator_before_a_wildcard_counts() {
    for e in [Ecosystem::Npm, Ecosystem::Cargo] {
        for (range, inside, outside) in [
            ("<2.*", "1.9.9", "2.1.0"),
            ("<1.2.x", "1.1.9", "1.2.5"),
            ("<=1.*", "1.5.0", "2.0.0"),
            (">1.*", "2.0.0", "1.5.0"),
            (">1.2.*", "1.3.0", "1.2.9"),
            (">=1.*", "2.5.0", "0.9.0"),
            ("=1.*", "1.5.0", "2.0.0"),
            ("^1.2.*", "1.9.0", "1.1.0"),
            ("^0.2.*", "0.2.9", "0.3.0"),
            ("^0.*", "0.9.0", "1.0.0"),
            ("^0.0.*", "0.0.9", "0.1.0"),
            ("~1.*", "1.9.0", "2.0.0"),
            ("~1.2.*", "1.2.9", "1.3.0"),
            ("1.*", "1.9.0", "2.0.0"),
        ] {
            assert!(within(e, range, inside), "{e:?} {range} has {inside}");
            assert!(!within(e, range, outside), "{e:?} {range} lacks {outside}");
        }
    }
    assert!(within(Ecosystem::Cargo, ">=1.*, <2.*", "1.9.0"));
    assert!(within(Ecosystem::Npm, ">=1.* <2.*", "1.9.0"));
    assert!(!within(Ecosystem::Cargo, ">=1.*, <2.*", "2.0.0"));
    assert!(!within(Ecosystem::Npm, ">=1.* <2.*", "2.0.0"));
    // For npm these allow nothing; Cargo does not take them.
    for range in [">*", "<x", "> X"] {
        assert!(!within(Ecosystem::Npm, range, "1.0.0"), "{range}");
        assert!(!within(Ecosystem::Npm, range, "0.0.0"), "{range}");
        assert!(parse_range(Ecosystem::Cargo, range).is_none(), "{range}");
    }
    for range in [">=*", "<=x", "^*", "~x", "*"] {
        assert!(within(Ecosystem::Npm, range, "1.0.0"), "{range}");
    }
    // PEP 440 pads with zeros here too.
    assert!(within(Ecosystem::Pypi, ">=3.6.*", "3.9"));
    assert!(!within(Ecosystem::Pypi, "<3.*", "3.1"));
    assert!(!within(Ecosystem::Pypi, "<=3.*", "3.1"));
    // What a tool says of a dependency and the version its source has.
    let (c, _) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some(">=1.x"),
        None,
        Some("2.5.0"),
    );
    assert_eq!(c, Compat::Satisfies);
    let (c, _) = compat(
        Ecosystem::Cargo,
        Rules::Ecosystem,
        Some("<2.*"),
        None,
        Some("2.1.0"),
    );
    assert_eq!(c, Compat::Outside);
}

#[test]
fn pep440_post_releases_follow_their_release() {
    let p = Ecosystem::Pypi;
    assert!(within(p, ">=10.13", "10.13.0.post1"));
    assert!(within(p, "~=2.9.0", "2.9.0.post0"));
    assert!(!within(p, "<10.13.0", "10.13.0.post1"));
}

/// Qualifiers that Maven puts above the release, and long numbers.
#[test]
fn maven_ranges_follow_comparable_version() {
    let m = Ecosystem::Maven;
    assert!(within(m, "[1.0.0,2.0.0)", "1.0.0.SP1"));
    assert!(within(m, "[12.2.0,12.2.1)", "12.2.0.jre8"));
    assert!(within(m, "[1.0,1.1)", "1.0-1"));
    assert!(within(m, "[2.14.1,2.15)", "2.14.1.redhat-00001"));
    assert!(within(m, "[1.0,2.0)", "2.0-SNAPSHOT"));
    assert!(within(m, "[1.2,1.3)", "1.2.1234567890123456789"));
    assert!(!within(m, "(,1.2.3.4.5.6.7]", "1.2.3.4.5.6.8"));
    assert!(!within(m, "(,1.0.0]", "1.0.0.SP1"));
    // Maven has no order for the two: neither in nor out.
    assert_eq!(place(m, "[2.14.1.redhat-1,3)", "2.14.1-alpha"), None);
    for no_range in [
        "[1.0,2.0",
        "(1.0)",
        "[2.0,1.0]",
        "[1,2),",
        "[1,3),[2,4)",
        "[1,2)[3,4)",
        "1.+",
        "LATEST",
        "]1,2[",
    ] {
        assert!(parse_range(m, no_range).is_none(), "{no_range}");
    }
    assert!(parse_query_range(m, "[1,3),[2,4)").is_some());
}

#[test]
fn npm_and_cargo_ranges_follow_semver() {
    for e in [Ecosystem::Npm, Ecosystem::Cargo] {
        // rc10 is a text, and below rc9.
        assert!(!within(e, ">=1.0.0-rc9", "1.0.0-rc10"));
        assert!(within(e, "<1.0.0", "1.0.0-post.1"));
        assert!(within(e, "<1.0.0", "1.0.0-final"));
        assert!(!within(e, ">=1.0.0", "1.0.0-final"));
        // The next major version starts with its pre-releases.
        assert!(!within(e, "^1.0.0", "2.0.0-beta.1"));
        assert!(within(e, "<2.0.0", "2.0.0-beta.1"));
        // It lies there, and still nothing installs it for that range.
        assert!(within(e, "^1.0.0", "1.5.0-beta"));
        assert_eq!(admits(e, "^1.0.0", "1.5.0-beta"), Some(false));
        assert_eq!(admits(e, "^1.5.0-alpha", "1.5.0-beta"), Some(true));
        assert_eq!(admits(e, "^1.5.0-alpha", "1.6.0-beta"), Some(false));
    }
    let n = Ecosystem::Npm;
    // npm forgets what stands beside `*`.
    assert_eq!(admits(n, "* || 2.0.0-rc.1", "2.0.0-rc.1"), Some(false));
    assert_eq!(admits(n, ">=0 || 2.0.0-rc.1", "2.0.0-rc.1"), Some(false));
    // And `>=0.0.0`, as if it were not there.
    assert_eq!(admits(n, "0.x ~0.0.0-rc.1", "0.0.0-rc.1"), Some(true));
    assert_eq!(admits(n, "0.x ~0.0.0-rc.1", "0.0.0-beta"), Some(false));
    for no_range in [
        "1.2.3.4",
        "^1.2.3beta",
        ">=",
        "1.2.x-beta",
        ">2 <1",
        ">=1, <2",
    ] {
        assert!(parse_range(n, no_range).is_none(), "{no_range}");
    }
    let c = Ecosystem::Cargo;
    // A pre-release that one comparator names, and another with fewer than
    // three numbers.
    for (range, version, taken) in [
        ("=2.0.0-rc.1, <3", "2.0.0-rc.1", true),
        ("^1.2, >=1.2.0-alpha", "1.2.0-beta", true),
        (">1.2, >=1.3.0-alpha", "1.3.0-beta", true),
        (">=1.2, >=1.2.0-alpha", "1.2.0-beta", false),
        ("~1.2, >=1.2.5-alpha", "1.2.5-beta", false),
        ("1.2.*, >=1.2.5-alpha", "1.2.5-beta", false),
        ("<=1.2, >=1.2.5-alpha", "1.2.5-beta", false),
        ("<=1.3, >=1.2.5-alpha", "1.2.5-beta", true),
    ] {
        assert_eq!(admits(c, range, version), Some(taken), "{range} {version}");
    }
    assert!(!within(c, "1.1.*", "1.3.2"));
    assert!(within(c, "1.1", "1.3.2"));
    for no_range in ["1 2", "v1.0", "1 || 2", "*, 1", "1.*.2"] {
        assert!(parse_range(c, no_range).is_none(), "{no_range}");
    }
}

/// What advisories write is read in a question, not in a manifest.
#[test]
fn a_question_may_use_commas_and_blanks() {
    for (e, raw) in [
        (Ecosystem::Npm, ">= 1.0.0, < 2.0.0"),
        (Ecosystem::Cargo, ">=1.0.0 <2.0.0"),
        (Ecosystem::Go, ">= v1.0.0, < 2.0.0"),
        (Ecosystem::Pypi, ">= 1.0.0, < 2.0.0"),
        (Ecosystem::Nuget, "[0.1,0.2),[1.0.0,2.0.0)"),
        (Ecosystem::Maven, "[0.1,0.2),[1.0.0,2.0.0)"),
    ] {
        let range = parse_query_range(e, raw).unwrap_or_else(|| panic!("{e:?} {raw}"));
        for (v, inside) in [
            ("0.9.0", false),
            ("1.0.0", true),
            ("1.9.9", true),
            ("2.0.0", false),
        ] {
            let v = Version::parse(e, v).unwrap();
            assert_eq!(range.place(&v), Some(inside), "{e:?} {raw} {v:?}");
        }
    }
}

/// PEP 440 takes the pre-releases of `V` out of `<V` and its post-releases
/// out of `>V`. By the order they are in, so that a question about such a
/// version has no certain answer.
#[test]
fn where_pep440_and_its_order_disagree_nothing_is_certain() {
    let p = Ecosystem::Pypi;
    for (range, version) in [
        ("<1.0", "1.0rc1"),
        ("<1.0", "1.0.dev1"),
        ("<1.0.post1", "1.0.post1.dev1"),
        (">1.0", "1.0.post1"),
        (">1.0a1", "1.0a1.post1"),
    ] {
        assert_eq!(place(p, range, version), None, "{range} {version}");
        assert_eq!(admits(p, range, version), Some(false), "{range} {version}");
    }
    for (range, version) in [
        ("<1.0", "0.9rc1"),
        ("<1.0rc2", "1.0rc1"),
        ("<1.0.post1", "1.0rc1"),
        (">1.0a1", "1.0.post1"),
        (">1.0.post1", "1.0.post2"),
    ] {
        assert_eq!(place(p, range, version), Some(true), "{range} {version}");
        assert_eq!(admits(p, range, version), Some(true), "{range} {version}");
    }
    // `>=0.9,<=1.0rc1` has versions that `<1.0` does not take.
    assert!(!r(p, ">=0.9,<=1.0rc1").within(&r(p, "<1.0")));
    assert!(r(p, ">=0.9,<1.0").within(&r(p, "<1.0")));
    assert!(r(p, ">=0.8,<=0.9").within(&r(p, "<1.0")));
}

#[test]
fn pep440_specifiers() {
    let p = Ecosystem::Pypi;
    assert!(!within(p, ">=1,!=1.5", "1.5.0"));
    assert!(!within(p, ">=1,!=1.5.*", "1.5.3"));
    assert!(within(p, ">=1,!=1.5.*", "1.6"));
    assert!(within(p, "==1.5.*", "1.5rc1"));
    assert!(!within(p, "==1.5.*", "1.6.dev0"));
    assert!(within(p, "~=2.2.1", "2.2.9"));
    assert!(!within(p, "~=2.2.1", "2.3"));
    assert!(!within(p, ">=1.0", "1.0.dev1"));
    // Poetry.
    assert!(within(p, "^1.2", "1.9"));
    assert!(!within(p, "^1.2", "2.0rc1"));
    assert!(!within(p, "~1.2", "1.3"));
    assert!(within(p, "^1.2 || ^3", "3.1"));
    for no_range in [
        "===1.0",
        "~=1",
        ">=1.0+cu118",
        "1.0rc1.*",
        "<1 || >2",
        "1.0 beta",
    ] {
        assert!(parse_range(p, no_range).is_none(), "{no_range}");
    }
}

/// The local label of the found version counts only when one is wanted.
#[test]
fn local_labels() {
    let p = Ecosystem::Pypi;
    assert_eq!(same_version(p, "2.0.0", "2.0.0+cu118"), Some(true));
    assert_eq!(same_version(p, "2.0.0+cu118", "2.0.0"), Some(false));
    assert_eq!(same_version(p, "2.0.0+cu118", "2.0.0+cu121"), Some(false));
    assert_eq!(same_version(p, "2.0.0+CU118", "2.0+cu118"), Some(true));
    assert_eq!(same_version(p, "2.0.0", "latest"), None);
    for range in ["==2.0.0", "<=2.0.0", ">=2.0.0", "==2.0.*"] {
        assert!(within(p, range, "2.0.0+cu118"), "{range}");
    }
    assert!(!within(p, ">2.0.0", "2.0.0+cu118"));
    assert!(!within(p, "!=2.0.0", "2.0.0+cu118"));
    assert!(!within(p, "==2.0.0+cu118", "2.0.0+cu121"));
    // A pin that names no label may have installed the one asked about.
    assert_eq!(place(p, "==2.0.0+cu118", "2.0.0"), None);
    assert_eq!(admits(p, "==2.0.0+cu118", "2.0.0"), Some(false));
    // As sets: one label is a part of all.
    assert!(r(p, "==2.0.0+cu118").within(&r(p, "==2.0.0")));
    assert!(!r(p, "==2.0.0").within(&r(p, "==2.0.0+cu118")));
    assert!(r(p, "==2.0.0").intersects(&r(p, "==2.0.0+cu118")));
    assert!(!r(p, "==2.0.0+a").intersects(&r(p, "==2.0.0+b")));
}

#[test]
fn nuget_ranges() {
    let g = Ecosystem::Nuget;
    assert!(within(g, "[1.0.0,2.0.0)", "2.0.0-beta"));
    assert!(!within(g, "[1.0.0-RC,2)", "1.0.0-beta"));
    // Without a 1.x, `1.*` takes what is above.
    assert!(within(g, "1.*", "2.0"));
    assert!(!within(g, "1.*", "0.9"));
    for no_range in ["(,)", "(1.0)", "[1,2),[3,4)", "1.0-*", "[1.*,2)", "$(V)"] {
        assert!(parse_range(g, no_range).is_none(), "{no_range}");
    }
}

/// A path without a major version in it has v0, v1 and `+incompatible`.
#[test]
fn go_requirements() {
    let g = Ecosystem::Go;
    assert_eq!(admits(g, "v0.17.0", "v1.2.0"), Some(true));
    assert_eq!(admits(g, "v1.2.0", "v2.0.0"), Some(false));
    assert_eq!(admits(g, "v1.2.0", "v4.0.0+incompatible"), Some(true));
    assert_eq!(admits(g, "v2.1.0", "v3.0.0"), Some(false));
    assert_eq!(admits(g, "v0.17.0", "v0.18.0-rc.1"), Some(true));
    let below = |range: &str| {
        let v = Version::parse(g, "v0.40.0-rc.1").unwrap();
        parse_query_range(g, range).unwrap().place(&v)
    };
    assert_eq!((below("<0.40"), below("<0.40.0")), (Some(true), Some(true)));
    // As a set, no version above is ruled out.
    let above = parse_query_range(g, ">=v4.0.0").unwrap();
    assert!(r(g, "v1.2.0").intersects(&above));
    assert!(!r(g, "v2.1.0").intersects(&above));
}

/// A lock that cannot be read is not silently passed over for the
/// constraint.
#[test]
fn compat_cannot_tell_of_an_unreadable_lock() {
    let (c, note) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some("^1.0.0"),
        Some("github:a/b"),
        Some("1.2.0"),
    );
    assert_eq!(c, Compat::Unknown);
    assert!(note.unwrap().contains("not comparable"));
    let (c, note) = compat(
        Ecosystem::Npm,
        Rules::Ecosystem,
        Some("^1.0.0"),
        None,
        Some("1.5.0-beta"),
    );
    assert_eq!(c, Compat::Outside);
    assert!(note.unwrap().contains("not admitted by declared"));
    let p = Ecosystem::Pypi;
    let (c, _) = compat(
        p,
        Rules::Ecosystem,
        None,
        Some("2.0.0+cu118"),
        Some("2.0.0"),
    );
    assert_eq!(c, Compat::Satisfies);
}

/// npm reads numbers up to 9007199254740991 and refuses a range whose end it
/// cannot write down.
#[test]
fn npm_numbers_at_the_limit() {
    let n = Ecosystem::Npm;
    let max = "9007199254740991.0.0";
    assert_eq!(admits(n, ">=9007199254740991.0.0", max), Some(true));
    assert_eq!(admits(n, "<=9007199254740990", max), Some(false));
    for range in [
        "^9007199254740991.0.0",
        "~1.9007199254740991.0",
        "9007199254740991",
        ">9007199254740991",
        "<=1.9007199254740991",
        "9007199254740992.0.0",
        "1.0.0 || ^9007199254740991.0.0",
        "1.0.0 || >2.0.0 <1.0.0 ^9007199254740991.0.0",
        ">2.0.0 <1.0.0 ^9007199254740991.0.0",
    ] {
        assert!(parse_range(n, range).is_none(), "{range}");
    }
    // Two numbers that are one to npm.
    let range = ">1.0.0-9007199254740992";
    assert_eq!(admits(n, range, "1.0.0-9007199254740993"), None);
    assert_eq!(admits(n, range, "1.0.0-9007199254740996"), Some(true));
    let cargo = Ecosystem::Cargo;
    let range = ">1.0.0-9007199254740992";
    assert_eq!(admits(cargo, range, "1.0.0-9007199254740993"), Some(true));
}

/// Nothing satisfies `>2 <1`, and an empty alternative is any release.
#[test]
fn npm_empty_ranges_and_prereleases() {
    let n = Ecosystem::Npm;
    for range in [">2.0.0 <1.0.0", "<0.0.0-0", ">1.0.0-rc.1 <1.0.0-rc.1"] {
        let answer = parse_range(n, range).and_then(|r| {
            let v = Version::parse(n, "1.0.0-rc.1")?;
            r.admits(&v)
        });
        assert_ne!(answer, Some(true), "{range}");
    }
    for range in ["1.0.0-rc.1 ||", "|| ^1.0.0-rc.1", "*"] {
        assert_eq!(admits(n, range, "1.0.0-rc.1"), Some(false), "{range}");
        assert_eq!(admits(n, range, "3.0.0"), Some(true), "{range}");
    }
}

/// An interval without a version in it is no range of NuGet's or Maven's.
#[test]
fn an_interval_with_nothing_in_it_settles_nothing() {
    for e in [Ecosystem::Nuget, Ecosystem::Maven] {
        for range in [
            "(1,1)",
            "[1,1)",
            "(1,1]",
            "(1.0,1.0.0)",
            "[2,1]",
            "(,1),(1,1)",
        ] {
            assert!(parse_range(e, range).is_none(), "{e:?} {range}");
            assert!(parse_query_range(e, range).is_none(), "{e:?} {range}");
        }
        assert_eq!(place(e, "[1,1]", "1.0"), Some(true));
        assert_eq!(place(e, "[1,1]", "1.1"), Some(false));
    }
}

/// `ComparableVersion` puts `3.SP-1` below `3.SP1`, and Maven's resolver,
/// which judges ranges, takes them for one version.
#[test]
fn maven_bounds_with_letters_need_both_rules_of_maven() {
    let m = Ecosystem::Maven;
    assert_eq!(place(m, "(,3.SP1)", "3.SP-1"), None);
    assert_eq!(place(m, "[3.SP1,)", "3.SP-1"), None);
    assert_eq!(place(m, "[1,2.10.redhat-1]", "2.10-foo"), None);
    assert_eq!(place(m, "(,1.1)", "1-1"), None);
    for (range, version, want) in [
        ("[1,3.SP1)", "3", true),
        ("[1,3.SP1)", "3.Final", true),
        ("[1,3.SP1)", "3.RC1", true),
        ("[1,3.SP1)", "3.SP1", false),
        ("[1,3.SP1)", "3-sp-1", false),
        ("[1,3.SP1)", "3.SP2", false),
        ("[1,3.SP1)", "3.1", false),
        ("[1,3.SP1)", "3.0.1", false),
        ("(3.SP1,4)", "3.1-alpha", true),
        ("(3.SP1,4)", "4-alpha", true),
    ] {
        assert_eq!(place(m, range, version), Some(want), "{range} {version}");
    }
    // The bounds of one range too.
    assert!(parse_range(m, "[3.SP-1,3.SP1]").is_none());
}

/// `<2` has none of `2+cpu`, and `!=2+cpu` has `2` and every other label.
#[test]
fn a_local_label_beside_the_same_version_without_one() {
    let p = Ecosystem::Pypi;
    for (range, version, want) in [
        ("<2,!=2+cpu", "2.0", false),
        ("<2,!=2+cpu", "1.9", true),
        (">2,!=2+cpu", "2.0", false),
        (">=2,!=2+cpu", "2.0", true),
        (">=2,!=2+cpu", "2.0+cpu", false),
        (">=2,!=2+cpu", "2.0+cu118", true),
        (">1.0,>=2.0,!=2+cpu", "2", true),
        ("<=2,!=2+cpu", "2", true),
        ("<=2,==2+cpu", "2+cpu", true),
        ("<=2,==2+cpu", "2", false),
    ] {
        assert_eq!(admits(p, range, version), Some(want), "{range} {version}");
    }
    // `===` compares texts.
    assert!(parse_range(p, "===1.0").is_none());
}

fn asked(range: &str) -> Asked {
    Asked::parse(Ecosystem::Maven, range).unwrap()
}

#[test]
fn a_gradle_module_meets_a_range_by_both_orders() {
    let g = Rules::Gradle;
    let a = asked("(,1.0.0]");
    assert_eq!(a.version(Rules::Ecosystem, "1.0.0.SP1"), Some(false));
    assert_eq!(a.version(g, "1.0.0.SP1"), None);
    assert_eq!(a.version(g, "1.0.1"), Some(false));
    assert_eq!(a.version(g, "0.9"), Some(true));
    assert_eq!(a.at_least(Rules::Ecosystem, "1.0.0.SP1"), Some(false));
    assert_eq!(a.at_least(g, "1.0.0.SP1"), None);
    assert_eq!(a.at_least(g, "1.0.1"), Some(false));
    assert_eq!(a.constraint(g, ">=1.0.0.SP1"), None);
    assert_eq!(a.constraint(g, "[1.0.0.SP1,2.0)"), None);
    assert_eq!(a.constraint(g, "(,0.5]"), None);
    assert_eq!(a.constraint(g, "1.+"), None);
    assert_eq!(a.meets(g, "1.0.0.SP1"), None);
    assert_eq!(a.meets(g, "0.5"), Some(true));
    assert_eq!(a.meets(g, "2.0"), Some(false));
    // Gradle has the ends the other way round.
    let turned = asked("[1.0.0,1.0.0.SP1]");
    assert_eq!(turned.version(Rules::Ecosystem, "1.0.0"), Some(true));
    for v in ["1.0.0", "0.1", "9"] {
        assert_eq!(turned.version(g, v), None);
    }
    // A minimum above the numbers of both ends is clear of them.
    assert_eq!(turned.at_least(g, "1.0.0"), None);
    assert_eq!(turned.at_least(g, "0.1"), None);
    assert_eq!(turned.at_least(g, "9"), Some(false));
}

#[test]
fn the_manifest_says_whose_rules_apply() {
    let of = |m| Rules::of(Ecosystem::Maven, m);
    assert_eq!(of("a/pom.xml"), Rules::Ecosystem);
    assert_eq!(of("a/build.gradle.kts"), Rules::Gradle);
    assert_eq!(of("settings.gradle"), Rules::Gradle);
    assert_eq!(of("gradle/deps.gradle"), Rules::Gradle);
    assert_eq!(of("deps.unknown"), Rules::Either);
    assert_eq!(Rules::of(Ecosystem::Npm, "package.json"), Rules::Ecosystem);
}

/// `count` versions of up to seven numbers with words between and after them.
fn odd_versions(count: usize) -> Vec<String> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut pick = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).unwrap() % n
    };
    let words = [
        "alpha", "beta", "M1", "rc", "RC2", "SNAPSHOT", "Final", "GA", "sp", "SP1", "jre", "dev",
        "x", "redhat-1", "1", "0",
    ];
    let mut out = Vec::new();
    while out.len() < count {
        let mut v = (1 + pick(2)).to_string();
        for _ in 0..pick(7) {
            v.push(if pick(5) == 0 { '-' } else { '.' });
            v.push_str(["0", "0", "1", "2", "10"][pick(5)]);
        }
        for _ in 0..pick(3) {
            v.push_str(["-", "-", ".", "", "_"][pick(5)]);
            v.push_str(words[pick(words.len())]);
        }
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// What is said of a minimum in a Gradle build holds for every version that
/// Gradle takes over it, whatever its form.
#[test]
fn an_answer_about_a_gradle_minimum_holds_for_all_it_allows() {
    let mut all = odd_versions(130);
    for v in [
        "1.2.1",
        "1.2.1.0.M1",
        "2.1-1",
        "2.1-1.0-rc",
        "2.1.0-alpha",
        "1-3",
        "1.2-4",
    ] {
        all.push(v.to_string());
    }
    let read = |s: &String| Version::read(Scheme::Gradle, s).unwrap();
    let less = Some(std::cmp::Ordering::Less);
    let parsed: Vec<Version> = all.iter().map(read).collect();
    // For each minimum, what may win over it and what a range from it takes.
    let allowed: Vec<Vec<(bool, bool)>> = parsed
        .iter()
        .map(|l| {
            let of = |v: &Version| (v.wins_over(l) != less, v.order(l) != less);
            parsed.iter().map(of).collect()
        })
        .collect();
    let (mut certain, mut maybe) = (0, 0);
    for end in &all {
        for range in [
            format!("(,{end}]"),
            format!("(,{end})"),
            format!("[{end},)"),
            format!("({end},)"),
        ] {
            let a = asked(&range);
            let places: Vec<Option<bool>> =
                (all.iter().map(|v| a.version(Rules::Ecosystem, v))).collect();
            for (least, allowed) in all.iter().zip(&allowed) {
                let minimum = a.constraint(Rules::Gradle, least);
                let from = a.constraint(Rules::Gradle, &format!("[{least},99)"));
                if minimum.is_none() {
                    // What a range allows is more than what a minimum does.
                    assert_eq!(from, None, "{range} [{least},99)");
                    maybe += 1;
                    continue;
                }
                certain += 1;
                for ((v, got), (wins, taken)) in all.iter().zip(&places).zip(allowed) {
                    if *wins {
                        assert_ne!(*got, minimum.map(|p| !p), "{range} >={least} {v}");
                    }
                    if from.is_some() && *taken {
                        assert_ne!(*got, from.map(|p| !p), "{range} [{least},99) {v}");
                    }
                }
            }
        }
    }
    // Near a third: half of all pairs are the other way round.
    assert!(certain * 5 > maybe * 2, "{certain} {maybe}");
}

/// The number of parts has no part in it.
#[test]
fn a_gradle_minimum_may_lose_to_a_prerelease_of_more_numbers() {
    let g = Rules::Gradle;
    let mut v = "1".to_string();
    for _ in 0..40 {
        v.push_str(".1");
        let next = format!("{v}.1");
        assert_eq!(asked(&format!("(,{v})")).constraint(g, &v), None, "{v}");
        assert_eq!(asked(&format!("[{v},)")).constraint(g, &v), None, "{v}");
        let below = asked(&format!("(,{v}]"));
        assert_eq!(below.constraint(g, &next), Some(false), "{next}");
        let above = asked(&format!("[{v},)"));
        assert_eq!(above.constraint(g, &next), Some(true), "{next}");
    }
    for (range, least, want) in [
        ("(,1.2.1)", "1.2.1", None),
        ("(,2.1]", "2.1-1", None),
        ("(,2.1-1)", "2.1-1", None),
        ("(,2.0]", "2.1-1", Some(false)),
        ("(,1.2.3)", "1.2.5", Some(false)),
        ("[1.2.3,)", "1.2.5", Some(true)),
        ("[1.2.3,2)", "1.2.5", None),
        ("(,1.2.3)", "1.2-4", None),
        ("(,1.0)", "0.9", None),
        // One rule of Maven has `1.1-10` above `1.1.3`.
        ("(,1.1-10.0-M1)", "1.1.3", None),
        // Of a range Gradle takes `1-7`, and of two versions never.
        ("(,1.2.3)", "[1.2.5,2)", None),
        ("(,0.9]", "[1.2.5,2)", Some(false)),
        // One number of a range counts, and all of a version in brackets.
        ("(,1.2]", "[1.3.1,2)", None),
        ("[1.2,)", "[1.3.1,2)", None),
        ("(,1.2]", "[1.3.1]", Some(false)),
        ("[1.2,)", "[1.3.1]", Some(true)),
        ("(,1.3.1]", "[1.3.1]", None),
        ("(,0.9]", "[1.2,2),[3,4)", None),
        // One part of a union may have all of them, and only all parts none.
        ("(,1.0],[2.0,)", "3.0", Some(true)),
        ("(,1.0],[2.0,)", "1.5", None),
        ("[0.5,0.9],[2.0,3.0]", "1.5", None),
        ("[0.5,0.9],[1.0,1.2]", "1.5", Some(false)),
        ("(,1.2.3)", "]1.2.5,2)", None),
        ("(,0.9]", "]1.2.5,2)", Some(false)),
        ("[0.9,)", "]1.2.5,2)", Some(true)),
    ] {
        assert_eq!(asked(range).constraint(g, least), want, "{range} {least}");
    }
}

/// Which of two requested versions Gradle 8.14.3 resolves to.
#[test]
fn gradle_compares_the_bases_of_two_versions_first() {
    let winner = |a: &str, b: &str| {
        let read = |s| Version::read(Scheme::Gradle, s).unwrap();
        read(a).wins_over(&read(b))
    };
    for (high, low) in [
        ("1.2.1.0.M1", "1.2.1"),
        ("2.1-1.0-rc", "2.1-1"),
        ("2.1.0-alpha", "2.1-1"),
        ("1.2.1", "1-3"),
        ("1.2.3", "1.2-4"),
        ("1.5", "1.5-rc"),
        ("1.5.0-rc", "1.5"),
        ("1.5-rc", "1.2.1"),
    ] {
        assert_eq!(
            winner(high, low),
            Some(std::cmp::Ordering::Greater),
            "{high} {low}"
        );
        assert_eq!(
            winner(low, high),
            Some(std::cmp::Ordering::Less),
            "{high} {low}"
        );
    }
    // Of a release and a snapshot of its numbers, the release.
    let less = Some(std::cmp::Ordering::Less);
    assert_eq!(winner("1.5-1-SNAPSHOT", "1.5"), less);
    assert_eq!(winner("1.5", "1.5-1-SNAPSHOT").map(|o| o.reverse()), less);
    assert_eq!(winner("1.5", "1.5-1-snapshot"), less);
    // Equal but for their text: the one that comes first.
    assert_eq!(winner("1.5", "1.05"), None);
    assert_eq!(winner("1.5-1", "1.5_1"), None);
    assert_eq!(winner("1.5-1", "1.05"), None);
    // The status of the module decides, and nothing here knows it.
    assert_eq!(winner("1.5-1SNAPSHOT", "1.5-alpha"), None);
    assert_eq!(winner("1.5-xSNAPSHOT", "1.5-1"), less);
    // A snapshot of Maven that is the highest stays, and of two snapshots
    // the higher one.
    let greater = Some(std::cmp::Ordering::Greater);
    assert_eq!(winner("1.5-SNAPSHOT", "1.5-alpha"), greater);
    assert_eq!(winner("1.5-1SNAPSHOT", "1.5-SNAPSHOT"), greater);
    // One build of a snapshot is a snapshot.
    assert_eq!(winner("1.5-20240101.123456-7", "1.5"), less);
    assert_eq!(winner("1.5-20240101.123456-7", "1.5-SNAPSHOT"), greater);
    assert_eq!(winner("1.5-20240101.123456-7", "1.5-rc"), greater);
    assert_eq!(winner("1.5-2024010.123456-7", "1.5"), greater);
    assert_eq!(winner("1.5-20240101.12345-7", "1.5"), greater);
    assert_eq!(winner("1.5-20240101.123456-x", "1.5"), greater);
    // `3-` has the parts of `3` and is no release.
    assert_eq!(winner("3-6-SNAPSHOT", "3-"), greater);
    assert_eq!(winner("3-6-SNAPSHOT", "3"), less);
    assert_eq!(winner("3-", "3"), None);
    // `1.` and `1` are two bases with the same parts.
    assert_eq!(winner("1.", "1-SNAPSHOT"), None);
}

/// A declared version in a Gradle build is a minimum: a higher one that is
/// published satisfies it.
#[test]
fn compat_of_a_gradle_version_is_that_of_a_minimum() {
    let of = |declared: &str, published| {
        compat(
            Ecosystem::Maven,
            Rules::Gradle,
            Some(declared),
            None,
            Some(published),
        )
        .0
    };
    use Compat::{Outside, Satisfies, Unknown};
    for (declared, published, want) in [
        ("1.5", "1.6", Satisfies),
        ("1.5", "1.5", Satisfies),
        ("1.5", "1.4", Outside),
        ("1.5", "1.5.1-rc", Satisfies),
        // Gradle takes it, and Maven has it below.
        ("1.5", "1.5.0-rc", Unknown),
        ("2.1-1", "2.1.0-alpha", Unknown),
        // The two rules of Maven differ on it.
        ("1.2.3", "1.2-4", Unknown),
        // Between a release and a snapshot of its numbers Gradle keeps the
        // release, also where the snapshot is the higher one.
        ("1.5", "1.5-1-SNAPSHOT", Outside),
        ("1.5", "1.5-1.SNAPSHOT", Outside),
        ("1.5", "1.5-1", Satisfies),
        ("1.5", "1.6-SNAPSHOT", Satisfies),
        ("1.5-1", "1.5-2-SNAPSHOT", Satisfies),
        ("1.5-1-snapshot", "1.5-1-snapshot-1-SNAPSHOT", Satisfies),
        // Gradle takes the release, and Maven has it below.
        ("1.5-20240101.123456-7", "1.5", Unknown),
        ("1.5", "1.5-20240101.123456-7", Outside),
        ("3-", "3-6-SNAPSHOT", Satisfies),
        // All of it is the base of this one: it is a snapshot of nothing.
        ("1.5.SNAPSHOT", "1.5.SNAPSHOT", Satisfies),
        ("1.5-1-xSNAPSHOT", "1.5-1-0", Unknown),
        // Neither is above the other: Gradle keeps the one it meets first.
        ("1.5", "1.05", Unknown),
        ("1.5-1", "1.5_1", Unknown),
        ("1.5!!", "1.5", Satisfies),
        ("1.5!!", "1.6", Outside),
        ("strictly=1.5", "1.6", Outside),
        ("strictly=1.5;prefer=1.4", "1.5", Satisfies),
        // A strict range takes the preferred version, and one outside of the
        // range is not looked at.
        ("strictly=[1.0,2.0);prefer=1.5", "1.6", Outside),
        ("strictly=[1.0,2.0);prefer=1.5", "1.4", Outside),
        ("strictly=[1.0,2.0);prefer=1.5", "1.5", Satisfies),
        ("strictly=[1.0,2.0);prefer=1.5", "2.1", Outside),
        ("[1.0,2.0)!!;prefer=1.5", "1.6", Outside),
        ("strictly=[1.0,2.0);prefer=2.5", "1.6", Satisfies),
        ("strictly=[1.0,2.0);prefer=2.5", "2.5", Outside),
        ("strictly=[1.0,2.0);prefer=?", "1.6", Unknown),
        // Beside anything else what is preferred changes nothing.
        ("require=[1.0,2.0);prefer=1.5", "1.6", Satisfies),
        ("require=1.4;prefer=1.6", "1.5", Satisfies),
        ("require=1.4;prefer=1.6", "1.3", Outside),
        ("strictly=[1.0,2.0)", "2.1", Outside),
        ("force=1.5", "1.6", Outside),
        ("force=1.5", "1.5", Satisfies),
        ("[1.0,2.0)", "1.6", Satisfies),
        ("[1.0,2.0)", "2.1", Outside),
        // An open upper end leaves out all that starts with its text.
        ("[1.0,2.0)", "2.0-SNAPSHOT", Outside),
        ("[1.0,2.0)", "2.0-rc-1", Outside),
        ("[1.0,2.0]", "2.0-SNAPSHOT", Satisfies),
        ("[1.0,2.0)", "1.9-SNAPSHOT", Satisfies),
        ("(,2.0)", "2.0-SNAPSHOT", Outside),
        ("strictly=[1.0,2.0)", "2.0-SNAPSHOT", Outside),
        ("[1.0,2.0)!!", "2.0-SNAPSHOT", Outside),
        // One version in brackets is a minimum, and strict only by `strictly`.
        ("[1.5]", "1.6", Satisfies),
        ("[1.5,1.5]", "1.6", Satisfies),
        ("[1.5]", "1.4", Outside),
        ("[1.5]", "1.5", Satisfies),
        ("strictly=[1.5]", "1.6", Outside),
        // A blank may come before the version and not after it.
        ("[ 1.5]", "1.6", Satisfies),
        ("[1.5 ]", "1.5", Unknown),
        ("[1.5 ]", "1.4", Unknown),
        ("[1.5 , 1.7 ]", "1.6", Satisfies),
        ("[1 .5,1.7]", "1.6", Unknown),
        // Another bracket at an end leaves nothing in between.
        ("]1.5,1.5]", "1.6", Unknown),
        ("[1.5,1.5[", "1.6", Unknown),
        ("[1.5,1.5)", "1.6", Unknown),
        ("(1.5,1.5]", "1.6", Unknown),
        // Gradle has no unions, and no such ends.
        ("[1.0,2.0),[3.0,4.0)", "2.5", Unknown),
        ("[1.0,2.0),[3.0,4.0)", "1.5", Unknown),
        ("[,1.5]", "1.6", Unknown),
        ("[1.5,]", "1.4", Unknown),
        // A strict version is that text.
        ("strictly=2.1", "2.01", Outside),
        ("strictly=2.1", "2.1.0", Outside),
        ("2.1!!", "2.01", Outside),
        ("force=2.1", "2.01", Outside),
        ("strictly=2.1", "${v}", Unknown),
        // `!!` counts at the end of a notation, and else is a part of the text.
        ("2.1!!", "2.1", Satisfies),
        ("strictly=2.1!!", "2.1", Unknown),
        ("force=2.1!!", "2.1", Unknown),
        ("require=2.1!!", "2.2", Unknown),
        // Where a condition decides, each way it can go has to agree.
        ("1.4 | strictly=1.5", "1.6", Unknown),
        ("1.4 | strictly=1.5", "1.5", Satisfies),
        ("1.4 | strictly=1.5", "1.3", Outside),
        ("1.4 | strictly=?", "1.6", Unknown),
        ("strictly=2.+", "2.1", Unknown),
        // What is rejected is never taken.
        ("require=1.5;reject=1.6", "1.6", Outside),
        ("require=1.5;reject=1.6", "1.7", Satisfies),
        ("require=1.5;reject=1.6", "1.4", Outside),
        ("require=1.5;reject=1.6,1.7", "1.7", Outside),
        ("require=1.5;reject=1.6,1.7", "1.8", Satisfies),
        ("strictly=[1,2);reject=1.6", "1.6", Outside),
        ("strictly=[1,2);reject=1.6", "1.7", Satisfies),
        ("strictly=1.5;reject=1.5", "1.5", Outside),
        ("require=1.5;reject=+", "1.6", Outside),
        ("require=1.5;reject=?", "1.6", Unknown),
        ("require=1.5;reject=1.+", "1.6", Unknown),
        ("require=1.5;reject=[1.6,)", "1.6", Unknown),
        ("require=1.5;reject=latest.release", "1.6", Unknown),
        ("require=1.5;reject=?", "1.4", Outside),
        // The same to Gradle's order, and another text.
        ("require=1.5;reject=1.6", "1.06", Unknown),
        // Preferred alone it gives way to any version.
        ("prefer=1.5", "1.6", Satisfies),
        ("prefer=1.5", "1.4", Satisfies),
        ("prefer=?", "1.4", Unknown),
        ("prefer=1.5;reject=1.6", "1.6", Outside),
        ("strictly=?", "1.6", Unknown),
        ("reject=?", "1.6", Unknown),
        ("1.+", "1.6", Unknown),
    ] {
        assert_eq!(of(declared, published), want, "{declared} {published}");
    }
}

/// Where Maven takes what Gradle refuses, or the other way round, a file that
/// does not say which of them reads it settles nothing.
#[test]
fn compat_is_unknown_where_the_tool_decides_and_is_not_known() {
    use Compat::{Outside, Satisfies, Unknown};
    for (declared, published, maven, gradle, either) in [
        ("[1.0,2.0)", "2.0-SNAPSHOT", Satisfies, Outside, Unknown),
        ("[1.0,2.0)", "2.1", Outside, Outside, Outside),
        ("(1.0,2.0)", "2.0-SNAPSHOT", Satisfies, Outside, Unknown),
        ("(1.0,2.0)", "1.7", Satisfies, Satisfies, Satisfies),
        ("[1.0,2.0)", "1.7", Satisfies, Satisfies, Satisfies),
        ("[1.5]", "1.6", Outside, Satisfies, Unknown),
        ("[1.5]", "1.5", Satisfies, Satisfies, Satisfies),
        ("[1.5]", "1.4", Outside, Outside, Outside),
        ("[1.0,2.0),[3.0,4.0)", "1.5", Satisfies, Unknown, Unknown),
        ("1.5", "1.5-1-SNAPSHOT", Outside, Outside, Unknown),
        ("1.5", "1.6", Outside, Satisfies, Satisfies),
    ] {
        for (rules, want) in [
            (Rules::Ecosystem, maven),
            (Rules::Gradle, gradle),
            (Rules::Either, either),
        ] {
            let got = compat(
                Ecosystem::Maven,
                rules,
                Some(declared),
                None,
                Some(published),
            );
            assert_eq!(got.0, want, "{rules:?} {declared} {published}");
        }
    }
    // A lock names one version, and its text is that version.
    let locked = |rules| compat(Ecosystem::Maven, rules, None, Some("2.1"), Some("2.01")).0;
    assert_eq!(locked(Rules::Ecosystem), Satisfies);
    assert_eq!(locked(Rules::Gradle), Unknown);
}

#[test]
fn what_gradle_refuses_beside_its_order() {
    let refuses = |raw, published| Takes::read(raw).unwrap().refuses(published);
    for (raw, published, want) in [
        ("[1.0,2.0)", "2.0-SNAPSHOT", true),
        ("[1.0,2.0)", " 2.0-SNAPSHOT ", true),
        ("[1.0,2.0]", "2.0-SNAPSHOT", false),
        // An end that is no version is not compared by its text either.
        ("[1.0,2.0+)", "2.0+1", false),
        ("2.1!!", " 2.1 ", false),
        ("2.1!!", "2.01", true),
        ("2.+!!", "2.1", false),
        ("1.5.SNAPSHOT", "1.5.SNAPSHOT", false),
        ("1.5", "1.5-1-SNAPSHOT", true),
        ("1.5", "x", false),
    ] {
        assert_eq!(refuses(raw, published), want, "{raw} {published}");
    }
    for raw in [
        "]1.5,1.5]",
        "[1.5,1.5[",
        "[1.5,1.5)",
        "(1.5,1.5]",
        "(1.5,1.5)",
    ] {
        assert_eq!(one_version(raw), None, "{raw}");
    }
    assert_eq!(one_version("[1.5,1.5]"), Some("1.5"));
}

/// A lock decides alone: what is declared beside it does not count.
#[test]
fn a_lock_is_compared_without_the_declaration() {
    let of = |declared, locked, published| {
        let g = Rules::Gradle;
        let (declared, locked) = (Some(declared), Some(locked));
        compat(Ecosystem::Maven, g, declared, locked, Some(published)).0
    };
    assert_eq!(of("1.5!!", "1.6", "1.6"), Compat::Satisfies);
    // The two orders differ on these, whatever the strict version is.
    assert_eq!(of("1.0!!", "1.0.0.SP1", "1.0.0"), Compat::Unknown);
    assert_eq!(of("1.4 | strictly=1.5", "1.6", "1.6"), Compat::Satisfies);
    // Blanks are no part of a locked version.
    assert_eq!(of("1.0", " 2.1 ", "2.1"), Compat::Satisfies);
    assert_eq!(of("1.0", "2.1", " 2.1 "), Compat::Satisfies);
}

fn together(all: &[&str], maybe: &[&str]) -> Together {
    let texts = |t: &[&str]| t.iter().map(|s| (*s).to_string()).collect();
    Together {
        all: texts(all),
        maybe: texts(maybe),
    }
}

/// As Gradle 8.14.3 resolves the published version beside the others.
#[test]
fn compat_with_all_that_a_build_says_of_a_package() {
    use Compat::{Outside, Satisfies, Unknown};
    let of = |ways: &[Together], published| compat_together(ways, Some(published)).0;
    for (all, maybe, published, want) in [
        (&["1.4", "strictly=1.5"][..], &[][..], "1.6", Outside),
        (&["1.4", "strictly=1.5"], &[], "1.5", Satisfies),
        (&["1.4", "1.5!!"], &[], "1.6", Outside),
        (&["1.4", "1.7"], &[], "1.6", Outside),
        (&["1.4", "require=1.4;reject=1.6"], &[], "1.6", Outside),
        (&["1.4", "require=1.4;reject=1.6"], &[], "1.7", Satisfies),
        (&["1.4", "require=1.4;reject=?"], &[], "1.6", Unknown),
        (&["1.4", "require=1.4;reject=?"], &[], "1.3", Outside),
        (&["1.4"], &["require=1.4;reject=1.6"], "1.6", Unknown),
        (&["1.4"], &["require=1.4;reject=1.6"], "1.7", Satisfies),
        (&["1.7", "require=1.4;reject=1.6"], &[], "1.6", Outside),
        (&["1.4"], &["1.7"], "1.6", Unknown),
        (&["1.4"], &["1.5"], "1.6", Satisfies),
        (&["1.7"], &["1.4"], "1.6", Outside),
        // A range that is not strict gives way to a higher version.
        (&["1.4", "[1.0,2.0)"], &[], "2.5", Unknown),
        (&["1.4", "[1.0,2.0)"], &[], "0.9", Outside),
        (&["1.4", "strictly=[1.0,2.0)"], &[], "2.5", Outside),
        (&["[1.0,2.0)"], &[], "2.5", Outside),
        // What is forced replaces all else.
        (&["1.7", "force=1.5"], &[], "1.6", Outside),
        (&["1.7", "force=1.6"], &[], "1.6", Satisfies),
        (&["1.7!!", "force=1.6"], &[], "1.6", Satisfies),
        (&["1.7!!", "force=1.6"], &[], "1.7", Outside),
        // Of two that are forced the last one counts, which is not known here.
        (&["force=1.5", "force=1.6"], &[], "1.6", Unknown),
        (&["force=1.5", "force=1.6"], &[], "1.7", Outside),
        (&["1.4", "force=1.6"], &["force=1.6"], "1.6", Satisfies),
        (&["1.4", "force=1.6"], &["force=1.7"], "1.6", Unknown),
        (&["1.4", "force=1.6"], &["force=1.7"], "1.5", Outside),
        (&["1.4", "force=1.6"], &["force=?"], "1.5", Unknown),
        (&["1.4", "force=1.6 | force=1.7"], &[], "1.6", Unknown),
        (&["1.4", "force=1.6 | force=1.7"], &[], "1.5", Outside),
        (&["1.4"], &["force=1.6"], "1.6", Satisfies),
        (&["1.4"], &["force=1.6"], "1.5", Unknown),
        (&["1.4"], &["force=1.6"], "1.3", Outside),
        // Each way that a variable can go.
        (&["1.4 | 1.7"], &[], "1.6", Unknown),
        (&["1.4 | 1.7", "1.5"], &[], "1.6", Unknown),
        (&["1.4 | 1.7", "1.5"], &[], "1.7", Satisfies),
        (&["1.4 | 1.7", "1.5"], &[], "1.4", Outside),
        (&["1.5"], &["1.4 | 1.7"], "1.6", Unknown),
        (&["1.5"], &["1.4 | 1.7"], "1.7", Satisfies),
        // Beside a strict range the module takes the version it names itself.
        (&["1.4", "strictly=[1.0,2.0)"], &[], "1.6", Outside),
        (&["1.4", "strictly=[1.0,2.0)"], &[], "1.4", Satisfies),
        // One below the range leaves the newest version of the range.
        (&["1.3", "strictly=[1.4,2.0)"], &[], "1.6", Satisfies),
        (&["1.3", "strictly=[1.4,2.0)"], &[], "1.3", Outside),
        (&["1.3", "1.5", "strictly=[1.4,2.0)"], &[], "1.6", Outside),
        (&["strictly=[1.4,2.0)"], &["1.3"], "1.6", Satisfies),
        (&["1.4", "[1.0,2.0)!!"], &[], "1.6", Outside),
        (&["1.4", "1.6", "strictly=[1.0,2.0)"], &[], "1.6", Satisfies),
        (&["1.4", "strictly=[1.0,2.0)"], &["1.6"], "1.6", Unknown),
        (&["1.4", "strictly=[1.0,2.0)"], &["1.6"], "1.7", Outside),
        (&["1.4"], &["strictly=[1.0,2.0)"], "1.6", Unknown),
        (&["1.4"], &["strictly=[1.0,2.0)"], "1.4", Satisfies),
        (
            &["strictly=1.6", "strictly=[1.0,2.0)"],
            &[],
            "1.6",
            Satisfies,
        ),
        (
            &["strictly=[1.0,1.8)", "strictly=[1.0,2.0)"],
            &[],
            "1.6",
            Satisfies,
        ),
        (&["strictly=[1.0,2.0)"], &["1.5"], "1.6", Unknown),
        (
            &["strictly=[1.0,2.0);prefer=1.6", "strictly=[1.0,1.8)"],
            &[],
            "1.7",
            Unknown,
        ),
        (
            &["1.4", "strictly=[1.0,2.0);prefer=1.6"],
            &[],
            "1.4",
            Satisfies,
        ),
        (
            &["1.4", "strictly=[1.0,2.0);prefer=1.6"],
            &[],
            "1.6",
            Outside,
        ),
        // What is only preferred counts for nothing beside the rest.
        (&["1.4", "prefer=1.7"], &[], "1.6", Satisfies),
        (&["1.4"], &["prefer=1.7"], "1.6", Satisfies),
        (&["prefer=1.5", "prefer=1.7"], &[], "1.6", Satisfies),
        (&["1.4", "require=1.5;prefer=1.7"], &[], "1.6", Satisfies),
        (&["1.4", "require=1.5!!"], &[], "1.6", Unknown),
        (&["1.4", "force=1.6"], &[], "1.6", Satisfies),
        (&["1.7"], &["force=?"], "1.6", Unknown),
        (&["1.7"], &["force=1.6"], "1.6", Unknown),
        (&[], &["1.4"], "1.6", Satisfies),
        (&[], &["1.7"], "1.6", Unknown),
    ] {
        assert_eq!(
            of(&[together(all, maybe)], published),
            want,
            "{all:?} {maybe:?} {published}"
        );
    }
    let (low, high, none) = (
        together(&["1.4"], &[]),
        together(&["1.7"], &[]),
        together(&[], &[]),
    );
    assert_eq!(of(&[low.clone(), high.clone()], "1.8"), Satisfies);
    assert_eq!(of(&[low.clone(), high.clone()], "1.6"), Unknown);
    assert_eq!(of(&[low.clone(), high.clone()], "1.3"), Outside);
    // A classpath without a version takes any.
    assert_eq!(of(&[none.clone(), low], "1.6"), Satisfies);
    assert_eq!(of(&[none, high], "1.6"), Unknown);
    assert_eq!(of(&[Together::unknown()], "1.6"), Unknown);
    assert_eq!(compat_together(&[], Some("1.6")).0, Unknown);
    assert_eq!(compat_together(&[], None), (Unknown, None));
}

/// Gradle has an empty part below any number, and takes `2.0` over `2..5`.
#[test]
fn an_empty_part_ends_the_numbers_of_a_gradle_minimum() {
    let g = Rules::Gradle;
    for (range, least, want) in [
        ("(,2.0.4]", "2..5", None),
        ("[2.0.4,)", "2..5", None),
        ("[2.0.4,)", "2.0.5", Some(true)),
        ("[1.9,)", "2..5", Some(true)),
        ("(,1.9]", "2..5", Some(false)),
        ("(,2.0.4]", "[2..5]", None),
        ("(,2..5]", "2.0.6", Some(false)),
        ("[2..5,)", "2.0.6", Some(true)),
        ("(5-SNAPSHOT,)", "5..4.2", None),
        ("(5-SNAPSHOT,)", "5.-4", None),
    ] {
        assert_eq!(asked(range).constraint(g, least), want, "{range} {least}");
    }
    assert_eq!(asked("[2..5,3)").version(g, "2.0.1"), None);
    assert_eq!(asked("[2..5,3)").version(g, "2.1"), Some(true));
}

#[test]
fn compat_of_a_gradle_module_needs_both_orders() {
    let of = |rules, declared, locked, published| {
        let (c, note) = compat(Ecosystem::Maven, rules, declared, locked, Some(published));
        (c, note.unwrap_or_default())
    };
    let (own, g) = (Rules::Ecosystem, Rules::Gradle);
    let (sp, plain) = (Some("1.0.0.SP1"), "1.0.0");
    assert_eq!(
        of(own, None, sp, plain),
        (
            Compat::Outside,
            "published@HEAD 1.0.0 is older than locked 1.0.0.SP1".into()
        )
    );
    for (declared, locked) in [(None, sp), (sp, None), (Some("[1.0.0.SP1,2)"), None)] {
        let (c, note) = of(g, declared, locked, plain);
        assert_eq!(c, Compat::Unknown);
        assert!(note.contains("Maven and Gradle order it"), "{note}");
    }
    for published in ["1.0.0", "1.1.0", "0.9", "1.1.0-SNAPSHOT"] {
        for (stated, locked) in [
            (Some("[1.0,2.0)"), None),
            (None, None),
            (None, Some("1.0.0")),
        ] {
            assert_eq!(
                of(g, stated, locked, published),
                of(own, stated, locked, published)
            );
        }
    }
}

/// A number after a wildcard: one npm leaves `>X.2` out, another takes `x.1.1`
/// for a tag, and Cargo refuses `1.*.2`. So nothing is certain of them, as a
/// question and as a declaration.
#[test]
fn a_number_after_a_wildcard_settles_nothing() {
    for (e, texts) in [
        (Ecosystem::Npm, &[">X.2", "x.1.1", "1.x.2", "<*.0"][..]),
        (Ecosystem::Cargo, &["1.*.2", "*.1", ">1.*.0"]),
    ] {
        let all = Asked::parse(e, ">=0.0.1").unwrap();
        for text in texts {
            assert!(Asked::parse(e, text).is_none(), "{text}");
            let either = format!("{text} || >=3.0.0");
            assert!(Asked::parse(e, &either).is_none(), "{either}");
            for raw in [*text, &format!(">={text}")] {
                assert_eq!(all.constraint(Rules::Ecosystem, raw), None, "{raw}");
                assert_eq!(all.meets(Rules::Ecosystem, raw), None, "{raw}");
            }
            let own = Rules::Ecosystem;
            let (verdict, _) = compat(e, own, Some(text), None, Some("1.2.2"));
            assert_eq!(verdict, Compat::Unknown, "{text}");
        }
        let one = all.constraint(Rules::Ecosystem, "1.*");
        assert_eq!(one, Some(true));
    }
}

/// What a row says beside a version is no part of one: the package after
/// `npm:`, and the place that a Python package comes from.
#[test]
fn the_name_or_the_place_of_a_package_is_no_version() {
    let own = Rules::Ecosystem;
    for (e, range, stated) in [
        (Ecosystem::Npm, ">=3", "npm:2"),
        (Ecosystem::Npm, ">=3", "npm:real@^1"),
        (
            Ecosystem::Pypi,
            ">=3",
            "1.2.0 @ git+https://h.test/o/left@v1",
        ),
        (
            Ecosystem::Pypi,
            ">=3",
            ">=1 @ git+https://h.test/o/left || >=1",
        ),
        (
            Ecosystem::Pypi,
            ">=3",
            "===1.0 @ https://h.test/left-1.0.whl",
        ),
    ] {
        let a = Asked::parse(e, range).unwrap();
        assert_eq!(a.version(own, stated), None, "{stated}");
        assert_eq!(a.at_least(own, stated), None, "{stated}");
        assert_eq!(a.constraint(own, stated), None, "{stated}");
        assert_eq!(a.meets(own, stated), None, "{stated}");
        for (declared, locked) in [(Some(stated), None), (None, Some(stated))] {
            let (verdict, _) = compat(e, own, declared, locked, Some("3.0"));
            assert_eq!(verdict, Compat::Unknown, "{stated}");
        }
    }
}
