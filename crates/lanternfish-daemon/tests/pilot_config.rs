//! The GitLab config template, `ops/pilot/lanternfish.toml.example`, stays
//! a config `check-config` accepts once its placeholders are filled, and
//! keeps the choices D83, S3 and S4 made. The Bitbucket template pins one
//! workspace and explicitly links users.
//!
//! Like the guide's configs (`docs_checks.rs`), its paths are moved into a
//! temp dir and its secret files created `0600`; unlike them, the template
//! also names `/etc/lanternfish/` files (the TLS certificate and CA
//! bundles), which are generated here, and the whole `check-config`
//! subcommand runs, so the certificate and key are checked as a pair.

mod tls_util;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use lanternfish_daemon::config::Config;

const TEMPLATE: &str = "ops/pilot/lanternfish.toml.example";

fn template(path: &str) -> String {
    let p = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Dummy values for every `<UPPER_CASE>` marker the template has.
fn dummies() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        ("<PUBLIC_HOST>", "search.example.test"),
        ("<OTHER_AGENT_HOST>", "agents.example.test"),
        ("<UI_CLIENT_ID>", "lanternfish-ui"),
        ("<AGENT_CLIENT_ID>", "pilot-agent"),
        ("<UI_AUDIENCE_SCOPE>", "lanternfish-audience"),
        ("<IDP_ISSUER_URL>", "https://idp.example.test/realms/pilot"),
        ("<PRINCIPAL_CLAIM>", "sub"),
        ("<ACCESS_GROUP>", "code-search"),
        ("<GITLAB_ID_CLAIM>", "gitlab_user_id"),
        ("<GITLAB_HOST>", "gitlab.example.test"),
        (
            "<PRINCIPAL_CLAIM_VALUE>",
            "3f1c9a52-7d0e-4c1b-9a51-6d2f0e8b4c21",
        ),
        ("<GITLAB_USER_ID>", "17"),
        ("<DISK_FLOOR_GB>", "20"),
    ])
}

/// Every `<UPPER_CASE>` marker in `text`.
fn markers(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for part in text.split('<').skip(1) {
        let name: String = part
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
            .collect();
        if !name.is_empty() && part[name.len()..].starts_with('>') {
            out.insert(format!("<{name}>"));
        }
    }
    out
}

fn write(p: &Path, body: &[u8], mode: u32) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The unfilled template is refused: `disk_floor_gb = <DISK_FLOOR_GB>` is
/// not TOML, so it cannot start a daemon by accident.
#[test]
fn unfilled_template_is_refused() {
    assert!(Config::parse(&template(TEMPLATE)).is_err());
}

/// Every marker has a dummy (a new one fails here until it has), and the
/// filled template carries D83's, S3's and S4's choices.
#[test]
fn filled_template_keeps_the_pilot_choices() {
    let t = template(TEMPLATE);
    let d = dummies();
    let found = markers(&t);
    let known: BTreeSet<String> = d.keys().map(|k| k.to_string()).collect();
    assert_eq!(found, known, "markers in {TEMPLATE} and dummies() differ");
    let mut text = t.clone();
    for (k, v) in &d {
        text = text.replace(k, v);
    }
    let c = Config::parse(&text).unwrap_or_else(|e| panic!("{e}"));

    // D83: ranked order by default, the profile left at `auto` (D53), the
    // web UI on, OIDC.
    assert_eq!(
        c.serve.rank.default_order,
        lanternfish_server::rank::Order::Rank
    );
    assert_eq!(
        c.serve.rank.profile,
        lanternfish_server::rank::ProfileSetting::Auto
    );
    assert!(
        !t.contains("\nprofile ="),
        "the template must not set a profile"
    );
    assert!(c.serve.ui.as_ref().is_some_and(|u| u.enabled));
    let o = c.auth.oidc.as_ref().expect("[auth.oidc]");
    // The audience is the MCP resource URL (design decision after D1):
    // tokens asked for the resource are the ones accepted.
    assert_eq!(o.audience, "https://search.example.test/mcp");
    assert_eq!(o.resource.as_deref(), Some(o.audience.as_str()));
    assert!(o.azp_allowlist.is_empty());
    let restricted = Config::parse(&text.replace("# azp_allowlist =", "azp_allowlist =")).unwrap();
    assert_eq!(
        restricted.auth.oidc.unwrap().azp_allowlist,
        ["lanternfish-ui", "pilot-agent"]
    );
    // IdP links to the GitLab host are the primary path.
    assert!(o.link_claims.contains_key("gitlab"));
    // One GitLab host, webhooks off (S3), the narrow scopes.
    assert_eq!(c.hosts.len(), 1);
    let h = &c.hosts[0];
    assert_eq!(h.kind, "gitlab");
    assert!(!h.webhooks);
    let si = h.sync_identity.as_ref().unwrap();
    assert_eq!(si.scopes, ["read_api", "read_repository", "sudo"]);
    // S4: both permission intervals near 300 s.
    assert_eq!(c.perms.repo_sweep_interval_s, 300);
    assert_eq!(c.perms.user_sync_interval_s, 300);
    // Nav at its shipped default (off).
    let idx = c.index.as_ref().expect("[index]");
    assert!(idx.nav.as_ref().is_none_or(|n| !n.enabled));
    // No operator links or grants are live: they are the commented
    // alternative.
    assert!(c.principals.is_empty() && c.grants.is_empty());
    // The listeners: TLS on the query port, no extra agent host name, the
    // operator listener on loopback only.
    assert_eq!(
        c.serve.transport,
        lanternfish_daemon::config::Transport::Tls
    );
    assert!(c.serve.allowed_hosts.is_empty());
    assert!(c.ops.as_ref().expect("[ops]").listen.ip().is_loopback());
    // S4: the staleness bound the template states.
    assert_eq!(c.perms.max_staleness_s, 14400);
    // Use is gated on one IdP group (removing it is a deliberate choice).
    assert!(o.require_claims.contains_key("groups"));
}

/// The one warning `check-config` gives for `default_order = "rank"`, which
/// both `ops/pilot` templates carry (D83, D92).
const RANKED_DEFAULT_WARNING: &str = "warning: serve.rank.default_order = \"rank\": requests that \
     name no order are ranked; ranked order has not passed the gates that make it a default \
     (D50, docs/design/ranking.md §7), and broad queries end on the budget more often";

fn filled_gitlab_template() -> String {
    let mut text = template(TEMPLATE);
    for (k, v) in dummies() {
        text = text.replace(k, v);
    }
    text
}

/// The filled template, relocated, passes the `check-config` subcommand:
/// exit 0, `ok`, and only the warnings its choices are known to cause.
#[test]
fn filled_template_passes_check_config() {
    let err = check_config(&filled_gitlab_template());
    // Exactly the expected warnings, each by its full sentence: ranked
    // order as a default (D83 chose it), and `sub` with the UI (harmless at
    // an IdP whose `sub` is not pairwise, such as Keycloak). None about
    // `resource` and `audience`: they are equal.
    let mut got: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("warning:") && !l.starts_with(NO_DISK_CHECK))
        .collect();
    got.sort_unstable();
    let want = [
        RANKED_DEFAULT_WARNING,
        "warning: serve.ui.oidc is set and auth.oidc.principal_claim = \"sub\": the UI is its \
         own OAuth client, and at IdPs with pairwise subjects (Entra) one person is then one \
         principal in the UI and another through an agent; on Entra use principal_claim = \
         \"oid\" and request the profile scope",
    ];
    assert_eq!(got, want, "check-config's warnings changed:\n{err}");
}

fn write_pilot_config(root: &Path, text: &str) -> PathBuf {
    let (etc, secrets, data) = (root.join("etc"), root.join("secrets"), root.join("data"));
    for p in [&etc, &secrets, &data] {
        std::fs::create_dir_all(p).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let text = text
        .replace("/var/lib/lanternfish", &data.display().to_string())
        .replace("/run/secrets/", &format!("{}/", secrets.display()))
        .replace("/etc/lanternfish/", &format!("{}/", etc.display()));
    let live = text.lines().filter(|l| !l.trim_start().starts_with('#'));
    assert!(
        !live
            .clone()
            .any(|l| l.contains("/etc/lanternfish") || l.contains("/run/")),
        "the template names a path this test does not relocate"
    );

    // The certificate the listener serves and the two CA bundles.
    let pki = tls_util::pki(&root.join("pki"), &["search.example.test"]);
    let read = |p: &Path| std::fs::read(p).unwrap();
    write(&etc.join("tls.crt"), &read(&pki.cert), 0o644);
    write(&secrets.join("tls.key"), &read(&pki.key), 0o600);
    write(&etc.join("idp-ca.pem"), &read(&pki.ca), 0o644);
    write(&etc.join("gitlab-ca.pem"), &read(&pki.ca), 0o644);
    // Every `file:` secret.
    for part in text.split("\"file:").skip(1) {
        let f = part.split('"').next().unwrap();
        write(Path::new(f), b"synthetic-secret-0123456789abcdef\n", 0o600);
    }

    let cfg = root.join("lanternfish.toml");
    std::fs::write(&cfg, &text).unwrap();
    cfg
}

/// The warning for a config whose index directory does not exist on the
/// machine running the check (R125): not one of the choices these tests pin.
const NO_DISK_CHECK: &str = "warning: disk floor not checked:";

fn check_config(text: &str) -> String {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cfg = write_pilot_config(dir.path(), text);
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(["check-config", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    err.into_owned()
}

#[test]
fn bitbucket_template_checks_one_pinned_workspace_and_operator_links() {
    use lanternfish_daemon::config::{AuthMode, LinkTarget, Transport};
    let mut text = template("ops/pilot/bitbucket-cloud.toml.example");
    assert!(Config::parse(&text).is_err());
    let workspace = "{aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa}";
    let account = "{bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb}";
    let mut values = dummies();
    values.extend([
        ("<WORKSPACE_SLUG>", "pilot-space"),
        ("<WORKSPACE_UUID>", workspace),
        ("<BITBUCKET_ACCOUNT_UUID>", account),
        ("<PRINCIPAL_CLAIM>", "oid"),
    ]);
    for marker in markers(&text) {
        text = text.replace(&marker, values[marker.as_str()]);
    }
    let c = Config::parse(&text).unwrap();
    assert_eq!(c.serve.transport, Transport::Tls);
    assert!(c.serve.ui.as_ref().unwrap().enabled);
    assert_eq!(c.auth.mode, AuthMode::Oidc);
    let oidc = c.auth.oidc.as_ref().unwrap();
    assert_eq!(oidc.resource.as_deref(), Some(oidc.audience.as_str()));
    assert!(oidc.require_claims.contains_key("groups"));
    assert!(oidc.link_claims.is_empty());
    assert!(c.grants.is_empty());
    assert_eq!(c.hosts.len(), 1);
    let h = &c.hosts[0];
    assert_eq!(h.kind, "bbc");
    assert!(!h.webhooks);
    let b = h.bbc.as_ref().unwrap();
    assert_eq!(b.workspaces, ["pilot-space"]);
    assert_eq!(b.workspace_uuids.len(), 1);
    assert_eq!(b.workspace_uuids["pilot-space"], workspace);
    assert!(b.user_tokens.is_empty() && b.hooks_identity.is_none());
    let permissions = h.sync_identity.as_ref().unwrap();
    let inventory = b.inventory_identity.as_ref().unwrap();
    assert_eq!(permissions.cred_kind, "api_token");
    assert_eq!(inventory.cred_kind, "api_token");
    assert_eq!(
        permissions.secret,
        lanternfish_scm::cred::SecretRef::File("/run/secrets/bbc-perms.token".into())
    );
    assert_eq!(
        inventory.secret,
        lanternfish_scm::cred::SecretRef::File("/run/secrets/bbc-inventory.token".into())
    );
    assert_eq!(c.principals.len(), 1);
    assert_eq!(
        c.principals[0].id,
        format!("oidc:{}", values["<PRINCIPAL_CLAIM_VALUE>"])
    );
    assert_eq!(
        c.principals[0].links[&h.id],
        LinkTarget::Id { id: account.into() }
    );
    assert_eq!(c.perms.repo_sweep_interval_s, 300);
    assert_eq!(c.perms.max_staleness_s, 14400);
    // D92: ranked order by default, the profile left at `auto` (D53).
    assert_eq!(
        c.serve.rank.default_order,
        lanternfish_server::rank::Order::Rank
    );
    assert!(!template("ops/pilot/bitbucket-cloud.toml.example").contains("\nprofile ="));
    let err = check_config(&text);
    let got: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("warning:") && !l.starts_with(NO_DISK_CHECK))
        .collect();
    assert_eq!(
        got,
        [RANKED_DEFAULT_WARNING],
        "check-config's warnings:\n{err}"
    );
}

const MACOS_TEMPLATE: &str = "ops/pilot/bitbucket-cloud.macos.toml.example";

/// R136: the native macOS install's form of the Bitbucket template (D93,
/// `design/macos-install.md` §1, §3). It keeps the Compose form's choices
/// and moves the paths under `/opt/lanternfish`, adds `[log] file` and
/// `pid_file`, and declares `expires_at` on both identities. Filled and
/// relocated into a temp dir, `check-config` accepts it.
#[test]
fn macos_bitbucket_template_matches_the_native_install() {
    use lanternfish_daemon::config::{AuthMode, Transport};
    let mut text = template(MACOS_TEMPLATE);
    assert!(Config::parse(&text).is_err());
    let workspace = "{aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa}";
    let account = "{bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb}";
    let mut values = dummies();
    values.extend([
        ("<WORKSPACE_SLUG>", "pilot-space"),
        ("<WORKSPACE_UUID>", workspace),
        ("<BITBUCKET_ACCOUNT_UUID>", account),
        ("<PRINCIPAL_CLAIM>", "oid"),
        ("<PERMS_TOKEN_EXPIRES>", "2099-03-01"),
        ("<INVENTORY_TOKEN_EXPIRES>", "2099-04-01"),
    ]);
    for marker in markers(&text) {
        let v = values
            .get(marker.as_str())
            .unwrap_or_else(|| panic!("no dummy for {marker}"));
        text = text.replace(&marker, v);
    }
    let c = Config::parse(&text).unwrap();
    assert_eq!(c.data_dir, Path::new("/opt/lanternfish/var/data"));
    let log = &c.log;
    assert_eq!(
        log.file.as_deref(),
        Some(Path::new("/opt/lanternfish/var/log/lanternfish.log"))
    );
    assert_eq!(
        log.pid_file.as_deref(),
        Some(Path::new("/opt/lanternfish/var/run/lanternfish.pid"))
    );
    let tls = c.serve.tls.as_ref().unwrap();
    assert_eq!(tls.cert_file, Path::new("/opt/lanternfish/etc/tls.crt"));
    assert_eq!(
        tls.key_file,
        Path::new("/opt/lanternfish/etc/secrets/tls.key")
    );
    assert_eq!(c.serve.transport, Transport::Tls);
    assert_eq!(c.auth.mode, AuthMode::Oidc);
    assert!(c.ops.as_ref().unwrap().listen.ip().is_loopback());
    let h = &c.hosts[0];
    assert_eq!(h.kind, "bbc");
    assert!(!h.webhooks);
    let perms = h.sync_identity.as_ref().unwrap();
    let inventory = h.bbc.as_ref().unwrap().inventory_identity.as_ref().unwrap();
    assert_eq!(
        perms.secret,
        lanternfish_scm::cred::SecretRef::File(
            "/opt/lanternfish/etc/secrets/bbc-perms.token".into()
        )
    );
    assert_eq!(
        inventory.secret,
        lanternfish_scm::cred::SecretRef::File(
            "/opt/lanternfish/etc/secrets/bbc-inventory.token".into()
        )
    );
    assert_eq!(perms.expires_at.as_deref(), Some("2099-03-01"));
    assert_eq!(inventory.expires_at.as_deref(), Some("2099-04-01"));
    assert!(perms.expires_at_ms().unwrap().is_some());
    assert!(inventory.expires_at_ms().unwrap().is_some());
    // Same choices as the Compose form.
    assert_eq!(c.perms.repo_sweep_interval_s, 300);
    assert_eq!(c.perms.max_staleness_s, 14400);
    assert!(!template(MACOS_TEMPLATE).contains("\nprofile ="));
    // No Compose path is left on a live line, and no token is inline.
    for l in template(MACOS_TEMPLATE)
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
    {
        assert!(
            !l.contains("/run/secrets")
                && !l.contains("/etc/lanternfish")
                && !l.contains("/var/lib/lanternfish"),
            "Compose path in the macOS template: {l}"
        );
    }
    // check-config, with /opt/lanternfish moved into a temp dir.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path();
    for d in [
        "etc",
        "etc/secrets",
        "var",
        "var/data",
        "var/log",
        "var/run",
    ] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let text = text.replace("/opt/lanternfish", &root.display().to_string());
    let pki = tls_util::pki(&root.join("pki"), &["search.example.test"]);
    let read = |p: &Path| std::fs::read(p).unwrap();
    write(&root.join("etc/tls.crt"), &read(&pki.cert), 0o644);
    write(&root.join("etc/secrets/tls.key"), &read(&pki.key), 0o600);
    write(&root.join("etc/idp-ca.pem"), &read(&pki.ca), 0o644);
    for part in text.split("\"file:").skip(1) {
        let f = part.split('"').next().unwrap();
        if !Path::new(f).exists() {
            write(Path::new(f), b"synthetic-secret-0123456789abcdef\n", 0o600);
        }
    }
    let cfg = root.join("etc/lanternfish.toml");
    write(&cfg, text.as_bytes(), 0o644);
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(["check-config", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    let got: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("warning:") && !l.starts_with(NO_DISK_CHECK))
        .collect();
    assert_eq!(got, [RANKED_DEFAULT_WARNING], "warnings:\n{err}");
}

/// An operator can release one host account while the daemon uses the store.
/// A repeated command cannot delete the replacement principal's link.
#[test]
fn remove_idp_link_releases_only_the_old_subject() {
    use lanternfish_scm::caps::{HostCaps, HostKind};
    use lanternfish_scm::guard::GuardMode;
    use lanternfish_scm::model::{HostId, PrincipalId, UnixMillis};
    use lanternfish_scm::store::{HostRecord, IdpLinkOutcome, Store, default_path};
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let config = write_pilot_config(dir.path(), &filled_gitlab_template());
    let data = dir.path().join("data");
    let host = HostId::new("gitlab").unwrap();
    let old = PrincipalId("historical-prefix:retired".into());
    let new = PrincipalId("oidc:replacement".into());
    let now = UnixMillis::now();
    let expires = UnixMillis(now.0 + 86_400_000);
    let mut store = Store::open(&default_path(&data)).unwrap();
    store
        .upsert_host(
            &HostRecord {
                id: host.clone(),
                base_url: "https://gitlab.example.test".into(),
                caps: HostCaps::defaults(HostKind::GitLab),
                guard_mode: GuardMode::FailClosed,
            },
            now,
        )
        .unwrap();
    let claim = |s: &mut Store, p: &PrincipalId, issued| {
        s.assert_idp_link(p, &host, "17", expires, issued, now)
            .unwrap()
    };
    assert_eq!(claim(&mut store, &old, now), IdpLinkOutcome::Inserted);
    assert_eq!(claim(&mut store, &new, now), IdpLinkOutcome::ConflictIdp);
    let maintenance = |action: &str, option: &str, file: &Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
            .arg(action)
            .arg("--config")
            .arg(&config)
            .arg(option)
            .arg(file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{action}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let before = dir.path().join("before.sqlite");
    maintenance("backup", "--out", &before);
    let epoch = store.acl_epoch().unwrap();
    let invoke = |account: &str| {
        Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
            .arg("remove-idp-link")
            .arg("--config")
            .arg(&config)
            .args([
                "--principal",
                &old.0,
                "--host",
                "gitlab",
                "--account",
                account,
            ])
            .output()
            .unwrap()
    };
    let invalid = invoke("not-a-host-account");
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("not-a-host-account"));
    let run = |account: &str, removed: bool| {
        let out = invoke(account);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"retired": true, "removed": removed})
        );
        let event: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(event["event"], "operator_idp_link_removal");
        assert_eq!(event["removed"], removed);
        assert_eq!(event["retired"], true);
        assert_eq!(
            event.as_object().unwrap().len(),
            7,
            "only envelope and result"
        );
    };
    run("18", false);
    assert_eq!(store.acl_epoch().unwrap(), epoch);
    run("17", true);
    assert_eq!(store.acl_epoch().unwrap(), epoch + 1);
    assert!(store.linked_accounts(&host, now).unwrap().is_empty());
    assert_eq!(claim(&mut store, &old, now), IdpLinkOutcome::Retired);
    assert_eq!(
        claim(&mut store, &new, UnixMillis(now.0 + 1000)),
        IdpLinkOutcome::Inserted
    );
    run("17", false);
    assert_eq!(store.acl_epoch().unwrap(), epoch + 2);
    assert_eq!(
        claim(&mut store, &new, UnixMillis(now.0 + 1000)),
        IdpLinkOutcome::Unchanged
    );

    // A backup before the decision retains it when restored over this live store.
    let after = dir.path().join("after.sqlite");
    maintenance("backup", "--out", &after);
    drop(store);
    maintenance("restore", "--from", &before);
    let mut restored = Store::open(&default_path(&data)).unwrap();
    let fresh = UnixMillis(now.0 + 600_000);
    assert_eq!(claim(&mut restored, &old, fresh), IdpLinkOutcome::Retired);
    assert_eq!(claim(&mut restored, &new, fresh), IdpLinkOutcome::Inserted);
    drop(restored);

    // Disaster recovery with no surviving live database. A newer backup
    // knows the denial; a backup taken before the decision needs it reapplied.
    for (backup, reapply) in [(&after, false), (&before, true)] {
        std::fs::remove_file(default_path(&data)).unwrap();
        maintenance("restore", "--from", backup);
        if reapply {
            run("17", false);
        }
        let mut restored = Store::open(&default_path(&data)).unwrap();
        assert_eq!(claim(&mut restored, &old, fresh), IdpLinkOutcome::Retired);
        assert_eq!(claim(&mut restored, &new, fresh), IdpLinkOutcome::Inserted);
    }
}
