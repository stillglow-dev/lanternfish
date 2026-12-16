//! R20 (threat-model U23): the compare page's git processes do not depend
//! on what is hidden. Every git the server runs goes through
//! `lanternfish_core::git::git_binary()`, which reads `LANTERNFISH_GIT`;
//! this binary points it at a wrapper that logs each argument list and
//! then runs the real git. It holds one test, so no other test of the same
//! process can spawn git while the log is read.
#[path = "support/history_web.rs"]
mod history_web;
#[path = "support/web.rs"]
mod web;

use history_web::{REPO_Q, built, git_out, history_core};
use lanternfish_core::fixtures::history::Hidden;
use std::path::Path;

/// A full commit id no fixture variant holds.
const ABSENT: &str = "0123456789abcdef0123456789abcdef01234567";

/// `line` with every 40-hex word as `<ID>`: the shape of a spawn, which
/// may differ only in the ids it names (the probe of an unusable id is a
/// visible tip against itself, design §4.3).
fn shape(line: &str) -> String {
    line.split(' ')
        .map(|w| {
            if w.len() == 40 && w.bytes().all(|b| b.is_ascii_hexdigit()) {
                "<ID>"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The spawn shapes of one page: the log lines the request added.
fn page_spawns(s: &web::Srv, cookie: &str, log: &Path, u: &str) -> (u16, Vec<String>) {
    let read = || std::fs::read_to_string(log).unwrap_or_default();
    let before = read().lines().count();
    let status = s.get(u, Some(cookie), &[]).status;
    let lines = read().lines().skip(before).map(shape).collect();
    (status, lines)
}

/// For bob, a hidden ref equals an absent one, and a hidden commit, the
/// unreachable `forge_target`, an annotated tag object, a tree, a blob
/// and an uppercase hidden id equal an absent id: the same git argument
/// lists, in the same order, per page, in either slot and with or
/// without a file. This holds under `Added`, and under `Grafts` and
/// `Replace`, where the mirror's git could see the object graph
/// differently (review L2). An id spawns one `merge-base` per visible tip
/// (bob has two), so the log is known to see the probes. A repository
/// bob cannot see spawns what an absent one does: nothing.
#[test]
fn hidden_and_absent_compare_pages_spawn_the_same_git() {
    let real = lanternfish_core::git::git_binary();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let log = dir.path().join("spawns.log");
    let script = dir.path().join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    )
    .unwrap();
    let mut perm = std::fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    std::fs::set_permissions(&script, perm).unwrap();
    // Build the fixtures with the real git first; only the servers' git
    // goes through the wrapper.
    let variants = [
        (Hidden::Added, true),
        (Hidden::Grafts, false),
        (Hidden::Replace, false),
    ];
    for (v, tags) in variants {
        built(v, tags);
    }
    let _ = web::fixture();
    // SAFETY: this binary's only test sets it before starting any server,
    // and no other thread of this process touches the environment.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("LANTERNFISH_GIT", &script)
    };

    for (v, tags) in variants {
        let b = built(v, tags);
        let s = web::serve(
            history_core(&b.snap, false, true),
            web::tokens(),
            None,
            |_| {},
        );
        let c = s.sign_in(web::BOB);
        let spawns = |u: &str| page_spawns(&s, &c, &log, u);
        // Warm-up: a patch, and a reachable commit that is no tip (the
        // ancestry check), so each mirror handle the page uses is open
        // (the first use of one runs `rev-parse`, whatever the argument).
        let fx = &b.fx;
        for u in [
            format!("/compare?repo={REPO_Q}&base=v1&head=main&path=src%2Fb.rs"),
            format!("/compare?repo={REPO_Q}&base={}&head=main", fx.id("c10")),
        ] {
            let warm = spawns(&u);
            assert_eq!(warm.0, 200, "{v:?} {u}");
            assert!(!warm.1.is_empty(), "the wrapper sees the server's git");
        }
        let mut ids = vec![
            git_out(
                &fx.git_dir,
                &["rev-parse", &format!("{}^{{tree}}", fx.main)],
            ),
            git_out(
                &fx.git_dir,
                &["rev-parse", &format!("{}:src/b.rs", fx.main)],
            ),
        ];
        for name in ["hidden", "hidden2", "forge_target"] {
            if let Some(id) = fx.commits.get(name) {
                ids.push(id.clone());
                ids.push(id.to_ascii_uppercase());
            }
        }
        if tags {
            ids.push(git_out(
                &fx.git_dir,
                &["rev-parse", "refs/tags/hidden-annotated"],
            ));
        }
        assert!(ids.len() >= 6, "{v:?}: {ids:?}");
        let refs = [
            "hidden",
            "refs/heads/hidden",
            "hidden2",
            "refs/tags/hidden-annotated",
            "forge-target",
        ];
        for slot in ["base", "head"] {
            let other = if slot == "base" { "head" } else { "base" };
            for file in ["", "&path=src%2Fb.rs"] {
                let url = |x: &str| {
                    format!(
                        "/compare?repo={REPO_Q}&{other}=main&{slot}={}{file}",
                        web::enc(x)
                    )
                };
                let absent = spawns(&url(ABSENT));
                assert_eq!(absent.0, 404, "{v:?}");
                assert_eq!(
                    absent.1.iter().filter(|l| l.contains("merge-base")).count(),
                    2,
                    "{v:?} {slot}{file}: one merge-base per visible tip: {:?}",
                    absent.1
                );
                for id in &ids {
                    assert_eq!(spawns(&url(id)), absent, "{v:?} {slot}{file}: {id}");
                }
                let nope = spawns(&url("nope"));
                assert_eq!(nope.0, 404, "{v:?}");
                for r in refs {
                    assert_eq!(spawns(&url(r)), nope, "{v:?} {slot}{file}: {r}");
                }
            }
        }
        let gone = spawns("/compare?repo=fixtures%2Fnope&base=v1&head=main");
        assert_eq!(gone, (404, Vec::new()), "{v:?}");
    }

    // A repository bob cannot see (the shared fixture hides
    // `fixtures/alpha-fork` from him) spawns what an absent one does,
    // nothing; alice, who sees it, gets its changes through git.
    let s = web::serve(web::core(), web::tokens(), None, |_| {});
    let bob = s.sign_in(web::BOB);
    let alice = s.sign_in(web::ALICE);
    let q = |repo: &str| {
        format!(
            "/compare?repo={}&base=release-1.0&head=main",
            web::enc(repo)
        )
    };
    let gone = page_spawns(&s, &bob, &log, &q("fixtures/nope"));
    assert_eq!(gone, (404, Vec::new()));
    for (base, head) in [("release-1.0", "main"), ("main", "release-1.0")] {
        let u = format!(
            "/compare?repo=fixtures%2Falpha-fork&base={base}&head={head}&path=src%2Fmain.go"
        );
        assert_eq!(page_spawns(&s, &bob, &log, &u), gone, "{u}");
    }
    assert_eq!(page_spawns(&s, &bob, &log, &q("fixtures/alpha-fork")), gone);
    let seen = page_spawns(&s, &alice, &log, &q("fixtures/alpha-fork"));
    assert_eq!(seen.0, 200, "alice sees the fork");
    assert!(!seen.1.is_empty(), "alice's comparison runs git");
}
