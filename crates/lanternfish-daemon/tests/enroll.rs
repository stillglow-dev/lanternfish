//! R124 slice 1 (`docs/design/team-eval.md` §5.1): enrolled principals'
//! config rules, authentication, revocation without restart, and the CLI.
//! The store's own rules are tested in `lanternfish-scm`
//! (`store::enroll_tests`).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::enroll::{AuthOutcome, EnrolledTokens, Refusal};
use lanternfish_daemon::enroll_cli::{self, AddArgs};
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::model::{HostId, PrincipalId, UnixMillis};
use lanternfish_scm::store::{EnrollKey, EnrolledDesire, HostRecord, IdpLinkOutcome, Store};
use lanternfish_server::principal::{AuthError, Authenticator, StaticTokens, token_hash_hex};

const DAY: i64 = 86_400_000;

fn private(p: &Path, body: &[u8]) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A world: a data_dir, a key outside it, a token file with `cfgtok` for
/// `alice`, a config with a Gitea host, and a store with the host.
struct World {
    _d: tempfile::TempDir,
    dir: PathBuf,
    cfg_text: String,
    cfg: Config,
    key: EnrollKey,
}

fn trial_date(days: i64) -> String {
    lanternfish_daemon::config::ms_date(UnixMillis::now().0 + days * DAY)
}

fn world() -> World {
    world_with(|t| t)
}

fn world_with(edit: impl FnOnce(String) -> String) -> World {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    let keyfile = dir.join("enroll.key");
    private(&keyfile, &[5u8; 32]);
    let tokens = dir.join("tokens.json");
    private(
        &tokens,
        format!(
            r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"alice"}}}}]}}"#,
            token_hash_hex("cfgtok")
        )
        .as_bytes(),
    );
    let cfg_text = edit(format!(
        r#"
data_dir = "{data}"
roles = ["serve"]
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{tokens}"
enrollment_key = "file:{key}"
trial_ends = "{trial}"
[[host]]
id = "gt"
kind = "gitea"
base_url = "https://127.0.0.1:18443"
[[host]]
id = "gt2"
kind = "gitea"
base_url = "https://127.0.0.1:18444"
"#,
        data = dir.join("data").display(),
        tokens = tokens.display(),
        key = keyfile.display(),
        trial = trial_date(30),
    ));
    let cfg = Config::parse(&cfg_text).unwrap();
    cfg.validate().unwrap();
    cfg.check_startup_files().unwrap();
    let mut st = Store::open(&cfg.store_path()).unwrap();
    for h in ["gt", "gt2"] {
        st.upsert_host(
            &HostRecord {
                id: HostId::new(h).unwrap(),
                base_url: format!("https://{h}.example.test"),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
    }
    World {
        _d: d,
        key: EnrollKey::from_bytes(&[5u8; 32]).unwrap(),
        dir,
        cfg_text,
        cfg,
    }
}

impl World {
    fn store(&self) -> Store {
        Store::open(&self.cfg.store_path()).unwrap()
    }

    fn file(&self) -> StaticTokens {
        lanternfish_daemon::config::load_static_tokens(&self.dir.join("tokens.json")).unwrap()
    }

    fn auth(&self) -> EnrolledTokens {
        EnrolledTokens::new(self.file(), self.key.clone(), self.cfg.store_path())
    }

    /// `principal add` through the CLI; the token printed.
    fn add(&self, name: &str, link: &str) -> String {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        enroll_cli::add(
            &self.cfg,
            &AddArgs {
                name: name.into(),
                links: vec![link.into()],
                no_host_check: true,
                ..Default::default()
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1, "stdout is the token line only: {out:?}");
        lines[0].to_string()
    }

    fn revoke(&self, name: &str) {
        enroll_cli::revoke(&self.cfg, name, &mut Vec::new()).unwrap();
    }
}

fn reason(a: &EnrolledTokens, tok: &str) -> Option<Refusal> {
    match a.authenticate_with_reason(tok) {
        Ok(_) => None,
        Err(AuthOutcome::Refused(r)) => Some(r),
        Err(AuthOutcome::Unavailable) => panic!("unavailable"),
    }
}

// ---- config ----------------------------------------------------------------

fn refused(text: &str, needle: &str) {
    let e = Config::parse(text)
        .and_then(|c| c.validate().map(|_| c))
        .expect_err("refused");
    let m = format!("{e:#}");
    assert!(m.contains(needle), "{needle:?} in {m:?}");
}

#[test]
fn oidc_prefix_overlapping_eval_is_refused() {
    let w = world();
    let oidc = |prefix: &str| {
        w.cfg_text
            .replace("mode = \"static\"", "mode = \"oidc\"")
            .replace(
                &format!(
                    "static_tokens = \"{}\"\n",
                    w.dir.join("tokens.json").display()
                ),
                "",
            )
            .replace(
                &format!(
                    "enrollment_key = \"file:{}\"\n",
                    w.dir.join("enroll.key").display()
                ),
                "",
            )
            .replace(&format!("trial_ends = \"{}\"\n", trial_date(30)), "")
            + &format!(
                "[auth.oidc]\nissuer = \"https://idp.example.test\"\naudience = \"lf\"\nprincipal_prefix = \"{prefix}\"\n"
            )
    };
    for p in ["e", "ev", "eval", "eval:", "eval:x"] {
        refused(&oidc(p), "overlaps the reserved enrolled prefix");
    }
    // Unrelated prefixes pass this rule (whatever else OIDC asks).
    for p in ["oidc:", "evil:", "x"] {
        if let Err(e) = Config::parse(&oidc(p)).and_then(|c| c.validate()) {
            assert!(
                !format!("{e:#}").contains("reserved enrolled prefix"),
                "{p}"
            );
        }
    }
}

#[test]
fn enrolled_ids_are_reserved_in_config_and_token_file() {
    let w = world();
    refused(
        &format!("{}\n[[principal]]\nid = \"eval:x\"\n", w.cfg_text),
        "reserved for enrolled principals",
    );
    let tokens = w.dir.join("tokens.json");
    private(
        &tokens,
        format!(
            r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"eval:jane"}}}}]}}"#,
            token_hash_hex("t")
        )
        .as_bytes(),
    );
    let e = w.cfg.check_startup_files().unwrap_err();
    assert!(format!("{e:#}").contains("entry 0"), "{e:#}");
}

#[test]
fn enrollment_refused_under_published_loopback_and_oidc() {
    let w = world();
    refused(
        &w.cfg_text.replace(
            "listen = \"127.0.0.1:0\"",
            "listen = \"127.0.0.1:0\"\ntransport = \"published_loopback\"\nallow_dev_tokens_on_network = true\npublished_loopback_note = \"x\"",
        ),
        "published_loopback",
    );
    refused(
        &(w.cfg_text
            .replace("mode = \"static\"", "mode = \"oidc\"")
            .replace(
                &format!(
                    "static_tokens = \"{}\"\n",
                    w.dir.join("tokens.json").display()
                ),
                "",
            )
            + "[auth.oidc]\nissuer = \"https://idp.example.test\"\naudience = \"lf\"\nprincipal_prefix = \"oidc:\"\n"),
        "enrollment_key",
    );
}

#[test]
fn enrollment_key_missing_or_inside_data_dir_refused() {
    let w = world();
    let key = w.dir.join("enroll.key");
    // Inside data_dir.
    std::fs::create_dir_all(w.dir.join("data")).unwrap();
    let inside = w.dir.join("data/enroll.key");
    private(&inside, &[1u8; 32]);
    refused(
        &w.cfg_text
            .replace(&key.display().to_string(), &inside.display().to_string()),
        "inside data_dir",
    );
    // env: is not a key file.
    refused(
        &w.cfg_text
            .replace(&format!("file:{}", key.display()), "env:LF_KEY"),
        "file:",
    );
    // Missing, too open, wrong length: refused at start.
    let start = |text: &str| {
        let c = Config::parse(text).unwrap();
        c.validate().unwrap();
        format!("{:#}", c.check_startup_files().unwrap_err())
    };
    let gone = w.dir.join("gone.key");
    assert!(
        start(
            &w.cfg_text
                .replace(&key.display().to_string(), &gone.display().to_string())
        )
        .contains("enrollment_key")
    );
    let open = w.dir.join("open.key");
    std::fs::write(&open, [1u8; 32]).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        start(
            &w.cfg_text
                .replace(&key.display().to_string(), &open.display().to_string())
        )
        .contains("enrollment_key")
    );
    let short = w.dir.join("short.key");
    private(&short, &[1u8; 31]);
    assert!(
        start(
            &w.cfg_text
                .replace(&key.display().to_string(), &short.display().to_string())
        )
        .contains("32 bytes")
    );
}

#[test]
fn trial_ends_caps_every_expiry_and_is_mandatory() {
    let w = world();
    // Mandatory with a key; refused without one; at most 90 days ahead.
    refused(
        &w.cfg_text
            .replace(&format!("trial_ends = \"{}\"\n", trial_date(30)), ""),
        "trial_ends",
    );
    refused(
        &w.cfg_text.replace(
            &format!("trial_ends = \"{}\"", trial_date(30)),
            &format!("trial_ends = \"{}\"", trial_date(120)),
        ),
        "more than 90 days",
    );
    refused(
        &w.cfg_text.replace(
            &format!(
                "enrollment_key = \"file:{}\"\n",
                w.dir.join("enroll.key").display()
            ),
            "",
        ),
        "without auth.enrollment_key",
    );
    // Every add and rotate expires at min(--until, trial_ends).
    let trial = w.cfg.trial_ends_ms().unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::add(
        &w.cfg,
        &AddArgs {
            name: "late".into(),
            links: vec!["gt=1".into()],
            until: Some(trial_date(80)),
            no_host_check: true,
            ..Default::default()
        },
        &mut out,
        &mut err,
    )
    .unwrap();
    enroll_cli::add(
        &w.cfg,
        &AddArgs {
            name: "early".into(),
            links: vec!["gt=2".into()],
            until: Some(trial_date(10)),
            no_host_check: true,
            ..Default::default()
        },
        &mut out,
        &mut err,
    )
    .unwrap();
    enroll_cli::rotate(
        &w.cfg,
        "early",
        Some(&trial_date(85)),
        &mut |_| false,
        &mut out,
        &mut err,
    )
    .unwrap();
    let rows: std::collections::BTreeMap<String, i64> = w
        .store()
        .enrolled()
        .unwrap()
        .into_iter()
        .map(|(r, _)| (r.principal_id, r.expires_at))
        .collect();
    assert_eq!(rows["eval:late"], trial);
    assert_eq!(rows["eval:early"], trial);
}

#[test]
fn add_link_validation_matches_config() {
    // One table, both paths, for every host kind. `extra` is what a
    // serve-only config of that kind needs besides `base_url`.
    let kinds: &[(&str, &str, &str, &[&str])] = &[
        (
            "gitea",
            "https://127.0.0.1:18443",
            "",
            &["7", "08", "+8", "0", "x", ""],
        ),
        ("forgejo", "https://127.0.0.1:18443", "", &["7", "08", "x"]),
        (
            "gerrit",
            "https://127.0.0.1:18443",
            "",
            &["1000001", "01", "x"],
        ),
        (
            "gitlab",
            "https://gitlab.example.test",
            "",
            &["17", "017", "jdoe"],
        ),
        (
            "github",
            "https://api.github.com",
            "[host.sync_identity]\ncred_kind = \"github_app\"\nsecret = \"file:{secret}\"\n\
             [host.github]\napp_id = \"Iv23liEXAMPLE\"\n[[host.github.org]]\nlogin = \"acme\"\nid = 100\n",
            &["583231", "0", "octocat"],
        ),
        (
            "bbc",
            "https://api.bitbucket.org",
            "[host.sync_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{secret}\"\n\
             [host.bbc]\nworkspaces = [\"acme\"]\ngit_base = \"https://bitbucket.org\"\n",
            &[
                "{0c0a0c0a-0b0b-4c4c-8d8d-0e0e0e0e0e0e}",
                "{0C0A0C0A-0B0B-4C4C-8D8D-0E0E0E0E0E0E}",
                "jdoe",
            ],
        ),
        (
            "ado_services",
            "https://dev.azure.com/contoso-eng",
            "sync_identity = { cred_kind = \"pat\", secret = \"file:{secret}\" }\n",
            &["0c0a0c0a-0b0b-4c4c-8d8d-0e0e0e0e0e0e", "x"],
        ),
        ("plain_git", "file:///srv/git", "", &["1"]),
    ];
    let w = world();
    let mut compared = 0;
    let secret = w.dir.join("tokens.json").display().to_string();
    for (kind, url, extra, ids) in kinds {
        let extra = extra.replace("{secret}", &secret);
        let base = w.cfg_text.replace(
            "kind = \"gitea\"\nbase_url = \"https://127.0.0.1:18443\"\n",
            &format!("kind = \"{kind}\"\nbase_url = \"{url}\"\n{extra}"),
        );
        let cfg = match Config::parse(&base).and_then(|c| c.validate().map(|_| c)) {
            Ok(c) => c,
            Err(e) => panic!("base config with a {kind} host does not validate: {e:#}"),
        };
        for id in *ids {
            let with = format!(
                "{base}\n[[principal]]\nid = \"p\"\nlinks = {{ gt = {{ id = \"{id}\" }} }}\n"
            );
            let config_ok = Config::parse(&with).and_then(|c| c.validate()).is_ok();
            let cli_ok = enroll_cli::parse_link(&cfg, "eval:p", &format!("gt={id}")).is_ok();
            assert_eq!(config_ok, cli_ok, "{kind} id {id:?}");
            compared += 1;
        }
    }
    assert!(compared > 20);
    // Unknown host, both paths.
    assert!(enroll_cli::parse_link(&w.cfg, "eval:p", "nope=7").is_err());
}

// ---- authentication --------------------------------------------------------

#[test]
fn revoke_applies_to_the_next_request() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    let a = w.auth();
    assert_eq!(a.authenticate(&tok).unwrap().id.as_str(), "eval:jane");
    assert_eq!(a.authenticate("cfgtok").unwrap().id.as_str(), "alice");
    w.revoke("jane");
    assert_eq!(a.authenticate(&tok), Err(AuthError::Unauthorized));
    assert_eq!(reason(&a, &tok), Some(Refusal::Revoked));
    // The file's principal is untouched.
    assert_eq!(a.authenticate("cfgtok").unwrap().id.as_str(), "alice");
}

#[test]
fn revoke_seen_by_long_lived_read_only_handle() {
    // The authenticator's handle stays open across many requests, as a
    // split serve role's does; a revoke by another process's connection
    // is seen at the next request.
    let w = world();
    let tok = w.add("jane", "gt=7");
    let a = w.auth();
    for _ in 0..50 {
        a.authenticate(&tok).unwrap();
    }
    // Another writer connection, held open across the revoke.
    let mut other = w.store();
    other
        .enroll_revoke("eval:jane", &w.key, UnixMillis::now())
        .unwrap();
    assert_eq!(a.authenticate(&tok), Err(AuthError::Unauthorized));
    drop(other);
    // A second authenticator (another serve replica) agrees.
    assert_eq!(w.auth().authenticate(&tok), Err(AuthError::Unauthorized));
}

#[test]
fn rotate_keeps_id_and_links_and_ends_the_old_token() {
    let w = world();
    let old = w.add("jane", "gt=7");
    let a = w.auth();
    a.authenticate(&old).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::rotate(&w.cfg, "jane", None, &mut |_| false, &mut out, &mut err).unwrap();
    let new = String::from_utf8(out).unwrap().trim().to_string();
    assert_ne!(new, old);
    assert!(new.starts_with("lfe_") && new.len() == 47, "{new}");
    assert_eq!(a.authenticate(&new).unwrap().id.as_str(), "eval:jane");
    assert_eq!(reason(&a, &old), Some(Refusal::Revoked));
    let rows = w.store().enrolled().unwrap();
    assert_eq!(rows[0].1, vec![("gt".to_string(), "7".to_string())]);
}

#[test]
fn rotate_after_restore_suspension_needs_confirmation_without_yes() {
    let w = world();
    let old = w.add("jane", "gt=7");
    let bak = w.dir.join("b.sqlite");
    lanternfish_scm::store::backup(&w.cfg.store_path(), &bak, UnixMillis::now()).unwrap();
    // A hand copy over the store: everyone suspended.
    let path = w.cfg.store_path();
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::copy(&bak, &path).unwrap();
    drop(w.store());
    assert_eq!(reason(&w.auth(), &old), Some(Refusal::Suspended));
    let mut list = Vec::new();
    enroll_cli::list(&w.cfg, false, &mut list, &mut Vec::new()).unwrap();
    assert!(
        String::from_utf8(list)
            .unwrap()
            .contains("suspended (restore of a backup from")
    );
    // Not confirmed: refused, nothing printed.
    let mut asked = Vec::new();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let e = enroll_cli::rotate(
        &w.cfg,
        "jane",
        None,
        &mut |q| {
            asked.push(q.to_string());
            false
        },
        &mut out,
        &mut err,
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("not confirmed"));
    assert!(out.is_empty());
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("cannot be known"));
    // Confirmed: a new token, and the old one never works again.
    let mut out = Vec::new();
    enroll_cli::rotate(&w.cfg, "jane", None, &mut |_| true, &mut out, &mut err).unwrap();
    let new = String::from_utf8(out).unwrap().trim().to_string();
    let a = w.auth();
    assert_eq!(a.authenticate(&new).unwrap().id.as_str(), "eval:jane");
    assert!(a.authenticate(&old).is_err());
}

/// POST `/v1/tools/search` with `tok` to the not-ready router over
/// `auth`, on a real listener: status, headers (sorted, no date) and body.
fn over_http(auth: Arc<dyn Authenticator>, tok: &str) -> (u16, Vec<String>, Vec<u8>) {
    use std::io::{Read, Write};
    let app = lanternfish_server::http::not_ready_router(
        lanternfish_server::toolset::Toolset::default(),
        auth,
        &lanternfish_server::http::HttpConfig::default(),
    );
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(
        c,
        "POST /v1/tools/search HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
    )
    .unwrap();
    let mut out = Vec::new();
    c.read_to_end(&mut out).unwrap();
    let end = out.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(out[..end].to_vec()).unwrap();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers: Vec<String> = lines
        .filter(|l| !l.to_ascii_lowercase().starts_with("date:"))
        .map(str::to_string)
        .collect();
    headers.sort();
    (status, headers, out[end + 4..].to_vec())
}

fn rotated(w: &World, name: &str) -> String {
    let mut out = Vec::new();
    enroll_cli::rotate(&w.cfg, name, None, &mut |_| true, &mut out, &mut Vec::new()).unwrap();
    String::from_utf8(out).unwrap().trim().to_string()
}

fn far_future() -> lanternfish_daemon::enroll::Clock {
    Arc::new(|| UnixMillis::now().0 + 400 * DAY)
}

#[test]
fn refusals_are_uniform_across_reasons() {
    let w = world();
    let revoked = w.add("r", "gt=1");
    let valid = w.add("v", "gt=2");
    let suspended = w.add("s", "gt=3");
    w.revoke("r");
    // Suspend everyone by a key rotation to the same key, then bring `v`
    // back: `s` stays suspended.
    w.store()
        .enroll_rotate_key(&w.key, UnixMillis::now())
        .unwrap();
    let valid_old = valid;
    let valid = rotated(&w, "v");
    // An ambiguous token: in the file and enrolled.
    let amb = w.add("amb", "gt=5");
    private(
        &w.dir.join("tokens.json"),
        format!(
            r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"alice"}}}},{{"blake3":"{}","principal":{{"id":"bob"}}}}]}}"#,
            token_hash_hex("cfgtok"),
            token_hash_hex(&amb)
        )
        .as_bytes(),
    );
    let reference = over_http(Arc::new(w.file()), "garbage");
    assert_eq!(reference.0, 401);
    let cases: Vec<(&str, String, EnrolledTokens, Option<Refusal>)> = vec![
        ("unknown", "nope".into(), w.auth(), Some(Refusal::Unknown)),
        ("garbage", "lfe_!!".into(), w.auth(), Some(Refusal::Unknown)),
        ("revoked", revoked, w.auth(), Some(Refusal::Revoked)),
        ("rotated away", valid_old, w.auth(), Some(Refusal::Revoked)),
        ("suspended", suspended, w.auth(), Some(Refusal::Suspended)),
        (
            "expired",
            valid.clone(),
            w.auth().with_clock(far_future()),
            Some(Refusal::Expired),
        ),
        ("ambiguous", amb, w.auth(), Some(Refusal::Ambiguous)),
        (
            "wrong key",
            valid.clone(),
            EnrolledTokens::new(
                w.file(),
                EnrollKey::from_bytes(&[6u8; 32]).unwrap(),
                w.cfg.store_path(),
            ),
            Some(Refusal::Unknown),
        ),
    ];
    for (what, tok, auth, why) in cases {
        assert_eq!(reason(&auth, &tok), why, "{what}");
        let got = over_http(Arc::new(auth), &tok);
        assert_eq!(got, reference, "{what}");
    }
    // The valid one passes.
    assert_eq!(w.auth().authenticate(&valid).unwrap().id.as_str(), "eval:v");
}

#[test]
fn auth_steps_are_identical_across_reasons() {
    let w = world();
    // The valid principal sorts first, so an exit at its match would skip
    // the rows after it.
    let valid = w.add("a", "gt=2");
    let revoked = w.add("r", "gt=1");
    w.add("z", "gt=3");
    w.revoke("r");
    let a = w.auth();
    let s = a.steps();
    // Warm the cache, so every case below is a no-change refresh.
    a.authenticate("warm").ok();
    let snap = || {
        (
            s.refreshes.load(Ordering::Relaxed),
            s.hashes.load(Ordering::Relaxed),
            s.compares.load(Ordering::Relaxed),
            s.flag_reads.load(Ordering::Relaxed),
        )
    };
    let mut deltas = Vec::new();
    for tok in [
        valid.as_str(),
        revoked.as_str(),
        "unknown",
        "cfgtok",
        "lfe_x",
        "x",
    ] {
        let before = snap();
        let _ = a.authenticate(tok);
        let after = snap();
        deltas.push((
            after.0 - before.0,
            after.1 - before.1,
            after.2 - before.2,
            after.3 - before.3,
        ));
    }
    assert!(deltas.windows(2).all(|d| d[0] == d[1]), "{deltas:?}");
    assert_eq!(deltas[0].0, 1, "one refresh per request");
    assert_eq!(deltas[0].1, 2, "two hashes per request");
    // Non-gating timing bench: printed, never asserted.
    let t = |tok: &str| {
        let t0 = std::time::Instant::now();
        for _ in 0..2000 {
            let _ = a.authenticate(tok);
        }
        t0.elapsed() / 2000
    };
    eprintln!(
        "auth time per request: valid {:?}, revoked {:?}, unknown {:?}",
        t(&valid),
        t(&revoked),
        t("unknown")
    );
}

#[test]
fn tampered_rows_are_not_loaded() {
    let w = world();
    let a_tok = w.add("a", "gt=1");
    let b_tok = w.add("b", "gt=2");
    let c_tok = w.add("c", "gt=3");
    let conn = rusqlite::Connection::open(w.cfg.store_path()).unwrap();
    // Edited expires_at and state on an active row: row_mac fails.
    conn.execute_batch(
        "UPDATE enrolled_principal SET expires_at = expires_at + 1 WHERE principal_id = 'eval:a';
         UPDATE enrolled_principal SET created_at = created_at - 1 WHERE principal_id = 'eval:b';",
    )
    .unwrap();
    // A row minted without the key: an unkeyed hash of a chosen token.
    let mint = *blake3::hash(b"minted").as_bytes();
    conn.execute(
        "INSERT INTO enrolled_principal (principal_id, display, kind, token_mac, created_at,
             expires_at, state, row_mac) VALUES ('eval:m', 'm', 'user', ?1, 1, 99999999999999, 'active', ?1)",
        rusqlite::params![mint.as_slice()],
    )
    .unwrap();
    // Revival: a revoked row set back to active.
    drop(conn);
    w.revoke("c");
    let conn = rusqlite::Connection::open(w.cfg.store_path()).unwrap();
    conn.execute(
        "UPDATE enrolled_principal SET state = 'active' WHERE principal_id = 'eval:c'",
        [],
    )
    .unwrap();
    let a = w.auth();
    for t in [&a_tok, &b_tok, &c_tok, &"minted".to_string()] {
        assert_eq!(a.authenticate(t), Err(AuthError::Unauthorized), "{t}");
    }
}

#[test]
fn key_id_mismatch_refuses_cli_and_enrolled_auth() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    // The daemon with another key: every enrolled token refused, the file's
    // still accepted.
    let other = EnrollKey::from_bytes(&[6u8; 32]).unwrap();
    let a = EnrolledTokens::new(w.file(), other.clone(), w.cfg.store_path());
    assert_eq!(a.key_matches_store(), Some(false));
    assert_eq!(a.authenticate(&tok), Err(AuthError::Unauthorized));
    assert_eq!(a.authenticate("cfgtok").unwrap().id.as_str(), "alice");
    // The right key, but the store pins another key id (a CLI that set a
    // different key): enrolled tokens are refused, never served on rows
    // the pinned key did not vouch for.
    let right = w.auth();
    assert!(right.authenticate(&tok).is_ok());
    let conn = rusqlite::Connection::open(w.cfg.store_path()).unwrap();
    conn.execute_batch(
        "UPDATE enroll_meta SET key_id = zeroblob(32), epoch = epoch + 1 WHERE id = 1;",
    )
    .unwrap();
    drop(conn);
    assert_eq!(right.key_matches_store(), Some(false));
    assert_eq!(right.authenticate(&tok), Err(AuthError::Unauthorized));
    assert_eq!(right.authenticate("cfgtok").unwrap().id.as_str(), "alice");
    let conn = rusqlite::Connection::open(w.cfg.store_path()).unwrap();
    conn.execute(
        "UPDATE enroll_meta SET key_id = ?1, epoch = epoch + 1 WHERE id = 1",
        [w.key.key_id().to_vec()],
    )
    .unwrap();
    drop(conn);
    // A CLI with another key refuses to write.
    private(&w.dir.join("enroll.key"), &[6u8; 32]);
    let e = enroll_cli::add(
        &w.cfg,
        &AddArgs {
            name: "bob".into(),
            links: vec!["gt=8".into()],
            no_host_check: true,
            ..Default::default()
        },
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("key id differs"), "{e:#}");
    assert!(enroll_cli::revoke(&w.cfg, "jane", &mut Vec::new()).is_err());
    // The right key still works.
    assert_eq!(
        w.auth().authenticate(&tok).unwrap().id.as_str(),
        "eval:jane"
    );
}

#[test]
fn key_rotation_suspends_and_rotate_brings_back() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    enroll_cli::rotate_enrollment_key(&w.cfg, &mut Vec::new()).unwrap();
    let new_key = EnrollKey::from_bytes(&std::fs::read(w.dir.join("enroll.key")).unwrap()).unwrap();
    let a = EnrolledTokens::new(w.file(), new_key, w.cfg.store_path());
    assert_eq!(reason(&a, &tok), Some(Refusal::Unknown));
    // The old key's daemon refuses too (the key id moved).
    assert_eq!(w.auth().authenticate(&tok), Err(AuthError::Unauthorized));
    let new_tok = rotated(&w, "jane");
    assert_eq!(a.authenticate(&new_tok).unwrap().id.as_str(), "eval:jane");
}

#[test]
fn expiry_judged_at_clock_high_water() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    let exp = w.store().enrolled().unwrap()[0].0.expires_at;
    // A clock set back: the wall clock says "before expiry", the store's
    // mark says after it.
    let back: lanternfish_daemon::enroll::Clock = Arc::new(|| 1_000);
    let a = w.auth().with_clock(back.clone());
    assert!(a.authenticate(&tok).is_ok());
    w.store()
        .raise_clock_high_water(UnixMillis(exp + 1))
        .unwrap();
    assert_eq!(
        reason(&w.auth().with_clock(back), &tok),
        Some(Refusal::Expired)
    );
    // The same for reconcile: no enrolled link desired past the mark.
    let mut st = w.store();
    let hosts = vec!["gt".to_string(), "gt2".to_string()];
    st.reconcile_operator_links_with(
        &[],
        &EnrolledDesire {
            key: Some(&w.key),
            hosts: &hosts,
        },
        UnixMillis(1_000),
    )
    .unwrap();
    assert!(
        st.linked_accounts(&HostId::new("gt").unwrap(), UnixMillis(1_000))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn failed_reload_does_not_advance_epoch() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f2 = fail.clone();
    let a = w.auth().with_opener(Arc::new(move |p: &Path| {
        if f2.load(Ordering::SeqCst) {
            Err(lanternfish_scm::store::StoreError::RestorePending)
        } else {
            Store::open_read_only(p)
        }
    }));
    assert!(a.authenticate(&tok).is_ok());
    // The handle breaks: make the next refresh reopen, and fail.
    w.revoke("jane");
    fail.store(true, Ordering::SeqCst);
    // With the handle still open, the revoke is seen at once.
    assert_eq!(a.authenticate(&tok), Err(AuthError::Unauthorized));
    // A store that cannot be read: Unavailable for every bearer, the file's
    // included, and nothing recorded.
    let b = w.auth().with_opener(Arc::new(|_: &Path| {
        Err(lanternfish_scm::store::StoreError::RestorePending)
    }));
    assert_eq!(b.authenticate("cfgtok"), Err(AuthError::Unavailable));
    assert_eq!(b.authenticate(&tok), Err(AuthError::Unavailable));
    // A reload that fails mid-way keeps the old epoch: the next good read
    // loads the new rows (the revoke), never serving the stale cache as
    // fresh.
    let f3 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w2 = world();
    let t2 = w2.add("kim", "gt=9");
    let c = w2.auth().with_opener(Arc::new(move |p: &Path| {
        if f3.load(Ordering::SeqCst) {
            Err(lanternfish_scm::store::StoreError::RestorePending)
        } else {
            Store::open_read_only(p)
        }
    }));
    assert!(c.authenticate(&t2).is_ok());
    // Remove the table the reload reads: the epoch moved, the reload fails.
    let conn = rusqlite::Connection::open(w2.cfg.store_path()).unwrap();
    conn.execute_batch(
        "UPDATE enroll_meta SET epoch = epoch + 1;
         ALTER TABLE enrolled_tombstone RENAME TO tomb_away;",
    )
    .unwrap();
    assert_eq!(c.authenticate(&t2), Err(AuthError::Unavailable));
    assert_eq!(
        c.authenticate(&t2),
        Err(AuthError::Unavailable),
        "not recorded: retried"
    );
    conn.execute_batch(
        "ALTER TABLE tomb_away RENAME TO enrolled_tombstone;
         UPDATE enrolled_principal SET state = 'suspended', row_mac = zeroblob(32);
         UPDATE enroll_meta SET epoch = epoch + 1;",
    )
    .unwrap();
    assert_eq!(c.authenticate(&t2), Err(AuthError::Unauthorized));
}

#[test]
fn busy_store_answers_503_within_bound() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    {
        let a = w.auth();
        assert!(a.authenticate(&tok).is_ok());
    }
    // A writer that holds the database exclusively (no other connection
    // open): a new authenticator's read waits at most its short busy
    // timeout, then answers Unavailable, for every bearer.
    let conn = rusqlite::Connection::open(w.cfg.store_path()).unwrap();
    conn.execute_batch(
        "PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; UPDATE enroll_meta SET epoch = epoch + 1;",
    )
    .unwrap();
    let a = w.auth();
    let t0 = std::time::Instant::now();
    let r = a.authenticate(&tok);
    let took = t0.elapsed();
    assert_eq!(r, Err(AuthError::Unavailable));
    assert!(
        took < lanternfish_daemon::enroll::AUTH_BUSY_TIMEOUT * 8,
        "took {took:?}"
    );
    conn.execute_batch("COMMIT").unwrap();
}

#[test]
fn oidc_start_drops_enrolled_links() {
    let w = world();
    w.add("jane", "gt=7");
    let mut st = w.store();
    let gt = HostId::new("gt").unwrap();
    assert_eq!(
        st.linked_accounts(&gt, UnixMillis::now()).unwrap(),
        vec!["7".to_string()]
    );
    // The first round under OIDC desires no enrolled link.
    st.reconcile_operator_links_with(&[], &EnrolledDesire::NONE, UnixMillis::now())
        .unwrap();
    assert!(
        st.linked_accounts(&gt, UnixMillis::now())
            .unwrap()
            .is_empty()
    );
    // An IdP claim to the same account then succeeds.
    let o = st
        .assert_idp_link(
            &PrincipalId("oidc:jane".into()),
            &gt,
            "7",
            UnixMillis(UnixMillis::now().0 + DAY),
            UnixMillis::now(),
            UnixMillis::now(),
        )
        .unwrap();
    assert_eq!(o, IdpLinkOutcome::Inserted);
}

#[test]
fn add_prints_one_token_line_and_refuses_without_host_check() {
    let w = world();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let e = enroll_cli::add(
        &w.cfg,
        &AddArgs {
            name: "jane".into(),
            links: vec!["gt=7".into()],
            ..Default::default()
        },
        &mut out,
        &mut err,
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("--no-host-check"));
    assert!(out.is_empty());
    let tok = w.add("jane", "gt=7");
    assert!(tok.starts_with("lfe_") && tok.len() == 47);
    // The token is nowhere in the store.
    let bytes = std::fs::read(w.cfg.store_path()).unwrap();
    assert!(!bytes.windows(tok.len()).any(|x| x == tok.as_bytes()));
    let mut list = Vec::new();
    enroll_cli::list(&w.cfg, true, &mut list, &mut Vec::new()).unwrap();
    let list = String::from_utf8(list).unwrap();
    assert!(list.contains("eval:jane") && list.contains("unchecked") && list.contains("gt=7"));
    assert!(list.contains("link_unchecked"));
    assert!(!list.contains(&tok));
}

/// Review M4's measurement (not gating; run with `--run-ignored only`):
/// per-request auth latency while another connection holds the write lock
/// in turns and commits enrolled changes, so most requests reload. Decides
/// whether authentication may run inline on the async workers.
#[test]
#[ignore]
fn auth_latency_under_a_held_write_lock() {
    let w = world();
    let tok = w.add("jane", "gt=7");
    for i in 0..50 {
        w.add(&format!("m{i}"), &format!("gt2={}", i + 1));
    }
    let a = w.auth();
    a.authenticate(&tok).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let path = w.cfg.store_path();
    let writer = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        while !s2.load(Ordering::SeqCst) {
            // Hold the write lock for 20 ms, then commit a change.
            conn.execute_batch("BEGIN IMMEDIATE; UPDATE enroll_meta SET epoch = epoch + 1;")
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            conn.execute_batch("COMMIT").unwrap();
        }
    });
    let mut t = Vec::with_capacity(2000);
    let mut unavailable = 0;
    for _ in 0..2000 {
        let t0 = std::time::Instant::now();
        if a.authenticate(&tok) == Err(AuthError::Unavailable) {
            unavailable += 1;
        }
        t.push(t0.elapsed());
        std::thread::sleep(std::time::Duration::from_micros(500));
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    t.sort();
    eprintln!(
        "auth under a held write lock, 2000 requests, 51 rows: p50 {:?}, p99 {:?}, max {:?}, unavailable {unavailable}",
        t[1000], t[1980], t[1999]
    );
    assert_eq!(unavailable, 0);
}

/// A plain HTTP/1.1 exchange with `Connection: close`: status, headers
/// and body.
fn http(addr: &str, req: &str) -> (u16, Vec<(String, String)>, String) {
    use std::io::{Read, Write};
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    c.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    c.read_to_end(&mut out).unwrap();
    let end = out.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(out[..end].to_vec()).unwrap();
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    (
        status,
        headers,
        String::from_utf8_lossy(&out[end + 4..]).into_owned(),
    )
}

fn set_cookie(h: &[(String, String)], prefix: &str) -> String {
    h.iter()
        .filter(|(k, v)| k == "set-cookie" && v.starts_with(prefix) && !v.contains("Max-Age=0"))
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
        .next()
        .expect("cookie")
}

#[test]
fn revoke_ends_a_signed_in_ui_session_at_the_next_request() {
    use lanternfish_core::{Engine, fixtures};
    use lanternfish_index::SpikeEngine;
    use lanternfish_server::clock::ManualClock;
    use lanternfish_server::core::{Core, CoreConfig};
    use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
    use lanternfish_server::visibility::RefSetVisibility;
    use lanternfish_server::web::url::encode_component as enc;

    let w = world();
    let tok = w.add("jane", "gt=7");
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let clock = Arc::new(ManualClock::fixed());
    let now = lanternfish_server::clock::Clock::now(clock.as_ref());
    let vis = RefSetVisibility::from_rules([("eval:jane", &["fixtures/edge"][..])], now).unwrap();
    let core = Arc::new(Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(vis),
        clock,
        CoreConfig::default(),
    ));
    let public = "http://127.0.0.1:9";
    let http_cfg = lanternfish_server::http::HttpConfig {
        ui: Some(lanternfish_server::web::UiConfig::new(public).unwrap()),
        ..Default::default()
    };
    let app = lanternfish_server::http::router(core, Arc::new(w.auth()), &http_cfg);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    let host = "127.0.0.1:9";
    // Sign in with the enrolled token.
    let (st, h, body) = http(
        &addr,
        &format!("GET /login HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(st, 200);
    let login = set_cookie(&h, "lf_login");
    let i = body.find("name=\"csrf\" value=\"").unwrap() + "name=\"csrf\" value=\"".len();
    let csrf = &body[i..i + body[i..].find('"').unwrap()];
    let form = format!("csrf={}&token={}", enc(csrf), enc(&tok));
    let (st, h, _) = http(
        &addr,
        &format!(
            "POST /login HTTP/1.1\r\nHost: {host}\r\nOrigin: {public}\r\nSec-Fetch-Site: same-origin\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nCookie: {login}\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{form}",
            form.len()
        ),
    );
    assert_eq!(st, 303);
    let session = set_cookie(&h, "lf_session");
    let search = || {
        http(
            &addr,
            &format!(
                "GET /search?q=CRLF_MARKER HTTP/1.1\r\nHost: {host}\r\nCookie: {session}\r\nConnection: close\r\n\r\n"
            ),
        )
    };
    let (st, _, _) = search();
    assert_eq!(st, 200);
    // Revoked by the CLI: the very next page is the signed-out redirect.
    w.revoke("jane");
    let (st, h, _) = search();
    assert_eq!(st, 303);
    let loc = h
        .iter()
        .find(|(k, _)| k == "location")
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(loc.starts_with("/login"), "{loc}");
}
