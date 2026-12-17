//! The release files under `ops/release/` agree with the code and with each
//! other (design `deploy.md` §4): the baked gitconfig equals the hardened
//! git options, the image's pinned bases and toolchain equal the pins, the
//! image and the unit keep their hardening lines, and the subcommands they
//! call exist. The images themselves are exercised by
//! `ops/release/smoke.sh` and `ops/release/check-unit.sh` (Docker; not run
//! by `cargo test`).

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

/// `ops/release/gitconfig`, read by git itself, is exactly
/// `HARDENED_CONFIG` (git lowercases section and key names).
#[test]
fn baked_gitconfig_equals_hardened_config() {
    let out = Command::new(lanternfish_core::git::git_binary())
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["config", "--file"])
        .arg(root().join("ops/release/gitconfig"))
        .arg("--list")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let baked: BTreeSet<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let want: BTreeSet<String> = lanternfish_core::git::HARDENED_CONFIG
        .iter()
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap();
            // Subsection names (`protocol.https`) keep their case; section
            // and key names are case-insensitive.
            let (head, key) = k.rsplit_once('.').unwrap();
            let head = match head.split_once('.') {
                Some((s, sub)) => format!("{}.{sub}", s.to_lowercase()),
                None => head.to_lowercase(),
            };
            format!("{head}.{}={v}", key.to_lowercase())
        })
        .collect();
    assert_eq!(baked, want);
}

fn toolchain_channel() -> String {
    let t: toml::Table = toml::from_str(&read("rust-toolchain.toml")).unwrap();
    t["toolchain"]["channel"].as_str().unwrap().to_string()
}

/// The toolchain is an exact pin, and the builder image, the build script
/// and the Dockerfile all name the same one; the Dockerfile's base images
/// are the digest-pinned references of `ops/release/*.digest`.
#[test]
fn pins_agree() {
    let ch = toolchain_channel();
    assert!(
        ch.split('.').count() == 3 && ch.split('.').all(|p| p.parse::<u32>().is_ok()),
        "rust-toolchain.toml channel must be an exact x.y.z pin, got {ch:?}"
    );
    let builder = read("ops/release/builder.digest").trim().to_string();
    let runtime = read("ops/release/runtime.digest").trim().to_string();
    for (what, r) in [("builder", &builder), ("runtime", &runtime)] {
        let (_, digest) = r
            .split_once("@sha256:")
            .unwrap_or_else(|| panic!("{what} is not pinned by digest: {r}"));
        assert!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "{what}: {r}"
        );
    }
    assert!(
        builder.starts_with(&format!("rust:{ch}-")),
        "builder {builder} is not Rust {ch}"
    );
    let df = read("ops/release/Dockerfile");
    assert!(
        df.contains(&format!("ARG BUILDER={builder}\n")),
        "Dockerfile BUILDER"
    );
    assert!(
        df.contains(&format!("ARG RUNTIME={runtime}\n")),
        "Dockerfile RUNTIME"
    );
    assert!(
        read("ops/release/runtime.Dockerfile").contains(&format!("ARG RUNTIME={runtime}\n")),
        "runtime.Dockerfile RUNTIME"
    );
    assert!(df.contains(&format!("ENV RUSTUP_TOOLCHAIN={ch}\n")));
    assert!(
        df.contains(&format!("rustup target add --toolchain {ch} ")),
        "Dockerfile rustup target add names the pinned toolchain"
    );
    let inner = read("ops/release/build-inner.sh");
    assert!(inner.contains(&format!("export RUSTUP_TOOLCHAIN={ch}\n")));
    assert!(inner.contains("cargo build --locked --offline --profile dist"));
    let cargo: toml::Table = toml::from_str(&read("Cargo.toml")).unwrap();
    // The declared MSRV is never newer than the pin the gates run on.
    // (Raising it to the pin turns on MSRV-gated clippy lints in the frozen
    // core crate; that bump is a merge item, deploy.md §4.)
    let rv = cargo["workspace"]["package"]["rust-version"]
        .as_str()
        .unwrap();
    let num = |v: &str| -> Vec<u32> { v.split('.').map(|p| p.parse().unwrap()).collect() };
    assert!(
        num(rv) <= num(&ch),
        "rust-version {rv} is newer than the pin {ch}"
    );
    assert_eq!(
        cargo["profile"]["dist"]["inherits"].as_str(),
        Some("release")
    );
}

/// The build stage of `ops/release/Dockerfile`: from its `FROM` to the
/// `dist` stage.
fn build_stage(df: &str) -> &str {
    let from = df
        .find("FROM --platform=$BUILDPLATFORM ${BUILDER} AS build\n")
        .expect("the build stage");
    let to = df.find("FROM scratch AS dist\n").expect("the dist stage");
    &df[from..to]
}

/// What makes the build stage's apt packages (the ones that link the
/// released binaries) the same on every rebuild, or a reason it does not:
/// apt reads only snapshot.debian.org, at one timestamp, for trixie,
/// trixie-updates and trixie-security, with signatures checked against the
/// Debian archive keyring; the base image's own sources are deleted; a
/// failed update fails the step; every package is named with its version.
fn builder_apt_violations(stage: &str) -> Vec<String> {
    let mut bad = Vec::new();
    // Instructions and heredoc lines; comments say what they like.
    let code: Vec<&str> = stage
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    let code = code.join("\n");
    let lower = code.to_ascii_lowercase();
    for word in [
        "trusted",
        "allow-unauthenticated",
        "allowunauthenticated",
        "allow-insecure",
        "allowinsecure",
        "allow-weak",
        "allowweak",
        "allow-downgrades",
        "deb.debian.org",
        "security.debian.org",
        "ftp.debian.org",
        "http://",
    ] {
        if lower.contains(word) {
            bad.push(format!("the build stage names {word:?}"));
        }
    }
    // The sources: exactly two deb822 stanzas, each a snapshot URI.
    let uris: Vec<&str> = code
        .lines()
        .filter_map(|l| l.strip_prefix("URIs: "))
        .collect();
    let mut stamps = BTreeSet::new();
    let mut archives = Vec::new();
    for u in &uris {
        let Some(rest) = u.strip_prefix("https://snapshot.debian.org/archive/") else {
            bad.push(format!("a source that is not a snapshot: {u}"));
            continue;
        };
        let (archive, stamp) = rest.split_once('/').unwrap_or((rest, ""));
        let ok = stamp.len() == 16
            && stamp.bytes().enumerate().all(|(i, b)| match i {
                8 => b == b'T',
                15 => b == b'Z',
                _ => b.is_ascii_digit(),
            });
        if !ok {
            bad.push(format!("not one fixed timestamp: {u}"));
        }
        stamps.insert(stamp.to_string());
        archives.push(archive.to_string());
    }
    if stamps.len() != 1 {
        bad.push(format!("{} snapshot timestamps: {stamps:?}", stamps.len()));
    }
    if archives != ["debian", "debian-security"] {
        bad.push(format!("the snapshot archives are {archives:?}"));
    }
    let suites: Vec<&str> = code
        .lines()
        .filter_map(|l| l.strip_prefix("Suites: "))
        .collect();
    if suites != ["trixie trixie-updates", "trixie-security"] {
        bad.push(format!("the suites are {suites:?}"));
    }
    let signed = "\nSigned-By: /usr/share/keyrings/debian-archive-keyring.pgp\n";
    let stanzas = code.matches("\nTypes: deb\n").count();
    if stanzas != 2 || code.matches(signed).count() != stanzas {
        bad.push(format!(
            "{stanzas} stanzas, not each Signed-By the Debian archive keyring"
        ));
    }
    if code.matches("Check-Valid-Until: no\n").count() != stanzas {
        bad.push("Valid-Until is not off for each snapshot stanza".to_string());
    }
    // The base image's sources go; only the snapshot's stay.
    for line in [
        "COPY <<EOF /etc/apt/sources.list.d/snapshot.sources\n",
        "    rm -f /etc/apt/sources.list; \\\n",
        "    find /etc/apt/sources.list.d -mindepth 1 ! -name snapshot.sources -delete; \\\n",
    ] {
        if code.matches(line).count() != 1 {
            bad.push(format!("not once: {line:?}"));
        }
    }
    // apt-get: one update that fails on any error, then one install of
    // $pkgs, both with retries; nothing else.
    let update = "apt-get -o Acquire::Retries=5 --error-on=any update; \\\n";
    let install = "apt-get -o Acquire::Retries=5 install -y --no-install-recommends $pkgs; \\\n";
    let (u, i) = (code.find(update), code.find(install));
    if code.matches("apt-get").count() != 2
        || code.matches(update).count() != 1
        || code.matches(install).count() != 1
        || !matches!((u, i), (Some(u), Some(i)) if u < i)
    {
        bad.push("apt-get is not one update with --error-on=any, then one install of $pkgs".into());
    }
    if code.contains("apt ") || code.contains("aptitude") || code.contains("dpkg -i") {
        bad.push("another package tool".into());
    }
    let find =
        code.find("    find /etc/apt/sources.list.d -mindepth 1 ! -name snapshot.sources -delete;");
    if !matches!((find, u), (Some(f), Some(u)) if f < u) {
        bad.push("the base sources are not deleted before the update".into());
    }
    // Every package with its version, for the native and the cross build:
    // the packages build-inner.sh records in BUILDINFO.json.
    let sets: Vec<Vec<(String, String)>> = code
        .split("pkgs=\"")
        .skip(1)
        .map(|s| {
            s[..s.find('"').unwrap_or(s.len())]
                .split_whitespace()
                .map(|w| {
                    let (n, v) = w.split_once('=').unwrap_or((w, ""));
                    (n.to_string(), v.to_string())
                })
                .collect()
        })
        .collect();
    let names: Vec<Vec<&str>> = sets
        .iter()
        .map(|s| s.iter().map(|(n, _)| n.as_str()).collect())
        .collect();
    if names
        != [
            vec!["musl-tools", "musl", "musl-dev"],
            vec![
                "gcc-$a-linux-gnu",
                "binutils-$a-linux-gnu",
                "libc6-dev-$TARGETARCH-cross",
            ],
        ]
    {
        bad.push(format!("the packages are {names:?}"));
    }
    for (n, v) in sets.iter().flatten() {
        let ok = !v.is_empty()
            && v.bytes().next().is_some_and(|b| b.is_ascii_digit())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+~:-".contains(&b));
        if !ok {
            bad.push(format!("{n} is not pinned to a version ({v:?})"));
        }
    }
    bad
}

/// The build stage's Debian packages are pinned (review M4): one snapshot
/// timestamp, no live mirror, every package at its version. The runtime
/// stage is not, on purpose: it is built on the user's engine and takes
/// Debian's security updates.
#[test]
fn builder_apt_is_pinned_to_one_snapshot() {
    let df = read("ops/release/Dockerfile");
    let stage = build_stage(&df);
    let bad = builder_apt_violations(stage);
    assert!(bad.is_empty(), "{bad:#?}");
    let inner = read("ops/release/build-inner.sh");
    assert!(inner.contains("  PKGS=(musl-tools musl musl-dev)\n"));
    assert!(inner.contains(
        "  PKGS=(\"gcc-${X//_/-}\" \"binutils-${X//_/-}\" \"libc6-dev-${LF_TARGETARCH}-cross\")\n"
    ));
    for f in ["ops/release/Dockerfile", "ops/release/runtime.Dockerfile"] {
        let df = read(f);
        let runtime = &df[df.rfind("FROM ${RUNTIME}\n").expect("runtime stage")..];
        assert!(!runtime.contains("snapshot.debian.org"), "{f}");
        assert!(
            runtime.contains(
                "apt-get install -y --no-install-recommends git ca-certificates tini \\\n"
            ),
            "{f}: the runtime packages are the live mirror's, unpinned"
        );
    }
    // Each way of unpinning it is refused.
    let stamp = {
        let at = stage.find("/archive/debian/").unwrap() + "/archive/debian/".len();
        &stage[at..at + 16]
    };
    let pin = "musl-tools=1.2.5-3.1~deb13u1 ";
    assert!(stage.contains(pin), "the test's musl-tools pin is stale");
    let live = "Types: deb\nURIs: http://deb.debian.org/debian\nSuites: trixie\nComponents: main\nSigned-By: /usr/share/keyrings/debian-archive-keyring.pgp\n\nTypes: deb\nURIs: https://snapshot";
    let install = "apt-get -o Acquire::Retries=5 install -y --no-install-recommends $pkgs; \\\n";
    for (what, mutated) in [
        ("a package without its version", stage.replacen(pin, "musl-tools ", 1)),
        (
            "a second install, unpinned",
            stage.replacen(
                install,
                &format!("{install}    apt-get install -y --no-install-recommends musl-tools; \\\n"),
                1,
            ),
        ),
        ("a live mirror", stage.replacen("Types: deb\nURIs: https://snapshot", live, 1)),
        (
            "the live mirror instead",
            stage.replacen(
                &format!("https://snapshot.debian.org/archive/debian/{stamp}"),
                "https://deb.debian.org/debian",
                1,
            ),
        ),
        (
            "a second timestamp",
            stage.replacen(
                &format!("debian-security/{stamp}"),
                "debian-security/20261202T000000Z",
                1,
            ),
        ),
        (
            "the latest snapshot",
            stage.replace(&format!("/{stamp}\n"), "/now\n"),
        ),
        (
            "a source trusted without a signature",
            stage.replacen("Check-Valid-Until: no\n", "Check-Valid-Until: no\nTrusted: yes\n", 1),
        ),
        (
            "no keyring",
            stage.replacen(
                "Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp\n",
                "",
                1,
            ),
        ),
        (
            "an update that ignores a failed download",
            stage.replacen(" --error-on=any update", " update", 1),
        ),
        (
            "the base sources kept",
            stage.replacen(
                "    find /etc/apt/sources.list.d -mindepth 1 ! -name snapshot.sources -delete; \\\n",
                "",
                1,
            ),
        ),
        (
            "an unauthenticated install",
            stage.replacen(
                "install -y --no-install-recommends $pkgs",
                "install -y --allow-unauthenticated --no-install-recommends $pkgs",
                1,
            ),
        ),
    ] {
        assert_ne!(mutated, stage, "{what}: the mutation applies");
        assert!(
            !builder_apt_violations(&mutated).is_empty(),
            "{what} passes the check"
        );
    }
}

/// The runtime image keeps the properties `deploy.md` §4.3 promises.
#[test]
fn image_hardening_lines() {
    let df = read("ops/release/Dockerfile");
    for line in [
        "USER 10001:10001\n",
        "ENV LANTERNFISH_GIT=/usr/bin/git HOME=/tmp TMPDIR=/tmp\n",
        "COPY --chmod=0644 ops/release/gitconfig /etc/gitconfig\n",
        "VOLUME [\"/var/lib/lanternfish\"]\n",
        "ENTRYPOINT [\"/usr/bin/tini\", \"--\", \"/usr/local/bin/lanternfish-daemon\"]\n",
        "install -d -o 10001 -g 10001 -m 0700 /var/lib/lanternfish",
        "CMD [\"/usr/local/bin/lanternfish-daemon\", \"healthcheck\", \"--config\", \"/etc/lanternfish/lanternfish.toml\"]",
        "RUN --network=none",
    ] {
        assert!(df.contains(line), "Dockerfile lacks {line:?}");
    }
    // The compile step is the only one that sees the sources' build
    // scripts, and it has no network.
    let ignore = read("ops/release/Dockerfile.dockerignore");
    assert!(ignore.lines().next().is_some_and(|l| l.starts_with('#')));
    assert!(
        ignore.lines().any(|l| l == "*"),
        "the context is an allowlist"
    );
}

/// The runtime stage as a list of instructions, for comparison: comments
/// and blank lines dropped, continuation lines joined, an ARG's value
/// dropped, and a COPY's `--from`/`--chmod` flags dropped and its sources
/// reduced to their file names. Everything else must match exactly.
fn runtime_instructions(stage: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in stage.lines() {
        let t = line.trim_end();
        if cur.is_empty() && (t.is_empty() || t.starts_with('#')) {
            continue;
        }
        if let Some(head) = t.strip_suffix('\\') {
            cur.push_str(head);
            cur.push('\n');
            continue;
        }
        cur.push_str(t);
        let ins = std::mem::take(&mut cur);
        let norm = if let Some(arg) = ins.strip_prefix("ARG ") {
            format!("ARG {}", arg.split('=').next().unwrap())
        } else if let Some(copy) = ins.strip_prefix("COPY ") {
            let words: Vec<&str> = copy
                .split_whitespace()
                .filter(|w| !w.starts_with("--from=") && !w.starts_with("--chmod="))
                .collect();
            let (dest, srcs) = words.split_last().unwrap();
            let srcs: Vec<&str> = srcs.iter().map(|s| s.rsplit('/').next().unwrap()).collect();
            format!("COPY {} {dest}", srcs.join(" "))
        } else {
            ins
        };
        out.push(norm);
    }
    assert!(cur.is_empty(), "a continued line at the end");
    out
}

/// `install.sh --try` builds the image on the user's engine from the
/// signed Linux server archive, with `ops/release/runtime.Dockerfile`
/// (stamped into that archive as `Dockerfile`). It must give the release
/// image's runtime stage: the same base, steps, user, paths, environment,
/// entrypoint and labels. Only how the files get in differs (the archive's
/// files, with their modes set by the installer, against the build
/// stage's `--chmod` copies). It must also build on the classic builder
/// and on BuildKit without a frontend image from Docker Hub: no `# syntax`
/// line, no `--chmod`, no `--mount`, no heredoc.
#[test]
fn local_image_dockerfile_equals_the_release_runtime_stage() {
    let df = read("ops/release/Dockerfile");
    let local = read("ops/release/runtime.Dockerfile");
    let rel_stage = &df[df
        .rfind("FROM ${RUNTIME}\n")
        .expect("release runtime stage")..];
    let at = local
        .find("FROM ${RUNTIME}\n")
        .expect("runtime.Dockerfile has FROM ${RUNTIME}");
    let (head, loc_stage) = local.split_at(at);
    let rel = runtime_instructions(rel_stage);
    let loc = runtime_instructions(loc_stage);
    assert_eq!(rel, loc, "the runtime stages drifted apart");
    // Before FROM: only the pinned base.
    let head: Vec<String> = runtime_instructions(head);
    assert_eq!(
        head,
        vec!["ARG RUNTIME".to_string()],
        "before FROM: {head:?}"
    );
    for bad in [
        "# syntax",
        "#syntax",
        "--chmod",
        "--mount",
        "--from",
        "<<",
        "--network",
    ] {
        assert!(!local.contains(bad), "runtime.Dockerfile holds {bad:?}");
    }
    // The values the archive's copy is stamped with, each exactly once;
    // the installer builds with no --build-arg.
    for (arg, ph) in [
        ("SOURCE_DATE_EPOCH", "@SOURCE_DATE_EPOCH@"),
        ("LANTERNFISH_GIT_COMMIT", "@LANTERNFISH_GIT_COMMIT@"),
        ("LF_VERSION", "@LF_VERSION@"),
    ] {
        let line = format!("ARG {arg}={ph}");
        assert_eq!(local.lines().filter(|l| *l == line).count(), 1, "{line}");
        assert_eq!(local.matches(ph).count(), 1, "{ph} elsewhere");
    }
    // The release copies the binaries 0755 and the rest 0644; the
    // installer sets exactly those modes in its build context.
    for want in [
        "COPY --from=build --chmod=0755 /out/lanternfish-daemon /out/lanternfish /usr/local/bin/\n",
        "COPY --chmod=0644 ops/release/gitconfig /etc/gitconfig\n",
        "COPY --chmod=0644 LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt /usr/share/licenses/lanternfish/\n",
    ] {
        assert!(df.contains(want), "Dockerfile lacks {want:?}");
    }
    let inst = read("ops/install/install.sh.in");
    for want in [
        "chmod 0755 \"$lf_ctx/lanternfish-daemon\" \"$lf_ctx/lanternfish\"",
        "chmod 0644 \"$lf_ctx/Dockerfile\" \"$lf_ctx/gitconfig\" \"$lf_ctx/LICENSE\" \"$lf_ctx/NOTICE\" \"$lf_ctx/THIRD-PARTY-LICENSES.md\" \"$lf_ctx/THIRD-PARTY-LICENSE-TEXTS.txt\"",
    ] {
        assert!(inst.contains(want), "install.sh.in lacks {want:?}");
    }
    // build-inner.sh stamps it into the server archive, and the build
    // context carries it.
    let inner = read("ops/release/build-inner.sh");
    for want in [
        "ops/release/runtime.Dockerfile >\"$STAGE/Dockerfile\"",
        "s/^ARG LF_VERSION=@LF_VERSION@$/ARG LF_VERSION=${LF_VERSION}/",
        "s/^ARG LANTERNFISH_GIT_COMMIT=@LANTERNFISH_GIT_COMMIT@$/ARG LANTERNFISH_GIT_COMMIT=${LANTERNFISH_GIT_COMMIT}/",
        "s/^ARG SOURCE_DATE_EPOCH=@SOURCE_DATE_EPOCH@$/ARG SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}/",
    ] {
        assert!(inner.contains(want), "build-inner.sh lacks {want:?}");
    }
    let ignore = read("ops/release/Dockerfile.dockerignore");
    assert!(ignore.lines().any(|l| l == "!ops/release/"));
}

/// The label the solo quick start reads (with `docker image inspect`,
/// starting nothing) to learn that the image's `quickstart init` serves
/// TLS with its own certificate. It sits in the runtime stage's one
/// `LABEL` instruction of both images: the release image and the one
/// `install.sh --try` builds from the server archive.
const QUICKSTART_TLS_LABEL: &str = "dev.lanternfish.quickstart-tls=\"1\"";

#[test]
fn release_images_label_the_quick_start_tls_form() {
    for f in ["ops/release/Dockerfile", "ops/release/runtime.Dockerfile"] {
        let df = read(f);
        let stage = &df[df.rfind("FROM ${RUNTIME}\n").expect("runtime stage")..];
        let labels: Vec<String> = runtime_instructions(stage)
            .into_iter()
            .filter(|i| i.starts_with("LABEL "))
            .collect();
        assert_eq!(labels.len(), 1, "{f}: one LABEL instruction: {labels:?}");
        let keys: Vec<&str> = labels[0]["LABEL ".len()..].split_whitespace().collect();
        assert_eq!(
            keys.iter().filter(|k| **k == QUICKSTART_TLS_LABEL).count(),
            1,
            "{f}: the label {QUICKSTART_TLS_LABEL} in {keys:?}"
        );
        let all = runtime_instructions(&df).join("\n");
        assert_eq!(all.matches("dev.lanternfish.").count(), 1, "{f}");
    }
}

/// Both images refuse, at build time, a Debian git below the daemon's
/// `MIN_GIT`: the shared RUN step runs this awk check on `git --version`.
#[test]
fn image_build_refuses_a_git_below_min_git() {
    let (a, b) = lanternfish_daemon::preflight::MIN_GIT;
    for f in ["ops/release/Dockerfile", "ops/release/runtime.Dockerfile"] {
        let df = read(f);
        let at = df
            .find(" && git --version | awk '")
            .unwrap_or_else(|| panic!("{f}: no git version check"));
        let prog = &df[at + " && git --version | awk '".len()..];
        let prog = &prog[..prog.find('\'').unwrap()];
        assert!(
            prog.contains(&format!("{a}.{b}")),
            "{f}: the check does not name {a}.{b}"
        );
        for (input, ok) in [
            (format!("git version {a}.{b}.0\n"), true),
            (format!("git version {a}.{}.3\n", b + 1), true),
            (format!("git version {}.0.0\n", a + 1), true),
            (format!("git version {a}.{}.9\n", b - 1), false),
            (format!("git version {}.99.0\n", a - 1), false),
            (String::new(), false),
            ("git: not found\n".to_string(), false),
        ] {
            let mut child = Command::new("awk")
                .arg(prog)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let o = child.wait_with_output().unwrap();
            assert_eq!(o.status.success(), ok, "{f}: {input:?}: {o:?}");
            if !ok {
                assert!(
                    String::from_utf8_lossy(&o.stderr).contains(&format!("{a}.{b}")),
                    "{f}: {input:?}: the refusal names the minimum"
                );
            }
        }
    }
}

/// `lanternfish.service`: the sandbox lines `deploy.md` §4.4 requires, and
/// the data directory as the only writable path.
#[test]
fn unit_hardening_lines() {
    let unit = read("ops/release/lanternfish.service");
    let lines: Vec<&str> = unit
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .collect();
    for want in [
        "User=lanternfish",
        "ExecStartPre=/usr/local/bin/lanternfish-daemon check-config --config /etc/lanternfish/lanternfish.toml",
        "ExecStart=/usr/local/bin/lanternfish-daemon run --config /etc/lanternfish/lanternfish.toml",
        "Environment=LANTERNFISH_GIT=/usr/bin/git",
        "StateDirectory=lanternfish",
        "StateDirectoryMode=0700",
        "UMask=0077",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "NoNewPrivileges=yes",
        "CapabilityBoundingSet=",
        "AmbientCapabilities=",
        "ProtectProc=invisible",
        "RestrictSUIDSGID=yes",
        "MemoryDenyWriteExecute=yes",
        "SystemCallFilter=@system-service",
        "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
    ] {
        assert!(lines.contains(&want), "unit lacks {want:?}");
    }
    let rw: Vec<&&str> = lines
        .iter()
        .filter(|l| l.starts_with("ReadWritePaths="))
        .collect();
    assert_eq!(rw, [&"ReadWritePaths=/var/lib/lanternfish"]);
    assert!(
        !lines.iter().any(|l| l.starts_with("ExecReload=")),
        "there is no reload (SIGHUP is not built)"
    );
}

/// The subcommands the image and the unit call exist.
#[test]
fn called_subcommands_exist() {
    let out = Command::new(bin()).arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    for sub in ["run", "check-config", "healthcheck", "token-hash"] {
        assert!(
            help.lines().any(|l| l.trim_start().starts_with(sub)),
            "{sub} missing from:\n{help}"
        );
    }
}

/// `healthcheck` probes the configured operator listener: 0 on a 200
/// `/healthz`, non-zero when nothing answers.
#[test]
fn healthcheck_subcommand() {
    // A plaintext operator listener (a non-loopback one now needs TLS,
    // threat model G1: `tls_daemon::query_mcp_and_ops_over_https` probes
    // that one; `probe_addr_maps_unspecified_to_loopback` covers 0.0.0.0).
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let tokens = dir.path().join("tokens.json");
    std::fs::write(&tokens, r#"{"tokens": []}"#).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let config = dir.path().join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[ops]
listen = "127.0.0.1:{port}"
token = "env:LF_TEST_UNUSED_OPS_TOKEN"

[auth]
mode = "static"
static_tokens = "{tokens}"
"#,
            data = dir.path().join("data").display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut b = [0u8; 512];
        let n = c.read(&mut b).unwrap();
        assert!(b[..n].starts_with(b"GET /healthz HTTP/1.1\r\n"));
        c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .unwrap();
    });
    let run = || {
        Command::new(bin())
            .args(["healthcheck", "--config"])
            .arg(&config)
            .env("LF_TEST_UNUSED_OPS_TOKEN", "x".repeat(32))
            .output()
            .unwrap()
    };
    let ok = run();
    assert!(ok.status.success(), "{ok:?}");
    server.join().unwrap();
    // The listener is gone: connection refused.
    let down = run();
    assert!(!down.status.success(), "{down:?}");
}

/// The runtime stage's instructions name the quick start only in the one
/// label that says which `quickstart init` form the image has, once.
fn runtime_quickstart_violations(runtime: &str) -> Vec<String> {
    let ins = runtime_instructions(runtime).join("\n");
    let mut bad = Vec::new();
    let n = ins.matches(QUICKSTART_TLS_LABEL).count();
    if n != 1 {
        bad.push(format!("the label {QUICKSTART_TLS_LABEL} {n} times"));
    }
    if ins.replace(QUICKSTART_TLS_LABEL, "").contains("quickstart") {
        bad.push("the runtime stage names the quick start beyond its label".to_string());
    }
    bad
}

/// The quick start ships in the release tarball and the build context; the
/// runtime stage does not change (design `install.md` §11); the image
/// archive recipe writes its own checksum file (§5).
#[test]
fn quickstart_files_in_the_release() {
    let df = read("ops/release/Dockerfile");
    let copy = "COPY ops/quickstart ./ops/quickstart\n";
    let at = df
        .find(copy)
        .expect("the build stage copies ops/quickstart");
    let fetch = df.find("RUN cargo fetch --locked").unwrap();
    let compile = df.find("RUN --network=none").unwrap();
    assert!(
        fetch < at && at < compile,
        "after the dependency fetch layer, before the compile"
    );
    // Its instructions name the quick start only in the one label that
    // says which `quickstart init` form the image has.
    let runtime = &df[df.rfind("FROM ${RUNTIME}").expect("runtime stage")..];
    let bad = runtime_quickstart_violations(runtime);
    assert!(bad.is_empty(), "{bad:?}");
    // Any other instruction that names the quick start still fails.
    let label = format!("{QUICKSTART_TLS_LABEL}\n");
    assert!(runtime.contains(&label), "the label ends its line");
    for (what, mutated) in [
        (
            "a second quick start label",
            runtime.replacen(
                &label,
                &format!(
                    "{QUICKSTART_TLS_LABEL} \\\n      dev.lanternfish.quickstart-team=\"1\"\n"
                ),
                1,
            ),
        ),
        (
            "the label twice",
            runtime.replacen(
                &label,
                &format!("{QUICKSTART_TLS_LABEL} \\\n      {QUICKSTART_TLS_LABEL}\n"),
                1,
            ),
        ),
        (
            "the label with another value",
            runtime.replacen(
                QUICKSTART_TLS_LABEL,
                "dev.lanternfish.quickstart-tls=\"0\"",
                1,
            ),
        ),
        (
            "a copied quick start file",
            format!("{runtime}COPY ops/quickstart/quickstart.sh /usr/local/bin/\n"),
        ),
        (
            "a quick start command",
            format!("{runtime}RUN /usr/local/bin/quickstart.sh --help\n"),
        ),
    ] {
        assert!(
            !runtime_quickstart_violations(&mutated).is_empty(),
            "{what} was not caught"
        );
    }
    let ignore = read("ops/release/Dockerfile.dockerignore");
    assert!(ignore.lines().any(|l| l == "!ops/quickstart/"));

    let inner = read("ops/release/build-inner.sh");
    for f in [
        "compose.yaml",
        "compose.repos.yaml",
        "compose.team.yaml",
        "compose.deploy.yaml",
        "compose.v6.yaml",
    ] {
        assert!(
            inner.contains(&format!("ops/quickstart/{f}")),
            "{f} not in the tarball"
        );
    }
    // The script is stamped with the version; the pattern must match the
    // script's placeholder line exactly once.
    let placeholder = "LF_VERSION_DEFAULT=\"@LF_VERSION@\"";
    assert!(inner.contains("s/^LF_VERSION_DEFAULT=\"@LF_VERSION@\"$/"));
    let script = read("ops/quickstart/quickstart.sh");
    assert_eq!(
        script.lines().filter(|l| *l == placeholder).count(),
        1,
        "quickstart.sh placeholder line"
    );
    assert_eq!(
        script.matches("@LF_VERSION@").count(),
        1,
        "the stamp would rewrite another occurrence"
    );

    let rel = read("scripts/release.sh");
    for want in [
        "--image-archive) IMAGE=1; ARCHIVE=1 ;;",
        // The archive is saved from the local tag and renamed in the file
        // to the published name (never by `docker tag`), then gzipped.
        "SAVED=\"lanternfish/daemon:${VERSION}\"",
        "docker save \"$LOCAL\" |",
        "image-name.py\" \"$LOCAL\" \"$SAVED\" |",
        "gzip -n -9 >\"$PART/$NAME.tmp\"",
        ">IMAGE-SHA256SUMS",
    ] {
        assert!(rel.contains(want), "release.sh lacks {want:?}");
    }
}

/// The shell scripts parse under the bash macOS ships (3.2) as well as the
/// one on `PATH`.
#[test]
fn scripts_parse() {
    let mut shells = vec!["bash".to_string()];
    if std::path::Path::new("/bin/bash").exists() {
        shells.push("/bin/bash".into());
    }
    for sh in &shells {
        for f in [
            "ops/quickstart/quickstart.sh",
            "ops/quickstart/smoke.sh",
            "ops/release/build-inner.sh",
            "scripts/release.sh",
            "scripts/release-test.sh",
            "ops/release/smoke.sh",
            "ops/release/elf-arch.sh",
            "ops/release/check-static.sh",
            "ops/release/quickstart-archive.sh",
            "ops/release/build-darwin.sh",
            "scripts/release-manifest.sh",
            "scripts/release-manifest-test.sh",
            "scripts/release-sign.sh",
            "scripts/release-image-sources.sh",
            "scripts/release-image-sources-test.sh",
            "scripts/release-installer.sh",
            "ops/install/install.sh.in",
            "ops/install/install-test.sh",
            "scripts/release-finish.sh",
            "scripts/release-finish-test.sh",
            "ops/install/clean-machine.sh",
            "ops/install/clean-machine-steps.sh",
            "ops/install/clean-machine-test.sh",
        ] {
            let out = Command::new(sh)
                .arg("-n")
                .arg(root().join(f))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{sh} -n {f}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    for f in ["ops/quickstart/quickstart.sh", "ops/quickstart/smoke.sh"] {
        let mode = std::fs::metadata(root().join(f))
            .unwrap()
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0, "{f} is not executable");
    }
}

/// One shell function of `quickstart.sh`, from `name() {` to its lone `}`.
fn script_function(script: &str, name: &str) -> String {
    let start = script
        .find(&format!("\n{name}() {{"))
        .unwrap_or_else(|| panic!("quickstart.sh defines {name}"))
        + 1;
    let len = script[start..]
        .find("\n}\n")
        .unwrap_or_else(|| panic!("{name} ends with a lone }}"))
        + 3;
    script[start..start + len].to_string()
}

/// What `wait_listening` did.
struct Wait {
    ok: bool,
    stdout: String,
    stderr: String,
    /// `dc stop` was run.
    stopped: bool,
}

/// Runs the script's `wait_listening` (with the functions it calls) under
/// bash with `docker` and `dc` stubbed: the stub's `logs` answers with
/// `before` for the first `polls` calls and with `before` + `after` from
/// then on. `WAIT_S` is `wait_s`; `sleep` is a no-op.
fn run_wait(before: &str, after: &str, polls: u32, wait_s: u32) -> Wait {
    let script = read("ops/quickstart/quickstart.sh");
    let funcs: String = [
        "safe",
        "fetch_failures",
        "startup_list",
        "num_field",
        "show_repos",
        "nothing_served",
        "wait_listening",
    ]
    .iter()
    .map(|f| script_function(&script, f))
    .collect::<Vec<_>>()
    .join("\n");
    let dir = tempfile::tempdir().unwrap();
    let (b, a) = (dir.path().join("before"), dir.path().join("after"));
    std::fs::write(&b, before).unwrap();
    std::fs::write(&a, after).unwrap();
    let n = dir.path().join("n");
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let stopped = dir.path().join("stopped");
    let harness = format!(
        r#"set -euo pipefail
export LC_ALL=C
ME=quickstart.sh WAIT_S={wait_s} STATE='{state}' MISSING=0 STALE=0 CONFIGURED= INDEXED=
die() {{ printf 'quickstart.sh: %s\n' "$*" >&2; exit 1; }}
say() {{ printf '%s\n' "$*"; }}
sleep() {{ :; }}
container() {{ printf 'c1'; }}
dc() {{ printf '%s\n' "$*" >>'{stopped}'; }}
docker() {{
  case "$1" in
    inspect) case "$3" in *StartedAt*) printf '2026-12-03T00:00:00Z\n' ;; *) printf 'true\n' ;; esac ;;
    logs)
      local k; k=$(( $(cat '{n}' 2>/dev/null || echo 0) + 1 )); echo "$k" >'{n}'
      cat '{b}'
      if (( k > {polls} )); then cat '{a}'; fi
      if (( k > 50 )); then printf 'stub: too many polls\n' >&2; kill -TERM $$; fi ;;
  esac
}}
{funcs}
wait_listening
echo "MISSING=$MISSING INDEXED=$INDEXED CONFIGURED=$CONFIGURED STALE=$STALE"
"#,
        state = state.display(),
        stopped = stopped.display(),
        n = n.display(),
        b = b.display(),
        a = a.display(),
    );
    let out = Command::new("bash")
        .arg("-c")
        .arg(&harness)
        .output()
        .unwrap();
    Wait {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        stopped: std::fs::read_to_string(&stopped)
            .unwrap_or_default()
            .contains("stop"),
    }
}

/// A `reconcile_failed` line as the daemon writes it (keys sorted; the
/// error is JSON-escaped and may hold `\n`).
fn fail_line(repo: &str) -> String {
    fail_line_with(
        repo,
        "transient: ls-remote failed (exit status: 128): fatal: unable to connect to h:\\nerrno=Connection refused",
    )
}

fn fail_line_with(repo: &str, error: &str) -> String {
    format!(
        "{{\"error\":\"{error}\",\"event\":\"reconcile_failed\",\"host\":\"local\",\"level\":\"warn\",\"repo\":\"git://127.0.0.1:9418/{repo}.git\",\"role\":\"sync\"}}\n"
    )
}

fn published(generation: u64, refs: u64) -> String {
    format!(
        "{{\"elapsed_ms\":35,\"event\":\"generation_published\",\"generation\":{generation},\"held\":0,\"kind\":\"built\",\"level\":\"info\",\"refs\":{refs},\"role\":\"index\",\"withheld\":0}}\n"
    )
}

fn query_listening(generation: u64) -> String {
    format!(
        "{{\"addr\":\"0.0.0.0:18765\",\"event\":\"listening\",\"generation\":{generation},\"level\":\"info\",\"listener\":\"query\",\"role\":\"serve\"}}\n"
    )
}

/// `startup_unserved` for each repo (reason `fetch_failed`), then
/// `startup_indexed`, as `run.rs::report_startup` logs them.
fn startup(generation: u64, refs: u64, configured: usize, unserved: &[&str]) -> String {
    let u: Vec<_> = unserved
        .iter()
        .map(|r| (*r, "fetch_failed", "stored error"))
        .collect();
    startup_with(generation, refs, configured, &u, &[])
}

/// The same with each unserved repository's `(name, reason, last_error)`
/// and the stale ones' `(name, last_error)`.
fn startup_with(
    generation: u64,
    refs: u64,
    configured: usize,
    unserved: &[(&str, &str, &str)],
    stale: &[(&str, &str)],
) -> String {
    let mut t = String::new();
    for (r, why, e) in unserved {
        let last = if *why == "fetch_failed" {
            format!(",\"last_error\":\"{e}\"")
        } else {
            String::new()
        };
        t.push_str(&format!(
            "{{\"event\":\"startup_unserved\",\"host\":\"local\"{last},\"level\":\"warn\",\"reason\":\"{why}\",\"repo\":\"local/{r}\",\"role\":\"index\",\"url\":\"git://127.0.0.1:9418/{r}.git\"}}\n"
        ));
    }
    for (r, e) in stale {
        t.push_str(&format!(
            "{{\"event\":\"startup_stale\",\"host\":\"local\",\"last_error\":\"{e}\",\"level\":\"warn\",\"repo\":\"local/{r}\",\"role\":\"index\",\"url\":\"git://127.0.0.1:9418/{r}.git\"}}\n"
        ));
    }
    t.push_str(&format!(
        "{{\"configured\":{configured},\"event\":\"startup_indexed\",\"generation\":{generation},\"level\":\"info\",\"refs\":{refs},\"role\":\"index\",\"stale\":{},\"unconfigured_served\":0,\"unserved\":{}}}\n",
        stale.len(),
        unserved.len()
    ));
    t
}

/// Review finding (install, HIGH): repositories that keep failing to fetch
/// must not abort `up` while the daemon goes on to index and serve the
/// others; the script names the ones that are not indexed.
#[test]
fn quickstart_wait_survives_repeated_fetch_failures() {
    let before = format!(
        "{}{}{}{}{{\"event\":\"first_round_done\"}}\n",
        fail_line("bad1"),
        fail_line("bad2"),
        fail_line("bad3"),
        fail_line("bad1")
    );
    let after = format!(
        "{}{}{}",
        published(1, 12),
        startup(1, 12, 5, &["bad1", "bad2", "bad3"]),
        query_listening(1)
    );
    let w = run_wait(&before, &after, 3, 30);
    assert!(
        w.ok,
        "wait_listening died: stdout={} stderr={}",
        w.stdout, w.stderr
    );
    assert!(
        w.stdout
            .contains("ready: \"generation\":1; indexed: 2 of 5 configured repositories"),
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("NOT INDEXED: 3 of 5"), "{}", w.stdout);
    assert!(!w.stopped);

    // Fatal events still stop the wait early.
    let fatal = "{\"event\":\"index_failed\",\"error\":\"x\"}\n";
    let w = run_wait(fatal, "", 100, 30);
    assert!(!w.ok);
    assert!(w.stderr.contains("cannot build the index"), "{}", w.stderr);

    // An ops-listener `listening` line does not end the wait.
    let ops = "{\"event\":\"listening\",\"listener\":\"ops\"}\n";
    let w = run_wait(
        ops,
        &format!("{}{}", startup(2, 4, 5, &[]), query_listening(2)),
        2,
        30,
    );
    assert!(w.ok, "{}", w.stderr);
    assert!(w.stdout.contains("\"generation\":2"), "{}", w.stdout);
    assert!(!w.stdout.contains("NOT INDEXED"), "{}", w.stdout);
    assert!(
        w.stdout.contains("MISSING=0 INDEXED=5 CONFIGURED=5"),
        "{}",
        w.stdout
    );
}

/// The gap left by the HIGH fix: when every fetch fails the daemon still
/// publishes a generation with no refs and logs `listening` at once, and
/// the search page names none of them. `up` must not print a token banner
/// over an empty index: it names each repository with its reason, stops
/// the containers and exits non-zero at once, never blaming the size of
/// the repositories. Partial failure goes on, but names the missing ones.
#[test]
fn quickstart_wait_reports_when_nothing_could_be_fetched() {
    let six = [
        "alpha",
        "alpha-fork",
        "edge",
        "empty/.git",
        "vendorer",
        "wc/.git",
    ];
    let mut before = String::new();
    for _round in 0..2 {
        for r in six {
            before.push_str(&fail_line(r));
        }
    }
    before.push_str("{\"event\":\"first_round_done\"}\n");
    before.push_str(&published(0, 0));
    before.push_str(&startup(0, 0, 6, &six));
    before.push_str(&query_listening(0));
    let w = run_wait(&before, "", 0, 30);
    assert!(!w.ok, "an empty index looked ready: {}", w.stdout);
    for r in six {
        assert!(
            w.stderr.contains(&format!("git://127.0.0.1:9418/{r}.git")),
            "{r} not named: {}",
            w.stderr
        );
    }
    assert!(w.stderr.contains("Connection refused"), "{}", w.stderr);
    assert!(w.stderr.contains("6 of 6"), "{}", w.stderr);
    assert!(!w.stderr.contains("LF_WAIT_S"), "{}", w.stderr);
    assert!(!w.stdout.contains("ready: "), "{}", w.stdout);
    assert!(w.stopped, "the containers were left serving an empty index");
    assert_eq!(
        w.stderr.matches("fetch failed:").count(),
        6,
        "each once: {}",
        w.stderr
    );
    assert!(!w.stderr.contains("\\n"), "{}", w.stderr);

    // No failure, but nothing to index (no repository has a commit).
    let before = format!(
        "{}{}{}",
        published(0, 0),
        startup_with(0, 0, 2, &[("e1", "no_ref", ""), ("e2", "no_ref", "")], &[]),
        query_listening(0)
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(!w.ok && w.stopped, "{} {}", w.stdout, w.stderr);
    assert!(w.stderr.contains("nothing to index"), "{}", w.stderr);

    // One of three failed: `up` goes on and names it as not indexed.
    let before = format!(
        "{}{}{}{}",
        fail_line("typo"),
        published(1, 9),
        startup(1, 9, 3, &["typo"]),
        query_listening(1)
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(w.ok, "{}", w.stderr);
    assert!(w.stdout.contains("NOT INDEXED: 1 of 3"), "{}", w.stdout);
    assert!(
        w.stdout
            .contains("local/typo  git://127.0.0.1:9418/typo.git"),
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("fetch failed: transient"), "{}", w.stdout);
    assert!(w.stdout.contains("MISSING=1 INDEXED=2"), "{}", w.stdout);
    assert!(!w.stopped);
}

/// Install review (restart readiness): `up GOOD` then `up TYPO` without a
/// destroy. The daemon restarts over the existing index, so the query
/// `listening` (old generation) comes before any fetch. `up` must wait for
/// `startup_indexed`, then refuse: nothing is served for this
/// configuration. With GOOD plus TYPO it goes on and names TYPO.
#[test]
fn quickstart_wait_checks_a_restart_over_an_existing_index() {
    // GOOD then TYPO: `listening` first, from the old generation.
    let later = format!(
        "{}{}{}",
        fail_line("typo"),
        published(2, 0),
        startup(2, 0, 1, &["typo"])
    );
    let w = run_wait(&query_listening(1), &later, 3, 30);
    assert!(
        !w.ok,
        "ready over an index that serves nothing: {} {}",
        w.stdout, w.stderr
    );
    assert!(w.stopped);
    assert!(w.stderr.contains("1 of 1"), "{}", w.stderr);
    assert!(w.stderr.contains("typo.git"), "{}", w.stderr);
    assert!(!w.stdout.contains("ready: "), "{}", w.stdout);

    // GOOD plus TYPO: goes on, names the typo, counts what is indexed.
    let later = format!(
        "{}{}{}",
        fail_line("typo"),
        published(2, 7),
        startup(2, 7, 2, &["typo"])
    );
    let w = run_wait(&query_listening(1), &later, 3, 30);
    assert!(w.ok, "{}", w.stderr);
    assert!(
        w.stdout.contains("indexed: 1 of 2 configured repositories"),
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("NOT INDEXED: 1 of 2"), "{}", w.stdout);

    // No startup_indexed by the deadline: the failures seen are listed,
    // and the size of the repositories is not blamed.
    let w = run_wait(
        &format!("{}{}", query_listening(1), fail_line("typo")),
        "",
        0,
        0,
    );
    assert!(!w.ok);
    assert!(w.stderr.contains("typo.git"), "{}", w.stderr);
    assert!(!w.stderr.contains("LF_WAIT_S"), "{}", w.stderr);
}

/// Install review (LOW): git's stderr reaches the operator's terminal
/// through the `error` field. serde_json does not escape U+0080..U+009F,
/// so C1 controls (here CSI in UTF-8: `\xc2\x9b`) arrive raw; the script
/// prints only printable ASCII from such fields.
#[test]
fn quickstart_wait_prints_only_printable_ascii_from_the_log() {
    let evil = "remote: \u{9b}2J\u{9b}31m owned";
    let before = format!(
        "{}{}{}{}",
        fail_line_with("typo", evil),
        published(1, 9),
        startup(1, 9, 3, &["typo"]),
        query_listening(1)
    );
    assert!(before.as_bytes().windows(2).any(|w| w == [0xc2, 0x9b]));
    let w = run_wait(&before, "", 0, 30);
    assert!(w.ok, "{}", w.stderr);
    for (what, out) in [("stdout", &w.stdout), ("stderr", &w.stderr)] {
        assert!(
            out.bytes()
                .all(|b| b == b'\n' || b == b'\t' || (0x20..0x7f).contains(&b)),
            "{what} carries a non-printable byte: {out:?}"
        );
    }
    assert!(w.stdout.contains("remote: ??2J??31m owned"), "{}", w.stdout);
    // The same for the empty-index refusal on stderr.
    let before = format!(
        "{}{}{}",
        fail_line_with("typo", evil),
        startup(0, 0, 1, &["typo"]),
        query_listening(0)
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(!w.ok);
    assert!(
        w.stderr
            .bytes()
            .all(|b| b == b'\n' || b == b'\t' || (0x20..0x7f).contains(&b)),
        "{:?}",
        w.stderr
    );
}

/// Runs the real `quickstart.sh` under bash with `docker` stubbed: the
/// stub appends its arguments to `docker.calls` and runs `docker.sh` (if the
/// test wrote one) or fails. `LF_STATE_DIR` and `HOME` are private to the
/// run. Returns (exit status, stdout, stderr, the temporary directory).
fn run_script(
    args: &[&str],
    docker_sh: &str,
    envs: &[(&str, &str)],
) -> (bool, String, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = dir.path().join("docker.calls");
    std::fs::write(dir.path().join("docker.sh"), docker_sh).unwrap();
    let stub = bin.join("docker");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/bash\nprintf '%s\\n' \"$*\" >>'{}'\nsource '{}'\nexit 1\n",
            calls.display(),
            dir.path().join("docker.sh").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new("bash")
        .arg(root().join("ops/quickstart/quickstart.sh"))
        .args(args)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", dir.path())
        .env("LF_STATE_DIR", dir.path().join("state"))
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        dir,
    )
}

/// Review finding (install, LOW): a `--url` that may carry a credential
/// (userinfo, a query, a fragment), given directly or in a `--url-file`, is
/// refused with its position before anything is kept, before Docker is
/// asked anything, and without the value on the terminal.
#[test]
fn quickstart_refuses_a_credential_in_a_url() {
    let bad = [
        "https://user:s3cr3t@h.example.test/r.git",
        "https://s3cr3t@h.example.test/r.git",
        "https://h.example.test/r.git?private_token=s3cr3t",
        "https://h.example.test/r.git#s3cr3t",
        "http://user:s3cr3t@h.example.test/r.git",
    ];
    for b in bad {
        let (ok, stdout, stderr, dir) = run_script(
            &["up", "--url", "https://h.example.test/ok.git", "--url", b],
            "",
            &[],
        );
        let all = format!("{stdout}{stderr}");
        assert!(!ok, "{b:?} accepted: {all}");
        assert!(!all.contains("s3cr3t"), "{b:?} echoed: {all}");
        assert!(all.contains("--url number 2:"), "{b:?}: {all}");
        assert!(!dir.path().join("state").exists(), "{b:?}: state was kept");
        assert!(
            !dir.path().join("docker.calls").exists(),
            "{b:?}: docker was run"
        );
        // The same in a --url-file.
        let f = dir.path().join("urls");
        std::fs::write(&f, format!("# list\nhttps://h.example.test/ok.git\n{b}\n")).unwrap();
        let (ok, stdout, stderr, d2) =
            run_script(&["up", "--url-file", f.to_str().unwrap()], "", &[]);
        let all = format!("{stdout}{stderr}");
        assert!(!ok && !all.contains("s3cr3t"), "{b:?}: {all}");
        assert!(all.contains("--url number 2:"), "{b:?}: {all}");
        assert!(!d2.path().join("state").exists());
    }
}

/// Arguments kept by a `quickstart.sh` from before the credential check
/// (an `args` file with a credential in a URL): every command refuses them
/// without showing the URL and says how to remove them, and `destroy`
/// still removes the kept directory.
#[test]
fn quickstart_kept_credential_is_refused_and_destroy_removes_it() {
    let seed = |dir: &std::path::Path| {
        let st = dir.join("state").join("lanternfish-quickstart");
        std::fs::create_dir_all(&st).unwrap();
        std::fs::write(
            st.join("args"),
            "image=lanternfish/daemon:0.1.0\nport=8765\nrepos=\nuid=\ngid=\nmemory=4g\ndisk_floor_gb=5\nurl=https://user:s3cr3t@h.example.test/r.git\n",
        )
        .unwrap();
        st
    };
    // `status` (no docker needed before the state is read).
    let dir = tempfile::tempdir().unwrap();
    let docker_ok = "[[ \"$1\" == compose ]] && exit 0\n";
    let run = |args: &[&str], dir: &std::path::Path| {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("docker");
        std::fs::write(&stub, format!("#!/bin/bash\n{docker_ok}exit 1\n")).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new("bash")
            .arg(root().join("ops/quickstart/quickstart.sh"))
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", dir)
            .env("LF_STATE_DIR", dir.join("state"))
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let st = seed(dir.path());
    for cmd in ["status", "token", "down", "start"] {
        let (ok, all) = run(&[cmd], dir.path());
        assert!(!ok, "{cmd}: {all}");
        assert!(!all.contains("s3cr3t"), "{cmd}: {all}");
        assert!(all.contains("destroy --yes"), "{cmd}: {all}");
    }
    let (ok, all) = run(&["destroy", "--yes"], dir.path());
    assert!(ok, "destroy: {all}");
    assert!(!all.contains("s3cr3t"), "{all}");
    assert!(!st.exists(), "destroy left the kept arguments: {all}");
}

/// A `docker` stub for `up` up to the image check: Docker Desktop 29.2,
/// the compose plugin, and `image inspect` answering for the tags in
/// `loaded` (each with the quick start's TLS label, as this version's
/// image has), and "No such image" for any other, as docker does (`image
/// ls` lists them). Everything after (compose runs)
/// fails, so `up` stops at the disk preflight, after the arguments are
/// kept.
fn docker_with_images(loaded: &[&str]) -> String {
    let list: String = loaded.iter().map(|t| format!("{t}\\n")).collect();
    let tags = loaded
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join("|");
    let tags = if tags.is_empty() {
        "'-none-'".to_string()
    } else {
        tags
    };
    format!(
        r#"case "$1" in
  compose) [[ "$2" == version ]] && exit 0 ;;
  version) echo 29.2.0; exit 0 ;;
  info) echo 'Docker Desktop'; exit 0 ;;
  image)
    case "$2" in
      inspect)
        case "${{@: -1}}" in {tags}) case "$*" in *quickstart-tls*) echo '"1"' ;; *) echo sha256:0123 ;; esac; exit 0 ;; esac
        echo "Error response from daemon: No such image: ${{@: -1}}" >&2; exit 1 ;;
      ls) printf '{list}lanternfish/daemon:<none>\n'; exit 0 ;;
    esac ;;
esac
"#
    )
}

/// Review finding (install, LOW): `scripts/release.sh --image
/// --allow-dirty` tags a dirty checkout's image `<version>-dirty`, which
/// the script's default image never matched. With only that tag loaded,
/// `up` uses it and says so; with `LF_IMAGE` naming a missing image, or no
/// match, the refusal lists the lanternfish images that are loaded and
/// names `LF_IMAGE`.
#[test]
fn quickstart_finds_a_dirty_image_and_lists_loaded_ones() {
    let v = {
        let c = read("Cargo.toml");
        let i = c.find("[workspace.package]").unwrap();
        let l = c[i..]
            .lines()
            .find(|l| l.starts_with("version = "))
            .unwrap();
        l.split('"').nth(1).unwrap().to_string()
    };
    let bare = format!("lanternfish/daemon:{v}");
    let dirty = format!("{bare}-dirty");
    let up = [
        "up",
        "--url",
        "https://h.example.test/ok.git",
        "--port",
        "47613",
    ];

    // Only the -dirty tag: used, with a note, and kept for later commands.
    let (_, stdout, stderr, dir) = run_script(&up, &docker_with_images(&[&dirty]), &[]);
    assert!(
        stderr.contains(&format!("using {dirty}")),
        "{stdout}{stderr}"
    );
    assert!(!stderr.contains("is not loaded. This script"), "{stderr}");
    let kept = std::fs::read_to_string(
        dir.path()
            .join("state")
            .join("lanternfish-quickstart")
            .join("args"),
    )
    .unwrap_or_else(|e| panic!("arguments not kept ({e}): {stderr}"));
    assert!(kept.contains(&format!("image={dirty}\n")), "{kept}");

    // The bare tag wins when both are loaded; no note.
    let (_, _, stderr, _) = run_script(&up, &docker_with_images(&[&bare, &dirty]), &[]);
    assert!(!stderr.contains("using "), "{stderr}");

    // LF_IMAGE names a missing image: never replaced; the loaded ones are
    // listed and LF_IMAGE is named.
    let (ok, _, stderr, _) = run_script(
        &up,
        &docker_with_images(&[&dirty]),
        &[("LF_IMAGE", "lanternfish/daemon:9.9.9")],
    );
    assert!(!ok);
    assert!(
        stderr.contains("lanternfish/daemon:9.9.9 is not loaded"),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("  {dirty}")), "{stderr}");
    assert!(stderr.contains("LF_IMAGE"), "{stderr}");
    assert!(!stderr.contains("<none>"), "{stderr}");

    // Nothing loaded: how to get the image.
    let (ok, _, stderr, _) = run_script(&up, &docker_with_images(&[]), &[]);
    assert!(!ok);
    assert!(stderr.contains("scripts/release.sh --image"), "{stderr}");
    assert!(stderr.contains("LF_IMAGE"), "{stderr}");
}

/// Install re-review (MEDIUM): on a restart, a repository whose fetch
/// failed before the start may log no `reconcile_failed` after it; its
/// reason must come from the daemon (`reason`, `last_error`), never fall
/// back to "nothing to index".
#[test]
fn quickstart_wait_takes_the_reason_from_the_daemon() {
    let before = format!(
        "{}{}",
        query_listening(3),
        startup_with(
            3,
            0,
            1,
            &[("typo", "fetch_failed", "fatal: unable to connect earlier")],
            &[]
        )
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(!w.ok);
    assert!(
        w.stderr
            .contains("fetch failed: fatal: unable to connect earlier"),
        "{}",
        w.stderr
    );
    assert!(!w.stderr.contains("nothing to index"), "{}", w.stderr);
    // Partial: the same reason for a NOT INDEXED one; `no_ref` alone says
    // "nothing to index"; `not_fetched` says so.
    let before = format!(
        "{}{}",
        query_listening(3),
        startup_with(
            3,
            9,
            4,
            &[
                ("typo", "fetch_failed", "fatal: stored"),
                ("empty", "no_ref", ""),
                ("new", "not_fetched", "")
            ],
            &[]
        )
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(w.ok, "{}", w.stderr);
    assert!(
        w.stdout.contains("fetch failed: fatal: stored"),
        "{}",
        w.stdout
    );
    assert_eq!(
        w.stdout.matches("nothing to index").count(),
        1,
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("not fetched yet"), "{}", w.stdout);
}

/// Install re-review (MEDIUM): every fetch fails on a restart, but the
/// previous index still serves the configured repositories. That is not
/// complete: each is named STALE with its error, and the count line says
/// how many answer only from the previous index.
#[test]
fn quickstart_wait_names_repositories_served_only_from_the_previous_index() {
    let before = format!(
        "{}{}{}{}",
        query_listening(5),
        fail_line("a"),
        fail_line("b"),
        startup_with(
            5,
            12,
            2,
            &[],
            &[("a", "fatal: stored a"), ("b", "fatal: stored b")]
        )
    );
    let w = run_wait(&before, "", 0, 30);
    assert!(w.ok, "{}", w.stderr);
    assert!(
        w.stdout.contains(
            "indexed: 2 of 2 configured repositories (2 of them only from the previous index: their last fetch failed)"
        ),
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("STALE: 2 repositories"), "{}", w.stdout);
    for r in ["a", "b"] {
        assert!(
            w.stdout
                .contains(&format!("local/{r}  git://127.0.0.1:9418/{r}.git")),
            "{}",
            w.stdout
        );
    }
    // This start's own error wins over the stored one.
    assert!(w.stdout.contains("fetch failed: transient"), "{}", w.stdout);
    assert!(w.stdout.contains("STALE=2"), "{}", w.stdout);
}

/// The refusal of an `up` that serves nothing says what is kept: in solo
/// mode the data only (the sign-in token is new at every start); in team
/// mode, as before, the data and the token.
#[test]
fn quickstart_refusal_says_what_is_kept() {
    let script = read("ops/quickstart/quickstart.sh");
    let f = script_function(&script, "nothing_served");
    for (team, want, not) in [
        (
            "0",
            "The containers were stopped; the data is kept.",
            "token are kept",
        ),
        (
            "1",
            "The containers were stopped; the data and the token are kept.",
            "the data is kept",
        ),
    ] {
        let out = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -euo pipefail\ndie() {{ printf '%s\\n' \"$*\" >&2; exit 1; }}\nTEAM={team}\n{f}\nnothing_served '' 'local/typo'"
            ))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "TEAM={team}: {err}");
        assert!(
            err.contains("no configured repository could be fetched"),
            "TEAM={team}: {err}"
        );
        assert!(err.contains(want), "TEAM={team}: {err}");
        assert!(!err.contains(not), "TEAM={team}: {err}");
    }
}

/// Install review (MEDIUM, round 3): a repository inside its backoff is
/// not retried at a start (beyond `STARTUP_RETRY_CAP`), so this start has
/// no `reconcile_failed` for it. `up` gives the stored failure, says it is
/// from before this start and when it is tried again, and never says
/// "nothing to index"; the refusal names a fetch problem.
#[test]
fn quickstart_wait_labels_a_failure_from_before_this_start() {
    let line = "{\"event\":\"startup_unserved\",\"host\":\"local\",\"last_error\":\"fatal: stored earlier\",\"level\":\"warn\",\"next_try_s\":41,\"reason\":\"fetch_failed\",\"repo\":\"local/typo\",\"role\":\"index\",\"this_start\":false,\"url\":\"git://127.0.0.1:9418/typo.git\"}\n";
    let tail = "{\"configured\":1,\"event\":\"startup_indexed\",\"generation\":3,\"level\":\"info\",\"refs\":0,\"role\":\"index\",\"stale\":0,\"unconfigured_served\":0,\"unserved\":1}\n";
    let before = format!("{}{line}{tail}", query_listening(3));
    let w = run_wait(&before, "", 0, 30);
    assert!(!w.ok);
    assert!(
        w.stderr.contains(
            "fetch failed before this start, not tried again yet (retried within 42 s): fatal: stored earlier"
        ),
        "{}",
        w.stderr
    );
    assert!(
        w.stderr
            .contains("no configured repository could be fetched"),
        "{}",
        w.stderr
    );
    assert!(!w.stderr.contains("nothing to index"), "{}", w.stderr);
}

/// Install review (LOW, round 3): a repository quarantined on its first
/// fetch (over the size cap) is named with that cause and what to do,
/// not "not fetched yet".
#[test]
fn quickstart_wait_names_a_quarantined_repository() {
    let q = "{\"cause\":\"the repository is over the size cap for one repository\",\"event\":\"startup_unserved\",\"host\":\"local\",\"level\":\"warn\",\"reason\":\"quarantined\",\"repo\":\"local/big\",\"role\":\"index\",\"this_start\":true,\"url\":\"git://127.0.0.1:9418/big.git\"}\n";
    let tail = "{\"configured\":2,\"event\":\"startup_indexed\",\"generation\":3,\"level\":\"info\",\"refs\":5,\"role\":\"index\",\"stale\":0,\"unconfigured_served\":0,\"unserved\":1}\n";
    let before = format!("{}{q}{tail}", query_listening(3));
    let w = run_wait(&before, "", 0, 30);
    assert!(w.ok, "{}", w.stderr);
    assert!(
        w.stdout
            .contains("quarantined: the repository is over the size cap for one repository"),
        "{}",
        w.stdout
    );
    assert!(w.stdout.contains("max_mirror_bytes"), "{}", w.stdout);
    assert!(!w.stdout.contains("not fetched yet"), "{}", w.stdout);
}

/// Install review (LOW, round 4): when nothing is served, the refusal's
/// headline follows the reasons the daemon gave: all quarantined is not a
/// reachability problem; a mix names each kind with its count; a
/// repository fetched after the index run began is not "nothing to
/// index".
#[test]
fn quickstart_refusal_follows_the_reasons() {
    let line = |r: &str, why: &str, extra: &str| {
        format!(
            "{{{extra}\"event\":\"startup_unserved\",\"host\":\"local\",\"level\":\"warn\",\"reason\":\"{why}\",\"repo\":\"local/{r}\",\"role\":\"index\",\"this_start\":true,\"url\":\"git://127.0.0.1:9418/{r}.git\"}}\n"
        )
    };
    let tail = |n: usize| {
        format!(
            "{{\"configured\":{n},\"event\":\"startup_indexed\",\"generation\":3,\"level\":\"info\",\"refs\":0,\"role\":\"index\",\"stale\":0,\"unconfigured_served\":0,\"unserved\":{n}}}\n"
        )
    };
    let q = line("big", "quarantined", "\"cause\":\"over the size cap\",");
    // All quarantined.
    let w = run_wait(&format!("{}{q}{}", query_listening(3), tail(1)), "", 0, 30);
    assert!(!w.ok);
    assert!(
        w.stderr
            .contains("every configured repository is quarantined"),
        "{}",
        w.stderr
    );
    assert!(!w.stderr.contains("could be fetched"), "{}", w.stderr);
    assert!(!w.stderr.contains("reachable"), "{}", w.stderr);
    // Mixed: one quarantined, one failed, one fetched during the run.
    let f = line("typo", "fetch_failed", "\"last_error\":\"fatal: x\",");
    let p = line("late", "fetched_not_indexed_yet", "");
    let w = run_wait(
        &format!("{}{q}{f}{p}{}", query_listening(3), tail(3)),
        "",
        0,
        30,
    );
    assert!(!w.ok);
    assert!(
        w.stderr.contains(
            "nothing is searchable for this configuration (each repository's reason is above): 1 could not be fetched (check the values and that they are reachable); 1 quarantined (over the size cap for one repository); 1 were fetched after the index run began (run up again)."
        ),
        "{}",
        w.stderr
    );
    assert!(
        w.stderr
            .contains("fetched, but after this index run began: the next index run adds it"),
        "{}",
        w.stderr
    );
    assert!(!w.stderr.contains("nothing to index"), "{}", w.stderr);
}
