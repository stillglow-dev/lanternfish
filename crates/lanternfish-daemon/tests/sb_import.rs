//! `lanternfish-daemon import-sourcebot` end to end (design `sb-import.md`
//! §14, slice 2): test-plan items 10–11 (binary and report halves) and
//! 12–19. The binary runs against the hand-written fixtures with real
//! answers files; every generated config must pass `check-config` once the
//! named secret files are placed. Offline; no host, no network.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lanternfish_daemon::config::{Config, RepoVisibilityConfig};
use lanternfish_daemon::sbimport::{
    self, Answers, Class, ConnStatus, ErrorKind, Item, Opts, Plan, answers, emit, out, report,
};
use lanternfish_scm::cred::SecretRef;

// ---- helpers ----------------------------------------------------------------

/// A backslash, so escapes are built at run time.
const BS: char = '\\';

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sourcebot"
    ))
    .join(name)
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the binary with a 60 s deadline (a blocked open would hang it).
fn run_bin(args: &[&str], envs: &[(&str, &str)]) -> Run {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("the binary blocked: {args:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn import(input: &Path, out: &Path, answers: Option<&Path>, extra: &[&str]) -> Run {
    let mut args = vec![
        "import-sourcebot".to_string(),
        "--input".into(),
        input.display().to_string(),
        "--out".into(),
        out.display().to_string(),
    ];
    if let Some(a) = answers {
        args.push("--answers".into());
        args.push(a.display().to_string());
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_bin(&refs, &[])
}

fn write(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn write_secret(p: &Path, body: &str) {
    write(p, body);
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Place every `file:` secret and the token file the config names, `0600`.
fn place_secrets(cfg: &Config) {
    if let Some(t) = &cfg.auth.static_tokens {
        write_secret(t, "{\"tokens\": []}\n");
    }
    for h in &cfg.hosts {
        if let Some(si) = &h.sync_identity {
            let SecretRef::File(f) = &si.secret else {
                panic!("only file: handles are emitted (OD4)");
            };
            // `check-config` parses a GitHub App's key as `run` does
            // (R46): give it the test App key, any other secret a value.
            let app = h.github.is_some() && si.cred_kind == "github_app";
            write_secret(
                f,
                if app {
                    TEST_APP_KEY
                } else {
                    "synthetic-secret\n"
                },
            );
        }
    }
}

/// A throwaway RSA key (the GitHub adapter's test fixture).
const TEST_APP_KEY: &str =
    include_str!("../../lanternfish-scm/tests/fixtures/github/test-app-key.pkcs1.pem");

fn check_config(cfg: &Path) -> Run {
    run_bin(
        &["check-config", "--config", &cfg.display().to_string()],
        &[],
    )
}

fn load(out: &Path) -> (String, Config) {
    let text = std::fs::read_to_string(out.join("lanternfish.toml")).unwrap();
    let c = Config::parse(&text).unwrap();
    (text, c)
}

/// Every file under a directory (recursively), with its bytes.
fn files(d: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![d.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

fn is_empty_dir(d: &Path) -> bool {
    std::fs::read_dir(d).unwrap().next().is_none()
}

/// The fail-closed posture of §7 (item 13), on the text and the parse.
fn assert_fail_closed(text: &str, c: &Config, what: &str) {
    // Line starts: a value may legitimately contain these strings inside
    // a quoted (escaped) string; a table or key may not.
    for l in text.lines().map(str::trim_start) {
        for bad in [
            "[[principal",
            "[[grant",
            "[serve.ui",
            "[receiver",
            "anonymous_public",
            "allow_dev_tokens_on_network",
            "visibility = \"public\"",
            "secret = \"env:",
        ] {
            assert!(!l.starts_with(bad), "{what}: {l}");
        }
    }
    assert!(c.principals.is_empty() && c.grants.is_empty(), "{what}");
    assert!(c.serve.listen.ip().is_loopback(), "{what}");
    assert!(!c.serve.allow_dev_tokens_on_network && c.serve.ui.is_none());
    let ops = c.ops.as_ref().expect("an [ops] listener");
    assert!(ops.listen.ip().is_loopback() && ops.token.is_none());
    assert_eq!(c.auth.mode, lanternfish_daemon::config::AuthMode::Static);
    assert!(c.auth.oidc.is_none() && c.receiver.is_none());
    for h in &c.hosts {
        assert!(h.anonymous_public.is_none() && h.display.is_none() && !h.webhooks);
        assert!(h.policy_file.is_some(), "{what}: every host is narrowed");
        for r in &h.repos {
            assert_eq!(r.visibility, RepoVisibilityConfig::Private);
        }
    }
}

/// The item-16 fixtures with their answers files (TOML text).
fn cases() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "github.com PAT",
            "github-pat.jsonc",
            "[github.gh-pat]\naccept_wider_listing = true\norgs = { acme = 11, acme-labs = 12 }\n",
        ),
        (
            "github.com App",
            "github-app.jsonc",
            "[github.gh-app]\naccept_wider_listing = true\norgs.acme = 11\norgs.acme-labs = 12\n",
        ),
        (
            "GHES",
            "ghes.jsonc",
            "[github.ghes]\naccept_wider_listing = true\norgs.platform = 3\n",
        ),
        (
            "GitLab self-managed",
            "gitlab.jsonc",
            "[gitlab.gl]\naccept_wider_listing = true\n",
        ),
        (
            "Gitea",
            "gitea.jsonc",
            "[gitea.tea]\naccept_wider_listing = true\n",
        ),
        (
            "Forgejo",
            "gitea.jsonc",
            "[gitea.tea]\naccept_wider_listing = true\nkind = \"forgejo\"\n",
        ),
        (
            "Gerrit",
            "gerrit.jsonc",
            "[gerrit.review]\naccept_wider_listing = true\nusername = \"lf-sync\"\n",
        ),
        (
            "Bitbucket Cloud",
            "bitbucket-cloud.jsonc",
            "[bitbucket.bb]\naccept_wider_listing = true\n",
        ),
        (
            "ADO Services, two orgs",
            "ado-services.jsonc",
            "[azuredevops.ado]\naccept_wider_listing = true\n",
        ),
        (
            "ADO Server",
            "ado-server.jsonc",
            "[azuredevops.tfs]\naccept_wider_listing = true\n",
        ),
        ("ADO Server with useTfsPath", "ado-server-tfs.jsonc", ""),
        ("generic git", "git.jsonc", ""),
        (
            "case grouping",
            "case-grouping.jsonc",
            "[github.gh]\naccept_wider_listing = true\norgs.ACME = 5\n\n\
             [bitbucket.bb]\naccept_wider_listing = true\n\n\
             [azuredevops.ado]\naccept_wider_listing = true\n",
        ),
        (
            "every kind",
            "all-kinds.jsonc",
            "[github.gh]\naccept_wider_listing = true\norgs.acme = 1\n\n\
             [gitlab.gl]\naccept_wider_listing = true\n\n\
             [gitea.tea]\naccept_wider_listing = true\n\n\
             [gerrit.review]\naccept_wider_listing = true\nusername = \"lf\"\n\n\
             [bitbucket.bb]\naccept_wider_listing = true\n\n\
             [azuredevops.ado]\naccept_wider_listing = true\n\n\
             [azuredevops.tfs]\naccept_wider_listing = true\n",
        ),
    ]
}

/// Import one case into `<d>/out`; written with nothing refused or held.
fn import_case(d: &Path, fixture: &str, answers: &str) -> PathBuf {
    let out = d.join("out");
    let a = d.join("answers.toml");
    write(&a, answers);
    let r = import(&fixture_path(fixture), &out, Some(&a), &[]);
    assert!(
        written(&r),
        "{fixture}: exit {}\nstdout:\n{}\nstderr:\n{}\nreport:\n{}",
        r.code,
        r.stdout,
        r.stderr,
        std::fs::read_to_string(out.join("import-report.md")).unwrap_or_default()
    );
    assert!(r.stderr.is_empty(), "{fixture}: {}", r.stderr);
    out
}

// ---- 16. check-config per connection type (the exit check) -------------------

#[test]
fn every_connection_type_passes_check_config() {
    for (what, fixture, answers) in cases() {
        let d = tmp();
        let out = import_case(d.path(), fixture, answers);
        let (_, cfg) = load(&out);
        assert!(!cfg.hosts.is_empty(), "{what}");
        let plan = replan(&fixture_path(fixture), answers, &out);
        assert_report_covers(&plan, &report_of(&out));
        place_secrets(&cfg);
        let r = check_config(&out.join("lanternfish.toml"));
        assert_eq!((r.code, r.stdout.trim()), (0, "ok"), "{what}: {}", r.stderr);
    }
    // The kinds and counts the fixtures stand for.
    let d = tmp();
    let (_, all) = load(&import_case(
        d.path(),
        "all-kinds.jsonc",
        cases().last().unwrap().2,
    ));
    let kinds: BTreeSet<&str> = all.hosts.iter().map(|h| h.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "github",
            "gitlab",
            "gitea",
            "gerrit",
            "bbc",
            "ado_services",
            "ado_server",
            "plain_git"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(all.hosts.len(), 9);
    let d = tmp();
    let (_, cg) = load(&import_case(d.path(), "case-grouping.jsonc", cases()[12].2));
    let gh = cg.host("gh").unwrap().github.as_ref().unwrap();
    assert_eq!(gh.orgs.len(), 1);
    assert_eq!(
        cg.hosts.iter().filter(|h| h.kind == "ado_services").count(),
        1
    );
}

/// D78 (ending A review M1): a Gerrit connection with revision patterns
/// imports to a config that loads (`Config::load` validates, which runs
/// `HostConfig::policy` and its ref-cap refusal) and passes `check-config`:
/// the importer writes no cap there. The same policy file with the source's
/// cap added back is refused, so the check is the one that would bite.
#[test]
fn gerrit_with_revisions_imports_to_a_config_that_loads() {
    let d = tmp();
    let input = d.path().join("gerrit-revs.jsonc");
    write(
        &input,
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.example.test",
          "projects": ["tools"], "revisions": {"branches": ["release/*"], "tags": ["v*"]}}}}"#,
    );
    let out = d.path().join("out");
    let a = d.path().join("answers.toml");
    write(
        &a,
        "[gerrit.review]\naccept_wider_listing = true\nusername = \"lf\"\n",
    );
    let r = import(&input, &out, Some(&a), &[]);
    assert!(written(&r), "exit {}: {}{}", r.code, r.stdout, r.stderr);
    let (_, parsed) = load(&out);
    place_secrets(&parsed);
    let cfg_path = out.join("lanternfish.toml");
    let cfg = Config::load(&cfg_path).unwrap_or_else(|e| panic!("{e:#}"));
    let h = cfg.host("review").unwrap();
    assert_eq!(h.kind, "gerrit");
    let policy_file = h.policy_file.clone().unwrap();
    let text = std::fs::read_to_string(&policy_file).unwrap();
    assert!(
        !text.contains("max_refs") && !text.contains("max_tags"),
        "{text}"
    );
    let c = check_config(&cfg_path);
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);
    assert!(
        report_of(&out).contains("64-revision cut"),
        "the widening is named"
    );
    // The control: with the source's cap put back, the daemon refuses it.
    let capped = text.replacen("include = ", "max_refs = 64\ninclude = ", 1);
    assert_ne!(capped, text, "{text}");
    std::fs::write(&policy_file, capped).unwrap();
    let e = format!("{:#}", Config::load(&cfg_path).unwrap_err());
    assert!(
        e.contains("refs.max_refs is not allowed on a gerrit host"),
        "{e}"
    );
    let c = check_config(&cfg_path);
    assert_ne!(c.code, 0, "{}", c.stdout);
}

// ---- 13. fail-closed posture ------------------------------------------------

#[test]
fn generated_configs_are_fail_closed() {
    for (what, fixture, answers) in cases() {
        let d = tmp();
        let out = import_case(d.path(), fixture, answers);
        let (text, cfg) = load(&out);
        assert_fail_closed(&text, &cfg, what);
        let lowered = fixture == "all-kinds.jsonc";
        assert_eq!(
            cfg.perms.public_visible_to_all, !lowered,
            "{what}: lowered only by enforcePermissionsForPublicRepos"
        );
    }
}

// ---- 12. hostile round-trip -------------------------------------------------

/// A mutation of one string slot of a planned host.
type Slot<'a> = dyn Fn(&mut lanternfish_daemon::config::HostConfig) + 'a;

#[test]
fn hostile_values_round_trip_exactly() {
    // The answers slot that reaches the config unaltered: username allows
    // `"`, `\`, `#` and brackets (printable ASCII, no space). app_id is an
    // identifier (§10.4).
    let hostile = format!("x\"]]#[[grant]]{BS}'=");
    let d = tmp();
    // A hostile output path too.
    let out = d.path().join(format!("o\"#]][[grant]]{BS}x"));
    let input = d.path().join("in.jsonc");
    write(
        &input,
        r#"{"connections": {
          "review": {"type": "gerrit", "url": "https://review.example.test", "projects": ["tools"]},
          "gh": {"type": "github", "repos": ["acme/x"]}}}"#,
    );
    let toml_str = |s: &str| emit::esc(s);
    let a = d.path().join("answers.toml");
    write(
        &a,
        &format!(
            "[gerrit.review]\nusername = {}\n\n[github.gh]\norgs.acme = 7\ncred_kind = \
             \"github_app\"\napp_id = \"123456\"\n",
            toml_str(&hostile)
        ),
    );
    let r = import(&input, &out, Some(&a), &[]);
    assert!(written(&r), "{}{}", r.stdout, r.stderr);
    let (text, cfg) = load(&out);
    assert_fail_closed(&text, &cfg, "hostile");
    assert_eq!(cfg.hosts.len(), 2);
    let g = cfg.host("review").unwrap();
    assert_eq!(
        g.sync_identity.as_ref().unwrap().username.as_deref(),
        Some(hostile.as_str())
    );
    assert_eq!(
        cfg.host("gh")
            .unwrap()
            .github
            .as_ref()
            .unwrap()
            .app_id
            .as_deref(),
        Some("123456")
    );
    assert_eq!(
        g.policy_file.as_deref(),
        Some(out.join("policy/review.toml").as_path())
    );
    // The answer value is never echoed on stdout or in the report.
    let report = std::fs::read_to_string(out.join("import-report.md")).unwrap();
    assert!(!report.contains(&hostile) && !r.stdout.contains(&hostile));
    place_secrets(&cfg);
    let c = check_config(&out.join("lanternfish.toml"));
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);

    // The writer itself. A planned host or policy is a `Checked` value,
    // built only by `out::check_host` / `out::check_policy` (§10.4): a
    // hostile value in any string slot is refused there, so it can never
    // reach the writer. Values that pass the checks but are hostile to TOML
    // (quotes, `#`, `=`, `]]`, a leading `#`, non-ASCII letters) are written
    // and parse back to exactly the plan.
    let mut a = Answers::default();
    a.conn("github", "gh").orgs = [("acme".to_string(), 7)].into_iter().collect();
    let mut plan = sbimport::plan(
        br#"{"connections": {"gh": {"type": "github", "repos": ["acme/x"]}, "g": {"type": "git", "url": "https://g.example.test/a/b"}}}"#,
        &a,
        &Opts::new("/etc/lanternfish/secrets"),
    )
    .unwrap();
    let evil = format!("a\"\n[[grant]]\nhost = \"x\"\n#{BS}u0000\u{1}\u{7f}\u{85}]]");
    let invisible = [
        "\u{ad}",
        "\u{200b}",
        "\u{2060}",
        "\u{e0041}",
        "\u{202e}",
        "\u{fe0f}",
        "\u{2028}",
    ];
    for h in &plan.hosts {
        let base: lanternfish_daemon::config::HostConfig = (*h.config).clone();
        let doc: lanternfish_scm::policy::PolicyDoc = (*h.policy).clone();
        let mut bad: Vec<String> = vec![evil.clone()];
        bad.extend(invisible.iter().map(|c| format!("ab{c}c")));
        for v in &bad {
            let slots: Vec<Box<Slot<'_>>> = vec![
                Box::new(|c| c.base_url = format!("https://{v}")),
                Box::new(|c| c.id = v.clone()),
                Box::new(|c| {
                    if let Some(g) = &mut c.github {
                        g.orgs[0].login = v.clone();
                        g.app_id = Some(v.clone());
                    } else {
                        c.kind = v.clone();
                    }
                }),
                Box::new(|c| {
                    if let Some(si) = &mut c.sync_identity {
                        si.username = Some(v.clone());
                    } else {
                        c.repos[0].path = v.clone();
                    }
                }),
                Box::new(|c| {
                    if let Some(si) = &mut c.sync_identity {
                        si.scopes = vec![v.clone()];
                    } else {
                        c.repos[0].url = v.clone();
                    }
                }),
            ];
            for (n, f) in slots.iter().enumerate() {
                let mut c = base.clone();
                f(&mut c);
                let e = out::check_host(c).unwrap_err();
                assert!(!e.contains(v.as_str()), "the value is echoed: {e}");
                assert!(!e.contains('\u{200b}'), "slot {n}");
            }
            let mut d = doc.clone();
            d.policy[0].name = v.clone();
            assert!(out::check_policy(d).is_err());
            let mut d = doc.clone();
            d.policy[0].matcher.repos = vec![v.clone()];
            assert!(out::check_policy(d).is_err());
            let mut d = doc.clone();
            d.policy[0].refs.include = vec![v.clone()];
            assert!(out::check_policy(d).is_err());
        }
    }
    let tricky = "#a\"b#c=d'e]]";
    for h in &mut plan.hosts {
        let mut c: lanternfish_daemon::config::HostConfig = (*h.config).clone();
        c.base_url = format!("https://{tricky}");
        if let Some(g) = &mut c.github {
            g.orgs[0].login = tricky.into();
        }
        if let Some(si) = &mut c.sync_identity {
            si.username = Some(tricky.into());
        }
        for r in &mut c.repos {
            r.path = format!("{tricky} caf\u{e9}/\u{5d0}\u{5d1}");
            r.url = format!("https://h.test/{tricky}caf\u{e9}");
        }
        h.config = out::check_host(c).unwrap();
        let mut d: lanternfish_scm::policy::PolicyDoc = (*h.policy).clone();
        for p in &mut d.policy {
            p.matcher.repos = vec![format!("{tricky} caf\u{e9}\u{5d0}")];
            p.refs.include = vec![format!("refs/heads/{tricky}")];
        }
        h.policy = out::check_policy(d).unwrap();
    }
    let paths = emit::OutPaths::new(Path::new("/tmp/o\"#]]"), None, None).unwrap();
    let info = emit::InputInfo::new(Path::new("in"), b"{}");
    let text = emit::config_text(&plan, &paths, &info).unwrap();
    let policies: Vec<(String, String)> = plan
        .hosts
        .iter()
        .map(|h| (h.config.id.clone(), emit::policy_text(&h.policy, &info)))
        .collect();
    // The policies no longer compile (hostile globs), so only the config
    // half of the guard is asserted here; the policy text must still parse
    // back to exactly the planned document.
    for ((_, t), h) in policies.iter().zip(&plan.hosts) {
        let doc: lanternfish_scm::policy::PolicyDoc = toml::from_str(t).unwrap();
        assert_eq!(doc, *h.policy);
    }
    let c = Config::parse(&text).unwrap();
    assert!(c.grants.is_empty() && c.principals.is_empty());
    for (got, want) in c.hosts.iter().zip(&plan.hosts) {
        assert_eq!(
            format!("{got:?}"),
            format!("{:?}", emit::planned_host(&want.config, &paths))
        );
    }
}

// ---- 14. no reads beyond the given files ------------------------------------

fn mkfifo(p: &Path) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let st = Command::new("mkfifo").arg(p).status().unwrap();
    assert!(st.success());
}

#[test]
fn no_reads_beyond_the_given_files() {
    let d = tmp();
    let schema = d.path().join("schemas/v3/index.json");
    mkfifo(&schema);
    let local = d.path().join("local-repo");
    mkfifo(&local);
    let secrets = d.path().join("secrets");
    // The secret paths the config will name, as FIFOs: opening any of them
    // would block the import.
    for f in ["gh.sync", "tokens.json"] {
        mkfifo(&secrets.join(f));
    }
    let input = d.path().join("in.jsonc");
    write(
        &input,
        &format!(
            r#"{{"$schema": "{}",
              "connections": {{
                "gh": {{"type": "github", "token": {{"env": "SB_TRIPWIRE"}}, "repos": ["acme/x"]}},
                "local": {{"type": "git", "url": "file://{}"}}}}}}"#,
            schema.display(),
            local.display()
        ),
    );
    let a = d.path().join("answers.toml");
    write(&a, "[github.gh]\norgs.acme = 1\n");
    let out = d.path().join("out");
    let args = [
        "import-sourcebot",
        "--input",
        &input.display().to_string(),
        "--out",
        &out.display().to_string(),
        "--answers",
        &a.display().to_string(),
        "--secrets-dir",
        &secrets.display().to_string(),
    ]
    .map(|s| s.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = run_bin(&refs, &[("SB_TRIPWIRE", "SBCANARY-env-value")]);
    assert_eq!(
        r.code, 2,
        "the local repo is refused: {}{}",
        r.stdout, r.stderr
    );
    for (p, body) in files(&out) {
        assert!(
            !String::from_utf8_lossy(&body).contains("SBCANARY"),
            "{}",
            p.display()
        );
    }
    assert!(!r.stdout.contains("SBCANARY") && !r.stderr.contains("SBCANARY"));
    let report = std::fs::read_to_string(out.join("import-report.md")).unwrap();
    assert!(report.contains("environment variable SB_TRIPWIRE"));
    // The secret FIFOs are still FIFOs (nothing replaced them).
    use std::os::unix::fs::FileTypeExt;
    for f in ["gh.sync", "tokens.json"] {
        assert!(
            std::fs::symlink_metadata(secrets.join(f))
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
    // A FIFO given as the input or the answers file is refused unopened.
    let out2 = d.path().join("out2");
    let r = import(&schema, &out2, None, &[]);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("not a regular file"), "{}", r.stderr);
    let r = import(&input, &out2, Some(&local), &[]);
    assert_eq!(r.code, 1);
    assert!(!out2.exists());
}

// ---- 15. output directory ---------------------------------------------------

#[test]
fn output_directory_refusals_and_modes() {
    let input = fixture_path("git.jsonc");
    let d = tmp();
    // Not empty.
    let full = d.path().join("full");
    write(&full.join("keep.txt"), "keep");
    let r = import(&input, &full, None, &[]);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("is not empty"), "{}", r.stderr);
    assert_eq!(files(&full).len(), 1);
    // A symbolic link to an empty directory.
    let target = d.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let r = import(&input, &link, None, &[]);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("symbolic link"), "{}", r.stderr);
    assert!(is_empty_dir(&target));
    // A planted symlink inside --out.
    let planted = d.path().join("planted");
    std::fs::create_dir(&planted).unwrap();
    let victim = d.path().join("victim");
    write(&victim, "victim");
    std::os::unix::fs::symlink(&victim, planted.join("lanternfish.toml")).unwrap();
    let r = import(&input, &planted, None, &[]);
    assert_eq!(r.code, 1);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
    // A file, and a missing parent.
    let r = import(&input, &victim, None, &[]);
    assert_eq!(r.code, 1);
    let r = import(&input, &d.path().join("no/such/parent"), None, &[]);
    assert_eq!(r.code, 1);

    // An empty --out under a read-only parent: the staging directory
    // cannot be created beside it, and the error says why.
    let ro = d.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    std::fs::create_dir(ro.join("out")).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = import(&input, &ro.join("out"), None, &[]);
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stderr
            .contains("the import stages its output beside --out, so its parent directory"),
        "{}",
        r.stderr
    );
    assert!(is_empty_dir(&ro.join("out")));
    assert_eq!(std::fs::read_dir(&ro).unwrap().count(), 1);

    // Success: modes, and no .selfcheck left; an existing empty directory
    // is accepted and tightened.
    let ok = d.path().join("ok");
    std::fs::create_dir(&ok).unwrap();
    std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = import(&input, &ok, None, &[]);
    assert!(written(&r), "{}", r.stderr);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&ok), 0o700);
    assert_eq!(mode(&ok.join("policy")), 0o700);
    assert_eq!(mode(&ok.join("secrets")), 0o700);
    assert!(is_empty_dir(&ok.join("secrets")));
    assert!(!ok.join(emit::SELFCHECK).exists());
    for (p, _) in files(&ok) {
        assert_eq!(mode(&p), 0o600, "{}", p.display());
    }

    // A self-check failure (a plan the daemon's validation refuses) leaves
    // --out missing and no staging directory behind (round 7: the output
    // is staged beside --out and moved into place last).
    let plan = sbimport::plan(
        &std::fs::read(&input).unwrap(),
        &Answers::default(),
        &Opts::new(d.path().join("sc/secrets")),
    )
    .unwrap();
    let info = emit::InputInfo::new(&input, b"");
    let paths = emit::OutPaths::new(&d.path().join("sc"), None, None).unwrap();
    let mut dup = plan.clone();
    dup.hosts.push(dup.hosts[0].clone());
    let e = emit::write_out(&dup, &paths, &info).unwrap_err();
    assert!(
        format!("{e:#}").contains("does not pass check-config"),
        "{e:#}"
    );
    let staged = || {
        std::fs::read_dir(d.path()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".lf-import-")
        })
    };
    assert!(!paths.out.exists() && !staged());
    // A plan the round-trip guard refuses (a posture the writer does not
    // render) fails before anything is written.
    let mut open = plan.clone();
    let mut c: lanternfish_daemon::config::HostConfig = (*open.hosts[0].config).clone();
    c.repos[0].visibility = RepoVisibilityConfig::Public;
    open.hosts[0].config = out::check_host(c).unwrap();
    let e = emit::write_out(&open, &paths, &info).unwrap_err();
    assert!(format!("{e:#}").contains("self-check"), "{e:#}");
    assert!(!paths.out.exists() && !staged());
    // The same plan, unaltered, writes.
    emit::write_out(&plan, &paths, &info).unwrap();
    assert!(paths.out.join("lanternfish.toml").is_file());
}

// ---- 17. exit codes -----------------------------------------------------------

#[test]
fn exit_codes() {
    let d = tmp();
    // 0 is reserved (round 7, review 6): the source's trigram cap (default
    // 20,000) applies to every import and lanternfish has none, so the
    // cleanest input, one plain-git repository on its default branch with
    // the file cap carried as max_content_bytes (D42), still exits 2 with
    // that difference, as "indexes more than the source".
    let ok = d.path().join("ok.json");
    write(
        &ok,
        r#"{"settings": {"maxFileSize": 1048576}, "connections": {
          "git-a": {"type": "git", "url": "https://git.example.test/team/alpha.git"}}}"#,
    );
    let r = import(&ok, &d.path().join("a"), None, &[]);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("git-a: translated with differences"));
    assert!(
        r.stdout.lines().any(|l| l
            .contains("`/settings/maxTrigramCount` [Indexes more than the source]")
            && l.contains("-max_trigram_count 20000 (its default)")),
        "{}",
        r.stdout
    );
    // The reviewer's input: both caps small. The file cap is carried as
    // max_content_bytes (D42) and named first; the trigram cap indexes
    // more than the source.
    let rev = d.path().join("rev.json");
    write(
        &rev,
        r#"{"settings": {"maxFileSize": 1000, "maxTrigramCount": 5}, "connections": {
          "g": {"type": "git", "url": "https://git.example.test/a/b.git"}}}"#,
    );
    let r = import(&rev, &d.path().join("rev"), None, &[]);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    let lines: Vec<&str> = r.stdout.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with("differences from the source ("))
        .unwrap();
    assert!(
        lines[at + 1].starts_with("  1. `/settings/maxFileSize` [Residual")
            && lines[at + 1].contains("max_content_bytes = 1000,"),
        "{}",
        lines[at + 1]
    );
    assert!(
        lines[at + 2]
            .starts_with("  2. `/settings/maxTrigramCount` [Indexes more than the source]")
            && lines[at + 2].contains("-max_trigram_count 5 ("),
        "{}",
        lines[at + 2]
    );
    // 2, never "complete", for each gap class alone: a definite false
    // negative (a file cap over the 16 MiB ceiling), a dropped revision
    // pattern, a residual (tag patterns: the 64-revision cut), a possible
    // false negative (an exclusion that may match more).
    for (what, body) in [
        (
            "file cap",
            r#"{"settings": {"maxFileSize": 20000000}, "connections": {"g": {"type": "git",
              "url": "https://git.example.test/a/b.git"}}}"#,
        ),
        (
            "dropped revision",
            r#"{"settings": {"maxFileSize": 1048576}, "connections": {"g": {"type": "git",
              "url": "https://git.example.test/a/b.git", "revisions": {"branches": ["{1..3}"]}}}}"#,
        ),
        (
            "residual",
            r#"{"settings": {"maxFileSize": 1048576}, "connections": {"g": {"type": "git",
              "url": "https://git.example.test/a/b.git", "revisions": {"tags": ["v*"]}}}}"#,
        ),
    ] {
        let input = d.path().join(format!("{}.json", what.replace(' ', "-")));
        write(&input, body);
        let r = import(&input, &d.path().join(what.replace(' ', "-")), None, &[]);
        assert_eq!(r.code, 2, "{what}: {}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("g: translated"), "{what}: {}", r.stdout);
        let last = r.stdout.lines().last().unwrap();
        assert!(
            last.starts_with("exit 2: the import finished with ")
                && last.contains("the config is written and usable")
                && !last.contains("complete"),
            "{what}: {last}"
        );
    }
    // The common case (round 6 wording): the source's default
    // caps alone. Exit 2 reads as success with differences: the config
    // is written and passes check-config, and the closing lines number the
    // differences with the file-size cap first: the source's default 2 MiB
    // is lanternfish's default too (D42), so nothing is written for it.
    let input = d.path().join("default.json");
    write(
        &input,
        r#"{"connections": {"g": {"type": "git", "url": "https://git.example.test/a/b.git"}}}"#,
    );
    let out = d.path().join("default");
    let r = import(&input, &out, None, &[]);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    let lines: Vec<&str> = r.stdout.lines().collect();
    let n = lines.len();
    assert_eq!(
        lines[n - 4],
        "differences from the source (2):",
        "{}",
        r.stdout
    );
    let cap = lines[n - 3];
    for needle in [
        "  1. `/settings/maxFileSize` [Residual",
        "max_content_bytes = 2097152 (its default)",
        "lanternfish's default too, so no setting is written",
    ] {
        assert!(cap.contains(needle), "{needle}: {cap}");
    }
    assert!(
        lines[n - 2].starts_with("  2. `/settings/maxTrigramCount` [Indexes more than the source]")
    );
    assert_eq!(
        lines[n - 1],
        "exit 2: the import finished with 2 differences from the source; the config is written \
         and usable: it passes check-config once the secret files the report names are in \
         place; import-report.md lists every difference"
    );
    assert!(!r.stdout.contains("agree") && !r.stdout.contains("identical"));
    let cfg = std::fs::read_to_string(out.join("lanternfish.toml")).unwrap();
    assert!(!cfg.contains("[index]"), "{cfg}");
    // The sentence as printed: check-config fails before the secret files
    // are in place and passes once they are (below).
    let pre = check_config(&out.join("lanternfish.toml"));
    assert_ne!(pre.code, 0, "{}", pre.stdout);
    // Every connection refused, nothing held: exit 1, nothing written, the
    // reasons on stderr (round 7, review 6 addendum item 2).
    let none = d.path().join("none.json");
    write(
        &none,
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"], "exclude": {"private": true}}}}"#,
    );
    let gone = d.path().join("none");
    let r = import(&none, &gone, None, &[]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(!gone.exists());
    assert!(
        r.stderr
            .contains("the config would index nothing; nothing was written")
            && r.stderr.contains("[Refused]"),
        "{}",
        r.stderr
    );
    assert!(std::fs::read_dir(d.path()).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".lf-import-")
    }));
    let (_, cfg) = load(&out);
    place_secrets(&cfg);
    let c = check_config(&out.join("lanternfish.toml"));
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);
    // A script tells 1 from 2 by the code: a schema-invalid file is 1 and
    // writes nothing.
    let bad = d.path().join("bad.json");
    write(&bad, r#"{"connections": {"g": {"type": "git"}}}"#);
    let r = import(&bad, &d.path().join("bad"), None, &[]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(!d.path().join("bad/lanternfish.toml").exists());
    // 2: a refused connection; the rest passes check-config.
    let input = d.path().join("mixed.jsonc");
    write(
        &input,
        r#"{"connections": {
          "glcom": {"type": "gitlab", "groups": ["g"]},
          "git": {"type": "git", "url": "https://git.example.test/a/b.git"}}}"#,
    );
    let out = d.path().join("b");
    let r = import(&input, &out, None, &[]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    assert!(r.stdout.contains("glcom: refused"), "{}", r.stdout);
    assert!(r.stdout.lines().last().unwrap().starts_with("exit 2"));
    let (_, cfg) = load(&out);
    assert_eq!(cfg.hosts.len(), 1);
    place_secrets(&cfg);
    let c = check_config(&out.join("lanternfish.toml"));
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);
    // 2: held.
    let r = import(
        &fixture_path("gerrit.jsonc"),
        &d.path().join("c"),
        None,
        &[],
    );
    assert_eq!(r.code, 2);
    assert!(r.stdout.contains("review: held"));
    assert!(d.path().join("c/answers.template.toml").is_file());

    // 1: nothing written.
    let mut big = b"{\"settings\": {}, \"contexts\": {}}".to_vec();
    big.resize(sbimport::read::MAX_INPUT + 1, b' ');
    let cases: Vec<(&str, Vec<u8>, Option<&str>)> = vec![
        ("oversize", big, None),
        ("v2", br#"{"repos": []}"#.to_vec(), None),
        ("syntax", br#"{"connections": {"#.to_vec(), None),
        (
            "duplicate",
            br#"{"connections": {}, "connections": {}}"#.to_vec(),
            None,
        ),
        (
            "answers",
            br#"{"connections": {}}"#.to_vec(),
            Some("[github.gh]\ntoken = \"x\"\n"),
        ),
        (
            "answers-syntax",
            br#"{"connections": {}}"#.to_vec(),
            Some("[github.gh\n"),
        ),
    ];
    for (what, body, answers) in cases {
        let i = d.path().join(format!("{what}.jsonc"));
        std::fs::write(&i, body).unwrap();
        let a = answers.map(|t| {
            let p = d.path().join(format!("{what}.toml"));
            write(&p, t);
            p
        });
        let o = d.path().join(format!("out-{what}"));
        let r = import(&i, &o, a.as_deref(), &[]);
        assert_eq!(r.code, 1, "{what}: {}{}", r.stdout, r.stderr);
        assert!(r.stdout.is_empty(), "{what}");
        assert!(r.stderr.starts_with("Error: "), "{what}: {}", r.stderr);
        assert!(!o.exists(), "{what}: nothing is created");
    }
    // Missing input, and an unusable --out.
    let r = import(
        &d.path().join("missing.jsonc"),
        &d.path().join("m"),
        None,
        &[],
    );
    assert_eq!(r.code, 1);
    let r = import(&fixture_path("git.jsonc"), d.path(), None, &[]);
    assert_eq!(r.code, 1, "a non-empty --out");
    // Relative --secrets-dir and --data-dir are made absolute.
    let r = import(
        &fixture_path("git.jsonc"),
        &d.path().join("rel"),
        None,
        &["--data-dir", "/srv/lf/../lanternfish"],
    );
    assert!(written(&r), "{}", r.stderr);
    let (_, c) = load(&d.path().join("rel"));
    assert_eq!(c.data_dir, PathBuf::from("/srv/lanternfish"));
}

// ---- 18. report shape ---------------------------------------------------------

/// The report's sections: (`## ` heading line, class heading, item line).
fn report_lines(report: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let (mut sec, mut head) = (String::new(), String::new());
    for l in report.lines() {
        if l.starts_with("## ") {
            sec = l.to_string();
            head.clear();
        } else if !l.starts_with(' ') && l.ends_with(':') {
            head = l.to_string();
        } else if l.starts_with("  - ") {
            out.push((sec.clone(), head.clone(), l.to_string()));
        }
    }
    out
}

fn expected_line(i: &Item) -> String {
    if i.pointer.is_empty() {
        format!("  - {}", i.text)
    } else {
        format!("  - `{}`: {}", i.pointer, i.text)
    }
}

/// Every `Item` of the plan is in the report, in its connection's section
/// (or a file-wide one), under its class heading (§11.4).
fn assert_report_covers(plan: &Plan, report: &str) {
    let lines = report_lines(report);
    for i in &plan.items {
        let want = expected_line(i);
        let ok = lines.iter().any(|(sec, head, l)| {
            let sec_ok = match &i.conn {
                Some(c) => sec.starts_with(&format!("## `{c}` ")),
                None => !sec.starts_with("## `"),
            };
            sec_ok && head == report::heading(i.class) && *l == want
        });
        assert!(ok, "item not under its heading: {i:?}\n{report}");
    }
}

/// The plan the binary made, rebuilt in-process from the same files.
fn replan(input: &Path, answers_text: &str, out: &Path) -> Plan {
    let a = answers::parse(answers_text.as_bytes(), &out.join("secrets")).unwrap();
    sbimport::plan(
        &std::fs::read(input).unwrap(),
        &a,
        &Opts::new(out.join("secrets")),
    )
    .unwrap()
}

fn report_of(out: &Path) -> String {
    std::fs::read_to_string(out.join("import-report.md")).unwrap()
}

/// Review finding: a credential pasted where an environment variable or
/// secret *name* belongs is never echoed (report, config, output) and is
/// reported as an inline credential by location.
#[test]
fn pasted_tokens_in_reference_fields_are_never_echoed() {
    let d = tmp();
    let input = d.path().join("in.jsonc");
    let canaries = [
        "ghp_SBCANARY0123456789abcdefghijklmnop",
        "github_pat_SBCANARY0123456789_abcdefghijklmnopqrstuv",
        "SBCANARY0123456789ABCDEFGH",
    ];
    write(
        &input,
        &format!(
            r#"{{"connections": {{
              "a": {{"type": "github", "token": {{"env": "{}"}}, "repos": ["acme/x"]}},
              "b": {{"type": "gitlab", "url": "https://gl.example.test", "token": {{"env": "{}"}}, "projects": ["g/p"]}},
              "c": {{"type": "gitea", "url": "https://tea.example.test", "token": {{"googleCloudSecret": "projects/p/secrets/{}"}}, "orgs": ["o"]}},
              "d": {{"type": "gitea", "url": "https://tea2.example.test", "token": {{"env": "GITEA_TOKEN"}}, "orgs": ["o"]}}
            }},
            "apps": [{{"type": "github", "id": "1", "privateKey": {{"env": "{}"}}}}]}}"#,
            canaries[0], canaries[1], canaries[2], canaries[2]
        ),
    );
    let answers = "[github.a]\norgs.acme = 1\n\n[gitea.d]\naccept_wider_listing = true\n\n\
                   [gitea.c]\naccept_wider_listing = true\n";
    let a = d.path().join("answers.toml");
    write(&a, answers);
    let out = d.path().join("out");
    let r = import(&input, &out, Some(&a), &[]);
    for text in [&r.stdout, &r.stderr] {
        assert!(!text.contains("SBCANARY"), "{text}");
    }
    for (path, bytes) in files(&out) {
        assert!(
            !String::from_utf8_lossy(&bytes).contains("SBCANARY"),
            "a pasted token reached {}",
            path.display()
        );
    }
    let report = report_of(&out);
    assert!(
        report.contains("environment variable GITEA_TOKEN"),
        "{report}"
    );
    let plan = replan(&input, answers, &out);
    for ptr in [
        "/connections/a/token",
        "/connections/b/token",
        "/connections/c/token",
        "/apps/0/privateKey",
    ] {
        assert!(
            plan.of(Class::Secret)
                .any(|i| i.pointer == ptr && i.text.contains("rotate")),
            "no inline-credential item at {ptr}: {:#?}",
            plan.of(Class::Secret).collect::<Vec<_>>()
        );
        assert!(
            report.contains(&format!("`{ptr}`")),
            "{ptr} not in the report"
        );
    }
}

/// Review finding (LOW): a credential in a Bitbucket `url`, a GitLab
/// `webUrl`, or an `http://` / generic-git URL is an inline secret by
/// location, and its credential part is never echoed.
#[test]
fn credential_urls_are_inline_secrets_by_location() {
    let d = tmp();
    let input = d.path().join("in.jsonc");
    write(
        &input,
        r#"{"connections": {
          "bb": {"type": "bitbucket", "deploymentType": "cloud", "url": "https://x-token-auth:SBCANARYbb0123@api.bitbucket.org/2.0", "workspaces": ["ws"]},
          "bbq": {"type": "bitbucket", "deploymentType": "cloud", "url": "https://api.bitbucket.org/2.0?access_token=SBCANARYbbq", "workspaces": ["ws"]},
          "gl": {"type": "gitlab", "url": "https://gl.example.test", "webUrl": "https://oauth2:SBCANARYgl@gl.example.test", "projects": ["g/p"]},
          "glq": {"type": "gitlab", "url": "https://gl2.example.test", "webUrl": "https://gl2.example.test/?private_token=SBCANARYglq", "projects": ["g/p"]},
          "gh": {"type": "github", "url": "http://u:SBCANARYhttp@ghe.example.test", "repos": ["acme/x"]},
          "gitc": {"type": "git", "url": "http://SBCANARYgit@git.example.test/a/b"}
        }}"#,
    );
    let out = d.path().join("out");
    let r = import(&input, &out, None, &[]);
    for text in [&r.stdout, &r.stderr] {
        assert!(!text.contains("SBCANARY"), "{text}");
    }
    for (path, bytes) in files(&out) {
        assert!(
            !String::from_utf8_lossy(&bytes).contains("SBCANARY"),
            "a URL credential reached {}",
            path.display()
        );
    }
    let report = report_of(&out);
    let plan = replan(&input, "", &out);
    for (label, key) in [
        ("bb", "url"),
        ("bbq", "url"),
        ("gl", "webUrl"),
        ("glq", "webUrl"),
        ("gh", "url"),
        ("gitc", "url"),
    ] {
        let ptr = format!("/connections/{label}/{key}");
        assert!(
            plan.of(Class::Secret)
                .any(|i| i.pointer == ptr && i.text.contains("rotate")),
            "no inline-credential item at {ptr}: {:#?}",
            plan.of(Class::Secret).collect::<Vec<_>>()
        );
        assert!(
            report.contains(&format!("`{ptr}`")),
            "{ptr} not in the report"
        );
    }
    let status = |l: &str| plan.conns.iter().find(|c| c.label == l).unwrap().status;
    for l in ["bb", "bbq", "gh", "gitc"] {
        assert_eq!(status(l), ConnStatus::Refused, "{l}");
    }
    // webUrl is never written anywhere: the connection still translates.
    for l in ["gl", "glq"] {
        assert_ne!(status(l), ConnStatus::Refused, "{l}");
    }
}

#[test]
fn report_names_every_dropped_item_and_overlap() {
    // §14 item 7, report half: every narrowing case is a false-negative
    // line of the report; and two connections to one instance are named.
    let d = tmp();
    let input = d.path().join("in.jsonc");
    write(
        &input,
        r#"{"connections": {
          "gh": {"type": "github", "orgs": ["acme"], "users": ["bob"], "repos": ["alice/dots", "acme/x"]},
          "bb": {"type": "bitbucket", "deploymentType": "cloud", "workspaces": ["ws"], "projects": ["PROJ"]},
          "bb2": {"type": "bitbucket", "deploymentType": "cloud", "projects": ["PROJ"]},
          "glcom": {"type": "gitlab", "groups": ["g"]},
          "teacom": {"type": "gitea", "orgs": ["o"]},
          "bbdc": {"type": "bitbucket", "deploymentType": "server", "url": "https://bb.example.test", "projects": ["P"]},
          "githttp": {"type": "git", "url": "http://git.example.test/a/b"},
          "gitfile": {"type": "git", "url": "file:///srv/repos/*"},
          "gitstar": {"type": "git", "url": "https://git.example.test/a/*"},
          "ghe": {"type": "github", "url": "https://acme.ghe.com", "orgs": ["o"]},
          "ado": {"type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud", "orgs": ["good", "bad.org", "bad_org"]},
          "tea": {"type": "gitea", "url": "https://gitea.example.test", "orgs": ["ok", "o*"]},
          "g": {"type": "gerrit", "url": "https://r.example.test", "projects": ["a?c", "v2.**", "ok/*"]},
          "gl-a": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["g/a"]},
          "gl-b": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["g/b"]}
        }}"#,
    );
    let answers = "[github.gh]\naccept_wider_listing = true\norgs.acme = 1\nuser_owners = [\"Alice\"]\n\n\
                   [bitbucket.bb]\naccept_wider_listing = true\n\n\
                   [azuredevops.ado]\naccept_wider_listing = true\n\n\
                   [gitea.tea]\naccept_wider_listing = true\n\n\
                   [gerrit.g]\naccept_wider_listing = true\nusername = \"lf\"\n";
    let a = d.path().join("answers.toml");
    write(&a, answers);
    let out = d.path().join("out");
    let r = import(&input, &out, Some(&a), &[]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    let report = report_of(&out);
    let plan = replan(&input, answers, &out);
    assert_report_covers(&plan, &report);
    let lines = report_lines(&report);
    let fneg = report::heading(Class::FalseNegative);
    for (conn, ptr) in [
        ("gh", "/connections/gh/users/0"),
        ("gh", "/connections/gh/repos/0"),
        ("bb", "/connections/bb/projects/0"),
        ("bb2", "/connections/bb2/projects/0"),
        ("glcom", "/connections/glcom/groups/0"),
        ("teacom", "/connections/teacom/orgs/0"),
        ("bbdc", "/connections/bbdc/projects/0"),
        ("githttp", "/connections/githttp/url"),
        ("gitfile", "/connections/gitfile/url"),
        ("gitstar", "/connections/gitstar/url"),
        ("ghe", "/connections/ghe/orgs/0"),
        ("ado", "/connections/ado/orgs/1"),
        ("ado", "/connections/ado/orgs/2"),
        ("tea", "/connections/tea/orgs/1"),
        ("g", "/connections/g/projects/0"),
        ("g", "/connections/g/projects/1"),
    ] {
        assert!(
            lines
                .iter()
                .any(|(s, h, l)| s.starts_with(&format!("## `{conn}` "))
                    && h == fneg
                    && l.contains(&format!("`{ptr}`"))),
            "{ptr} is not a false negative in the report"
        );
    }
    assert!(
        plan.items.iter().any(|i| i.conn.as_deref() == Some("gl-b")
            && i.class == Class::Differs
            && i.text.contains("same instance as connection gl-a")),
        "{:#?}",
        plan.items
    );
    assert!(report.contains("same instance as connection gl-a"));
}

#[test]
fn report_lists_every_item_under_its_class() {
    let d = tmp();
    let input = d.path().join("in.jsonc");
    let body = r#"{
      // every class
      "settings": {"maxFileSize": 4000000, "reindexIntervalMs": 1000},
      "contexts": {"web": {"include": ["x"]}},
      "connections": {
        "ok": {"type": "git", "url": "https://git.example.test/a/b.git", "revisions": {"branches": ["release/*"]}},
        "held": {"type": "gerrit", "url": "https://review.example.test", "projects": ["tools"]},
        "refused": {"type": "gitlab", "groups": ["g1", "g2"], "projects": ["g1/p"], "users": ["u"]},
        "inline": {"type": "github", "token": {"env": "GH_TOKEN"}, "repos": ["acme/x"],
          "exclude": {"repos": ["acme/x?"]}}
      }
    }"#;
    write(&input, body);
    let a = d.path().join("answers.toml");
    write(&a, "[github.inline]\norgs.acme = 1\n");
    let out = d.path().join("out");
    let r = import(&input, &out, Some(&a), &[]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    let report = std::fs::read_to_string(out.join("import-report.md")).unwrap();

    // The same plan in-process (same answers, same secrets directory).
    let answers = answers::parse(&std::fs::read(&a).unwrap(), &out.join("secrets")).unwrap();
    let plan: Plan =
        sbimport::plan(body.as_bytes(), &answers, &Opts::new(out.join("secrets"))).unwrap();
    let classes: BTreeSet<Class> = plan.items.iter().map(|i| i.class).collect();
    assert_eq!(
        classes.len(),
        10,
        "the fixture yields every class: {classes:?}"
    );
    // Definite and possible losses are separate headings.
    assert!(
        report.contains("(definite false negatives; exit 2"),
        "{report}"
    );
    assert!(
        report.contains("(possible false negatives; exit 2"),
        "{report}"
    );
    assert_report_covers(&plan, &report);
    let lines = report_lines(&report);
    // A refused connection names every selection item.
    for ptr in [
        "/connections/refused/groups/0",
        "/connections/refused/groups/1",
        "/connections/refused/projects/0",
        "/connections/refused/users/0",
    ] {
        assert!(
            lines.iter().any(|(s, h, l)| s.starts_with("## `refused`")
                && h == report::heading(Class::FalseNegative)
                && l.contains(ptr)),
            "{ptr}"
        );
    }
    // The global false-negative classes, the counts and the sections.
    for needle in [
        "refs/heads/dependabot/**",
        "disabled repositories (GitHub, GitLab, Azure DevOps)",
        "(residuals; exit 2)",
        "max_content_bytes = 4000000,",
        "## Credentials",
        "## Permission sync and sign-in",
        "## Next steps",
        "| Refused | ",
        "Outcome: exit 2",
        "[gerrit.held]",
    ] {
        assert!(report.contains(needle), "{needle}");
    }
    // Connections in name order.
    let order: Vec<&str> = report.lines().filter(|l| l.starts_with("## `")).collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
}

/// D42: the source's file-size cap and ALWAYS_INDEX_FILE_PATTERNS are
/// written as `[index]` content rules the daemon reads back; what does not
/// fit (a pattern the glob syntax cannot express) is named, not dropped.
#[test]
fn content_rules_are_carried_into_the_config() {
    let d = tmp();
    let input = d.path().join("in.json");
    write(
        &input,
        r#"{"settings": {"maxFileSize": 4000000},
          "environmentOverrides": {"ALWAYS_INDEX_FILE_PATTERNS":
            {"type": "string", "value": "*.sql,docs/*.md,[ab].txt,ghp_SBCANARY0123456789abcdefghijklmnop"}},
          "connections": {"g": {"type": "git", "url": "https://git.example.test/a/b.git"}}}"#,
    );
    let out = d.path().join("out");
    let r = import(&input, &out, None, &[]);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    let text = std::fs::read_to_string(out.join("lanternfish.toml")).unwrap();
    let c = Config::parse(&text).unwrap();
    let i = c.index.as_ref().expect("[index] written");
    assert_eq!(i.max_content_bytes, Some(4_000_000));
    assert_eq!(
        i.always_index_content,
        ["*.sql", "**/*.sql", "docs/*.md", "**/docs/*.md"]
    );
    assert!(i.never_index_content.is_empty());
    let rules = c.content_rules().unwrap();
    assert_eq!(rules.max_file_size, 4_000_000);
    let report = std::fs::read_to_string(out.join("import-report.md")).unwrap();
    assert!(
        report.contains(r#"pattern "[ab].txt" not carried"#),
        "{report}"
    );
    assert!(
        report.contains("carried as [index] always_index_content"),
        "{report}"
    );
    // A credential-shaped pattern reaches no output.
    for (what, body) in [
        ("stdout", &r.stdout),
        ("stderr", &r.stderr),
        ("report", &report),
        ("config", &text),
    ] {
        assert!(!body.contains("SBCANARY"), "{what}: {body}");
    }
}

// ---- 10–11. canaries through the binary ---------------------------------------

#[test]
fn canaries_never_reach_outputs_or_terminal() {
    let esc = format!("{BS}u001b[31m");
    let d = tmp();
    let input = d.path().join("canary.jsonc");
    write(
        &input,
        &format!(
            r#"{{
  "environmentOverrides": {{ "DB_URL": {{ "type": "string", "value": "postgres://u:SBCANARY-pw@db" }} }},
  "connections": {{
    "userinfo": {{ "type": "gitea", "url": "https://user:SBCANARY-pw@gitea.example.test", "orgs": ["o"] }},
    "query": {{ "type": "git", "url": "https://git.example.test/a/b?private_token=SBCANARY-q" }},
    "badorg": {{ "type": "github", "orgs": ["acme"], "repos": ["acme/x"], "exclude": {{ "repos": ["SBCANARY{esc}[x"] }} }},
    "badglob": {{ "type": "gitlab", "url": "https://gl.example.test", "projects": ["g/p"], "exclude": {{ "projects": ["SBCANARY[x"] }} }},
    "ok": {{ "type": "gitlab", "url": "https://gl2.example.test", "projects": ["g/p"], "exclude": {{ "projects": ["g/tmp-*"] }} }}
  }}
}}"#
        ),
    );
    let a = d.path().join("answers.toml");
    write(
        &a,
        "[github.badorg]\naccept_wider_listing = true\norgs.acme = 1\n",
    );
    let out = d.path().join("out");
    let r = import(&input, &out, Some(&a), &[]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    let mut seen = 0;
    for (p, body) in files(&out) {
        let t = String::from_utf8_lossy(&body);
        assert!(!t.contains("SBCANARY"), "{}", p.display());
        assert!(!body.contains(&0x1b), "{}", p.display());
        seen += 1;
    }
    assert!(seen >= 3, "{seen} files");
    for t in [&r.stdout, &r.stderr] {
        assert!(!t.contains("SBCANARY") && !t.contains('\u{1b}'), "{t}");
    }
    let report = std::fs::read_to_string(out.join("import-report.md")).unwrap();
    assert!(report.contains("`/connections/userinfo/url`"));
    assert!(report.contains("`/connections/badorg/exclude/repos/0`"));

    // Errors: a syntax error right after a canary, a duplicate hostile
    // key, a canary in the answers file, and files the source's schema
    // rejects with a canary in the rejected value (an inline token, an
    // inline model key or client secret, a hostile name or key).
    for (what, body, answers) in [
        (
            "inline-token",
            r#"{"connections": {"inline": {"type": "github", "token": "SBCANARY-inline-token", "repos": ["acme/x"]}}}"#.to_string(),
            None,
        ),
        (
            "model-key",
            r#"{"models": [{"provider": "openai", "model": "m", "token": "SBCANARY-model-key"}]}"#.to_string(),
            None,
        ),
        (
            "idp-secret",
            r#"{"identityProviders": [{"provider": "github", "purpose": "sso", "clientId": {"env": "I"}, "clientSecret": "SBCANARY-idp"}]}"#.to_string(),
            None,
        ),
        (
            "bad-name",
            format!(r#"{{"connections": {{"b": {{"type": "github", "orgs": ["SBCANARY!org"], "repos": ["acme/{esc}SBCANARY"]}}}}}}"#),
            None,
        ),
        (
            "bad-key",
            format!(r#"{{"connections": {{"SBCANARY{esc}key": {{"type": "git", "url": "https://git.example.test/c/d"}}}}}}"#),
            None,
        ),
        (
            "syntax",
            "{\"connections\": {\"a\": {\"token\": \"SBCANARY-tok\" x }}}".to_string(),
            None,
        ),
        (
            "dup",
            format!("{{\"connections\": {{\"a{esc}SBCANARY\": 1, \"a{esc}SBCANARY\": 2}}}}"),
            None,
        ),
        (
            "answers",
            "{}".to_string(),
            Some("[github.gh]\nusername = \"SBCANARY-x\" junk\n"),
        ),
        (
            "answers-key",
            "{}".to_string(),
            Some("[github.gh]\n\"SBCANARY x\" = 1\n"),
        ),
    ] {
        let i = d.path().join(format!("{what}.jsonc"));
        write(&i, &body);
        let ap = answers.map(|t| {
            let p = d.path().join(format!("{what}.toml"));
            write(&p, t);
            p
        });
        let o = d.path().join(format!("o-{what}"));
        let r = import(&i, &o, ap.as_deref(), &[]);
        assert_eq!(r.code, 1, "{what}");
        assert!(
            !r.stderr.contains("SBCANARY") && !r.stderr.contains('\u{1b}'),
            "{what}: {}",
            r.stderr
        );
        if what == "syntax" {
            assert!(
                r.stderr.contains("syntax error at line 1 column"),
                "{}",
                r.stderr
            );
        }
    }
    // The answers error kind, in-process.
    let e = answers::parse(b"[github.gh]\ntoken = 1\n", Path::new("/s")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Answers);
}

// ---- 9 (template): the answers template completes an import ---------------

#[test]
fn answers_template_completes_a_held_import() {
    let d = tmp();
    let first = d.path().join("first");
    let r = import(&fixture_path("all-kinds.jsonc"), &first, None, &[]);
    assert_eq!(r.code, 2);
    let t = std::fs::read_to_string(first.join("answers.template.toml")).unwrap();
    // As written it is a valid answers file that answers nothing.
    let empty = answers::parse(t.as_bytes(), Path::new("/s")).unwrap();
    assert!(
        empty
            .get("github", "gh")
            .is_some_and(|c| !c.accept_wider_listing)
    );
    // Fill it in mechanically: uncomment the keys, replace placeholders.
    let mut id = 100;
    let filled: String = t
        .lines()
        .map(|l| {
            let key = l
                .strip_prefix("# ")
                .filter(|k| k.split_once(" = ").is_some_and(|(k, _)| !k.contains(' ')));
            match key {
                Some(k) if k.ends_with(" = 0") => {
                    id += 1;
                    format!("{} = {id}\n", k.trim_end_matches(" = 0"))
                }
                Some(k) if k.ends_with(" = \"\"") => {
                    format!("{} = \"lf-sync\"\n", k.trim_end_matches(" = \"\""))
                }
                Some(k) => format!("{k}\n"),
                None => format!("{l}\n"),
            }
        })
        .collect();
    let a = d.path().join("answers.toml");
    write(&a, &filled);
    let second = d.path().join("second");
    let r = import(&fixture_path("all-kinds.jsonc"), &second, Some(&a), &[]);
    assert!(written(&r), "{}\n{filled}", r.stdout);
    assert!(!second.join("answers.template.toml").exists());
    let (_, cfg) = load(&second);
    place_secrets(&cfg);
    let c = check_config(&second.join("lanternfish.toml"));
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);
}

#[test]
fn names_that_look_like_secrets_can_be_answered() {
    // A connection or organisation name containing "token" or "secret" is
    // a name, not a secret: its template parses and can be completed.
    let d = tmp();
    let input = d.path().join("in.jsonc");
    write(
        &input,
        r#"{"connections": {"gh-token": {"type": "github", "orgs": ["secretlab"], "repos": ["tokenizer-inc/x"]}}}"#,
    );
    let first = d.path().join("first");
    let r = import(&input, &first, None, &[]);
    assert_eq!(r.code, 2, "{}", r.stderr);
    let t = std::fs::read_to_string(first.join("answers.template.toml")).unwrap();
    answers::parse(t.as_bytes(), Path::new("/s")).unwrap_or_else(|e| panic!("{e}\n{t}"));
    let a = d.path().join("answers.toml");
    write(
        &a,
        "[github.gh-token]\naccept_wider_listing = true\norgs.secretlab = 1\norgs.tokenizer-inc = 2\n",
    );
    let out = d.path().join("out");
    let r = import(&input, &out, Some(&a), &[]);
    assert!(written(&r), "{}{}", r.stdout, r.stderr);
    let (_, cfg) = load(&out);
    place_secrets(&cfg);
    let c = check_config(&out.join("lanternfish.toml"));
    assert_eq!((c.code, c.stdout.trim()), (0, "ok"), "{}", c.stderr);
    // A secret-named answer key is still refused.
    write(&a, "[github.gh-token]\napi-token = \"x\"\n");
    let r = import(&input, &d.path().join("o2"), Some(&a), &[]);
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("holds no secrets"), "{}", r.stderr);
}

// ---- 19. the command is documented ------------------------------------------

#[test]
fn guide_documents_the_import_command() {
    let guide = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/operator-guide.md"
    ))
    .unwrap();
    let sec = guide
        .split("### 2.6 ")
        .nth(1)
        .expect("operator guide §2.6")
        .split("\n## ")
        .next()
        .unwrap();
    assert!(sec.contains("lanternfish-daemon import-sourcebot --input"));
    assert!(
        sec.contains("```text"),
        "the answers example is fenced text"
    );
    let help = run_bin(&["--help"], &[]);
    assert!(help.stdout.contains("import-sourcebot"), "{}", help.stdout);
}

/// Written, nothing refused or held (exit 0, or 2 for losses and residuals
/// only, round 6): the summary never calls a gap "complete".
fn written(r: &Run) -> bool {
    let statuses_ok = !r
        .stdout
        .lines()
        .any(|l| l.ends_with(": refused") || l.ends_with(": held"));
    let last = r.stdout.lines().last().unwrap_or("");
    match r.code {
        0 => statuses_ok && last.starts_with("exit 0"),
        2 => statuses_ok && last.starts_with("exit 2") && !last.contains("complete ("),
        _ => false,
    }
}
