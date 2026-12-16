//! Config parsing and refusals (design `e2e.md` §6.1) and identity mapping
//! into the store (§5.2): links to stable ids only, removal revokes.

mod tls_util;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use lanternfish_daemon::config::{Config, ListenerKind, Transport};
use lanternfish_daemon::identity::{self, AccountResolver, NoResolver};
use lanternfish_scm::model::{HostId, PrincipalId, UnixMillis};
use lanternfish_scm::store::Store;

fn secret(dir: &Path, name: &str, mode: u32) -> String {
    let p = dir.join(name);
    std::fs::write(&p, "{\"tokens\":[]}").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p.display().to_string()
}

/// An `ops.token` file holding `value` and a newline.
fn ops_secret(dir: &Path, value: &str, mode: u32) -> String {
    let p = dir.join("ops.token");
    std::fs::write(&p, format!("{value}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p.display().to_string()
}

fn base(dir: &Path) -> String {
    format!(
        r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[host]]
id = "local"
kind = "plain_git"
base_url = "file:///srv/git"

[[principal]]
id = "alice"
display = "alice@example.test"
links = {{ gitea-e2e = {{ id = "7" }} }}

[[principal]]
id = "bob"
links = {{ gitea-e2e = {{ id = "8" }} }}

[[grant]]
host = "local"
repo = "file:///srv/git/alpha.git"
principals = ["alice"]
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", 0o600),
    )
}

fn check(text: &str) -> anyhow::Result<Config> {
    let c = Config::parse(text)?;
    c.validate()?;
    Ok(c)
}

fn refused(text: &str, needle: &str) {
    let e = check(text).expect_err("config should be refused");
    let msg = format!("{e:#}");
    assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
}

#[test]
fn a_valid_config_parses_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let c = check(&base(dir.path())).unwrap();
    assert_eq!(c.perms.max_staleness_s, 86_400);
    assert!(c.perms.public_visible_to_all);
    assert_eq!(c.serve.arm, "default");
    assert_eq!(c.hosts.len(), 2);
    assert_eq!(c.max_staleness_s("gitea-e2e"), 86_400);
    assert!(c.store_path().ends_with("scm/state.sqlite"));
}

#[test]
fn refusals() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    refused(&format!("bogus = 1\n{b}"), "unknown field");
    refused(
        &b.replace(
            "listen = \"127.0.0.1:0\"",
            "listen = \"127.0.0.1:0\"\nextra = true",
        ),
        "unknown field",
    );
    refused(
        &b.replace("listen = \"127.0.0.1:0\"", "listen = \"0.0.0.0:18765\""),
        "is not loopback",
    );
    let loose = secret(dir.path(), "loose.json", 0o644);
    let tokens = dir.path().join("tokens.json").display().to_string();
    refused(&b.replace(&tokens, &loose), "0600");
    refused(
        &b.replace("kind = \"gitea\"", "kind = \"svn\""),
        "unknown kind",
    );
    // A non-canonical account id would link to nothing (a silent empty
    // view): refused.
    for bad in ["08", "+8", "-8", "0", "8 ", "x"] {
        refused(
            &b.replace("id = \"8\" }", &format!("id = \"{bad}\" }}")),
            "canonical account id",
        );
    }
    // With the sync role: API hosts need a sync identity (Gerrit also a
    // username), kinds without an adapter here are refused, and
    // `anonymous_public` is Gitea's only.
    let sync = b.replace("roles = [\"serve\"]", "roles = [\"sync\", \"serve\"]");
    refused(&sync, "sync_identity is required");
    let tok = secret(dir.path(), "gitea.token", 0o600);
    let with_id = sync.replace(
        "base_url = \"https://127.0.0.1:18443\"\n",
        &format!(
            "base_url = \"https://127.0.0.1:18443\"\nsync_identity = {{ cred_kind = \"token\", secret = \"file:{tok}\" }}\n"
        ),
    );
    check(&with_id).unwrap();
    refused(
        &with_id.replace("kind = \"gitea\"", "kind = \"gerrit\""),
        "username is required",
    );
    refused(
        &with_id.replace("kind = \"gitea\"", "kind = \"bbdc\""),
        "not available in this build",
    );
    refused(
        &with_id.replace(
            "kind = \"plain_git\"",
            "kind = \"plain_git\"\nanonymous_public = true",
        ),
        "anonymous_public is for gitea",
    );
    refused(
        &b.replace("id = \"local\"", "id = \"gitea-e2e\""),
        "duplicate host id",
    );
    refused(
        &b.replace(
            "base_url = \"https://127.0.0.1:18443\"",
            "base_url = \"http://127.0.0.1:18443\"",
        ),
        "https",
    );
    refused(
        &b.replace(
            "{ gitea-e2e = { id = \"8\" } }",
            "{ nowhere = { id = \"8\" } }",
        ),
        "unknown host",
    );
    refused(
        &b.replace("{ gitea-e2e = { id = \"8\" } }", "{ local = \"bob\" }"),
        "plain-git",
    );
    refused(
        &b.replace(
            "{ gitea-e2e = { id = \"8\" } }",
            "{ gitea-e2e = { id = \"7\" } }",
        ),
        "same account",
    );
    refused(
        &b.replace("host = \"local\"", "host = \"gitea-e2e\""),
        "plain-git hosts only",
    );
    refused(
        &b.replace("principals = [\"alice\"]", "principals = [\"zed\"]"),
        "unknown principal",
    );
    refused(&b.replace("mode = \"static\"", "mode = \"oidc\""), "oidc");
    refused(
        &b.replace(
            &dir.path().join("data").display().to_string(),
            "relative/data",
        ),
        "absolute",
    );
    refused(
        &format!("{b}\n[ops]\nlisten = \"0.0.0.0:18767\"\n"),
        "ops.token is required",
    );
    refused(&b.replace("id = \"alice\"", "id = \"al ice\""), "not valid");
    refused(
        &b.replace("roles = [\"serve\"]", "roles = [\"serve\", \"serve\"]"),
        "unique",
    );
    // An ops token file must be private too.
    let ops = secret(dir.path(), "ops.token", 0o640);
    refused(
        &format!("{b}\n[ops]\nlisten = \"127.0.0.1:0\"\ntoken = \"file:{ops}\"\n"),
        "0600",
    );
}

/// R142 final B, NIT-1: `check-config` refuses an `ops.token` under 32
/// bytes (the trailing newline trimmed), naming its length, never its
/// value. 32 is accepted; the quick start's 43 and the guide's 44 are.
#[test]
fn a_short_ops_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    let with = |value: &str| {
        let p = ops_secret(dir.path(), value, 0o600);
        format!("{b}\n[ops]\nlisten = \"127.0.0.1:0\"\ntoken = \"file:{p}\"\n")
    };
    for value in ["Z", "short-ops-SECRET-31-bytes-long!"] {
        let e = check(&with(value)).expect_err(value);
        let msg = format!("{e:#}");
        assert!(msg.contains("at least 32"), "{msg}");
        assert!(msg.contains(&format!("is {} bytes", value.len())), "{msg}");
        assert!(!msg.contains(value), "the value leaked: {msg}");
    }
    for n in [32, 43, 44] {
        check(&with(&"k".repeat(n))).unwrap_or_else(|e| panic!("{n}: {e:#}"));
    }
}

struct Fake;
impl AccountResolver for Fake {
    fn resolve(&self, _host: &HostId, username: &str) -> anyhow::Result<String> {
        Ok(match username {
            "alice" => "7".into(),
            "carol" => "9".into(),
            u => anyhow::bail!("no user {u}"),
        })
    }
}

#[test]
fn links_resolve_to_stable_ids_and_removal_revokes() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    let with_carol =
        format!("{b}\n[[principal]]\nid = \"carol\"\nlinks = {{ gitea-e2e = \"carol\" }}\n");
    let c = check(&with_carol).unwrap();
    // Usernames need a resolver; the build without adapters refuses them.
    assert!(identity::desired_links(&c, &NoResolver).is_err());
    let links = identity::desired_links(&c, &Fake).unwrap();
    assert!(
        links
            .iter()
            .any(|l| l.principal.0 == "carol" && l.account == "9")
    );
    assert!(
        links.iter().all(|l| l.account != "carol"),
        "never a username"
    );
    // A username that resolves to an id another principal claims.
    let clash = format!("{b}\n[[principal]]\nid = \"eve\"\nlinks = {{ gitea-e2e = \"alice\" }}\n");
    assert!(identity::desired_links(&check(&clash).unwrap(), &Fake).is_err());

    let mut store = Store::open(&c.store_path()).unwrap();
    let a = identity::apply(&mut store, &c, &Fake, UnixMillis(10)).unwrap();
    assert_eq!(a.links.added, 3);
    assert_eq!(
        a.deferred_grants, 1,
        "the grant's repo is not discovered yet"
    );
    let carol = PrincipalId("carol".into());
    assert_eq!(store.perm_facts(&carol).unwrap().links.len(), 1);
    // Re-applying the same config changes nothing.
    let again = identity::apply(&mut store, &c, &Fake, UnixMillis(11)).unwrap();
    assert_eq!(again.links.epoch, None);
    // carol leaves the config: her link is gone at once.
    let e = store.acl_epoch().unwrap();
    identity::apply(&mut store, &check(&b).unwrap(), &Fake, UnixMillis(12)).unwrap();
    assert!(store.perm_facts(&carol).unwrap().links.is_empty());
    assert!(store.acl_epoch().unwrap() > e);
}

// ---- GitHub (design `scm-github.md` §12.2) -------------------------------

fn github(dir: &Path) -> String {
    format!(
        r#"
data_dir = "{data}"
roles = ["sync", "serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gh"
kind = "github"
base_url = "https://api.github.com"

[host.sync_identity]
cred_kind = "github_app"
secret = "file:{key}"

[host.github]
app_id = "Iv23liEXAMPLE"

[[host.github.org]]
login = "acme"
id = 100

[[host.github.org]]
login = "tools"
id = 200

[[host.github.user_token]]
account = "11"
secret = "file:{alice}"

[[principal]]
id = "alice"
links = {{ gh = {{ id = "11" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", 0o600),
        key = secret(dir, "app.pem", 0o600),
        alice = secret(dir, "alice.ghu", 0o600),
    )
}

/// Every refusal of §12.2 on a GitHub host, each from one edit of a valid
/// config; the warning for operator links on GHES, and none on GitHub.com.
#[test]
fn github_config_refusals_and_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let good = github(dir.path());
    let c = check(&good).unwrap();
    assert!(c.warnings().is_empty(), "{:?}", c.warnings());
    let g = c.hosts[0].github.as_ref().unwrap();
    assert_eq!(g.orgs.len(), 2);
    assert!(
        !g.user_listing_denies,
        "deny evidence is off by default (R9)"
    );
    let server = good
        .replace(
            "base_url = \"https://api.github.com\"",
            "base_url = \"https://ghe.example.test\"",
        )
        .replace(
            "app_id = \"Iv23liEXAMPLE\"",
            "app_id = \"Iv23liEXAMPLE\"\ndeployment = \"server\"",
        );
    let cs = check(&server).unwrap();
    let w = cs.warnings();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("principal alice") && w[0].contains("suspended GHES account"));
    // `anonymous_public` is a GHES statement: accepted there only.
    let anon = |t: &str| {
        t.replace(
            "kind = \"github\"",
            "kind = \"github\"\nanonymous_public = true",
        )
    };
    check(&anon(&server)).unwrap();
    let pat = good
        .replace("cred_kind = \"github_app\"", "cred_kind = \"pat\"")
        .replace("app_id = \"Iv23liEXAMPLE\"\n", "");
    check(&pat).unwrap();
    let one_org = |t: &str| t.replace("\n[[host.github.org]]\nlogin = \"tools\"\nid = 200\n", "");
    let fine = pat.replace("cred_kind = \"pat\"", "cred_kind = \"fine_grained_pat\"");
    check(&one_org(&fine)).unwrap();

    let cases: Vec<(String, &str)> = vec![
        // Organisation id required for every cred_kind (R3).
        (good.replace("id = 100\n", ""), "id is required for every cred_kind"),
        (pat.replace("id = 200\n", ""), "id is required for every cred_kind"),
        (good.replace("id = 200", "id = 100"), "positive and unique"),
        (good.replace("id = 200", "id = 0"), "positive and unique"),
        (good.replace("login = \"tools\"", "login = \"ACME\""), "invalid or repeated"),
        (good.replace("login = \"tools\"", "login = \"to/ols\""), "invalid or repeated"),
        (one_org(&good).replace("\n[[host.github.org]]\nlogin = \"acme\"\nid = 100\n", ""), "at least one"),
        // Credential kinds (§5.2).
        (pat.replace("cred_kind = \"pat\"", "cred_kind = \"oauth_app\""), "OAuth app token"),
        (pat.replace("cred_kind = \"pat\"", "cred_kind = \"password\""), "username and password"),
        (pat.replace("cred_kind = \"pat\"", "cred_kind = \"basic\""), "username and password"),
        (pat.replace("cred_kind = \"pat\"", "cred_kind = \"deploy_key\""), "deploy key"),
        (pat.replace("cred_kind = \"pat\"", "cred_kind = \"token\""), "not accepted on GitHub"),
        (good.replace("app_id = \"Iv23liEXAMPLE\"\n", ""), "app_id is required"),
        (good.replace("app_id = \"Iv23liEXAMPLE\"", "app_id = \" \""), "empty or malformed"),
        (pat.replace("[host.github]\n", "[host.github]\napp_id = \"x\"\n"), "app_id is for cred_kind"),
        (pat.replace("[host.github]\n", "[host.github]\ndownscope_token = false\n"), "downscope_token is for"),
        (fine, "reads one organisation"),
        // Deployment and git_base (§4.1).
        (good.replace("https://api.github.com", "https://ghe.example.test"), "deployment must be stated"),
        (
            good.replace("https://api.github.com", "https://api.acme.ghe.example.test")
                .replace("[host.github]\n", "[host.github]\ndeployment = \"cloud\"\n"),
            "git_base is required",
        ),
        (good.replace("https://api.github.com", "https://ghe.example.test/api/v3"), "bare https origin"),
        (
            server.replace("deployment = \"server\"", "deployment = \"server\"\ngit_base = \"http://ghe.example.test\""),
            "git_base must be a bare https origin",
        ),
        (server.replace("deployment = \"server\"", "deployment = \"enterprise\""), "unknown variant"),
        // anonymous_public only on server (R8).
        (anon(&good), "anonymous_public is for deployment = \"server\""),
        // Limits.
        (good.replace("[host.github]\n", "[host.github]\nrest_per_hour = 20000.0\n"), "rest_per_hour must be"),
        (good.replace("[host.github]\n", "[host.github]\nrest_per_hour = 10.0\n"), "rest_per_hour must be"),
        (good.replace("[host.github]\n", "[host.github]\nuser_calls_per_hour = 0\n"), "user_calls_per_hour"),
        (good.replace("[host.github]\n", "[host.github]\npage_len = 0\n"), "page_len"),
        (good.replace("[host.github]\n", "[host.github]\ninternal_audience = \"enterprise\"\n"), "unknown variant"),
        // User tokens: canonical numeric ids, unique.
        (good.replace("account = \"11\"", "account = \"alice\""), "canonical numeric account id"),
        (good.replace("account = \"11\"", "account = \"011\""), "canonical numeric account id"),
        (
            good.replace(
                "[[principal]]",
                &format!(
                    "[[host.github.user_token]]\naccount = \"11\"\nsecret = \"file:{}\"\n\n[[principal]]",
                    dir.path().join("alice.ghu").display()
                ),
            ),
            "two github.user_token entries",
        ),
        // Links: numeric ids only, never a login (§7.8).
        (good.replace("{ gh = { id = \"11\" } }", "{ gh = \"octocat\" }"), "by login"),
        (good.replace("{ gh = { id = \"11\" } }", "{ gh = { id = \"octocat\" } }"), "not a canonical account id"),
        (good.replace("{ gh = { id = \"11\" } }", "{ gh = { id = \"011\" } }"), "not a canonical account id"),
        // `[host.github]` belongs to github hosts and is required there.
        (good.replace("kind = \"github\"", "kind = \"gitea\""), "[host.github] is for kind \"github\" only"),
        (
            {
                let s = good.find("[host.github]").unwrap();
                let e = good.find("[[principal]]").unwrap();
                let mut t = good.clone();
                t.replace_range(s..e, "");
                t
            },
            "[host.github] is required",
        ),
    ];
    for (text, needle) in cases {
        refused(&text, needle);
    }

    // A loose user-token secret is refused when this process syncs.
    let loose = secret(dir.path(), "bob.ghu", 0o644);
    refused(
        &good.replace(&dir.path().join("alice.ghu").display().to_string(), &loose),
        "0600",
    );
    // IdP link claims may name a GitHub host (numeric id form).
    let oidc = good
        .replace(
            "mode = \"static\"",
            "mode = \"oidc\"\n[auth.oidc]\nissuer = \"https://idp.example.test\"\naudience = \"lf\"\nprincipal_prefix = \"oidc:\"\nlink_claims = { gh = { claim = \"github_id\" } }",
        )
        .replace(
            &format!("static_tokens = \"{}\"\n", dir.path().join("tokens.json").display()),
            "",
        )
        .replace("id = \"alice\"", "id = \"oidc:alice\"");
    check(&oidc).unwrap();
    refused(
        &oidc.replace("claim = \"github_id\"", "claim = \"preferred_username\""),
        "user-editable",
    );
    // A serve-only process needs no credential, but the host still needs
    // its organisations and ids.
    let serve = good.replace("roles = [\"sync\", \"serve\"]", "roles = [\"serve\"]");
    check(&serve.replace("cred_kind = \"github_app\"", "cred_kind = \"oauth_app\"")).unwrap();
    refused(&serve.replace("id = 100\n", ""), "id is required");
    assert!(lanternfish_daemon::config::canonical_account_id(
        lanternfish_scm::caps::HostKind::GitHub,
        "583231"
    ));
    assert!(!lanternfish_daemon::config::canonical_account_id(
        lanternfish_scm::caps::HostKind::GitHub,
        "octocat"
    ));
}

/// `serve.transport`, `[serve.tls]`, `[ops]` transport and the listener
/// limits (`deploy.md` §3, threat model G1 and G2): every refusal fails
/// `check-config`, and nothing is silently ignored.
#[test]
fn transport_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    let p = tls_util::pki(&dir.path().join("pki"), &["127.0.0.1"]);
    let tls = format!(
        "[serve.tls]\ncert_file = \"{}\"\nkey_file = \"{}\"\n",
        p.cert.display(),
        p.key.display()
    );
    // `serve` gets `extra` lines, then optional tables before [auth].
    let with = |listen: &str, extra: &str, tables: &str| {
        b.replace(
            "[serve]\nlisten = \"127.0.0.1:0\"\n",
            &format!("[serve]\nlisten = \"{listen}\"\n{extra}\n{tables}\n"),
        )
    };
    let dev = "allow_dev_tokens_on_network = true\n";
    check(&with("127.0.0.1:0", "", "")).unwrap();
    // Plaintext off loopback: refused, with or without the static opt-in.
    refused(&with("0.0.0.0:18765", dev, ""), "is not loopback");
    refused(&with("10.1.2.3:18765", dev, ""), "is not loopback");
    // TLS needs its table; static tokens still need the opt-in.
    refused(
        &with("0.0.0.0:18765", "transport = \"tls\"\n", ""),
        "needs a [serve.tls]",
    );
    refused(
        &with("0.0.0.0:18765", "transport = \"tls\"\n", &tls),
        "allow_dev_tokens_on_network",
    );
    let ok_tls = with(
        "0.0.0.0:18765",
        &format!("transport = \"tls\"\n{dev}"),
        &tls,
    );
    let c = check(&ok_tls).unwrap();
    assert_eq!(c.serve.transport, Transport::Tls);
    // TLS on loopback needs no opt-in.
    check(&with("127.0.0.1:0", "transport = \"tls\"\n", &tls)).unwrap();
    // A key that is not the leaf's, or readable by others.
    let mismatched = tls.replace(
        &p.key.display().to_string(),
        &p.other_key.display().to_string(),
    );
    refused(
        &with("127.0.0.1:0", "transport = \"tls\"\n", &mismatched),
        "does not match",
    );
    std::fs::set_permissions(&p.key, std::fs::Permissions::from_mode(0o640)).unwrap();
    refused(&with("127.0.0.1:0", "transport = \"tls\"\n", &tls), "0600");
    std::fs::set_permissions(&p.key, std::fs::Permissions::from_mode(0o600)).unwrap();
    // TLS settings are never ignored.
    refused(&with("127.0.0.1:0", "", &tls), "never ignored");
    refused(
        &with("127.0.0.1:0", "", &format!("{tls}bogus = 1\n")),
        "unknown field",
    );

    // tls_proxy: loopback or private only, and a note naming the proxy.
    let proxy = |listen: &str, note: bool| {
        with(
            listen,
            &format!(
                "transport = \"tls_proxy\"\n{dev}{}",
                if note {
                    "trusted_proxy_note = \"nginx on this host, TLS 1.3, ticket OPS-1\"\n"
                } else {
                    ""
                }
            ),
            "",
        )
    };
    for ok in [
        "127.0.0.1:18765",
        "10.1.2.3:18765",
        "172.16.0.9:18765",
        "192.168.1.5:18765",
        "[fd00::1]:18765",
        "[::1]:18765",
    ] {
        check(&proxy(ok, true)).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
    }
    for bad in [
        "0.0.0.0:18765",
        "[::]:18765",
        "8.8.8.8:18765",
        "100.64.0.1:18765",
        "169.254.1.1:18765",
        "[fe80::1]:18765",
        "[::ffff:10.1.2.3]:18765",
        "[2001:db8::1]:18765",
    ] {
        refused(&proxy(bad, true), "loopback or private");
    }
    refused(&proxy("10.1.2.3:18765", false), "trusted_proxy_note");
    refused(
        &with(
            "10.1.2.3:18765",
            &format!("transport = \"tls_proxy\"\n{dev}trusted_proxy_note = \"  \"\n"),
            "",
        ),
        "trusted_proxy_note",
    );
    refused(
        &with("127.0.0.1:0", "trusted_proxy_note = \"x\"\n", ""),
        "only read with",
    );
    refused(
        &with("127.0.0.1:0", "transport = \"https\"\n", ""),
        "unknown variant",
    );

    // The operator listener: a token off loopback needs TLS or a proxy;
    // `tls` reuses [serve.tls].
    let tok = ops_secret(dir.path(), &"o".repeat(43), 0o600);
    let ops = |extra: &str, tables: &str| {
        with(
            "127.0.0.1:0",
            "",
            &format!(
                "{tables}\n[ops]\nlisten = \"0.0.0.0:18766\"\ntoken = \"file:{tok}\"\n{extra}"
            ),
        )
    };
    refused(&ops("", ""), "ops.listen 0.0.0.0:18766 is not loopback");
    refused(&ops("transport = \"tls\"\n", ""), "needs a [serve.tls]");
    let c = check(&ops("transport = \"tls\"\n", &tls)).unwrap();
    assert_eq!(c.ops.unwrap().transport, Transport::Tls);
    refused(
        &ops("transport = \"tls_proxy\"\n", ""),
        "loopback or private",
    );

    // Limits.
    let lim = |l: &str| with("127.0.0.1:0", "", &format!("[serve.limits]\n{l}\n"));
    let c = check(&lim("max_connections = 8\nmax_request_bytes = 1048576")).unwrap();
    let r = c.serve.limits.resolve(ListenerKind::Query);
    assert_eq!((r.max_connections, r.max_request_bytes), (8, 1 << 20));
    let d = check(&b).unwrap();
    let q = d.serve.limits.resolve(ListenerKind::Query);
    assert_eq!(q.max_connections, 1024);
    assert_eq!(q.header_read_timeout.as_secs(), 10);
    assert_eq!(q.request_timeout.as_secs(), 120);
    assert_eq!(q.idle_timeout.as_secs(), 60);
    assert_eq!(q.max_request_bytes, 65_536);
    assert_eq!(q.max_connection_age.as_secs(), 60);
    assert_eq!(
        d.serve.limits.resolve(ListenerKind::Ops).max_connections,
        64
    );
    refused(&lim("max_connections = 0"), "must be > 0");
    refused(&lim("idle_timeout_s = 0"), "must be > 0");
    refused(&lim("max_connection_age_s = 0"), "must be > 0");
    refused(&lim("max_connection_age_s = 86401"), "at most 86400");
    refused(&lim("max_request_bytes = 1048577"), "1 MiB");
    refused(
        &lim("header_read_timeout_s = 30\nrequest_timeout_s = 20"),
        "must not exceed",
    );
    refused(&lim("max_connections = 70000"), "at most 65536");
    refused(&lim("body_bytes = 1"), "unknown field");
    refused(
        &with(
            "127.0.0.1:0",
            "",
            "[ops]\nlisten = \"127.0.0.1:0\"\n[ops.limits]\nmax_connections = 0\n",
        ),
        "ops.limits.max_connections",
    );
    // allowed_hosts: names only.
    check(&with(
        "127.0.0.1:0",
        "allowed_hosts = [\"search.example.test\", \"search.example.test:8443\"]\n",
        "",
    ))
    .unwrap();
    refused(
        &with("127.0.0.1:0", "allowed_hosts = [\"a b\"]\n", ""),
        "allowed_hosts",
    );
}

/// R128 (review M2): every route but `/healthz` refuses a `Host` outside
/// the allowlist, so a `tls` or `tls_proxy` listener with an empty
/// `serve.allowed_hosts` and the UI off starts and then answers 403 at its
/// own name. `check-config` warns (never refuses: a proxy may rewrite
/// `Host` to 127.0.0.1, and a loopback TLS listener reached as 127.0.0.1
/// works) and prints the line to add: from `serve.ui.public_url`, else
/// `auth.oidc.resource` (in `oidc.rs`), else an example.
#[test]
fn tls_transports_without_allowed_hosts_warn() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    let p = tls_util::pki(&dir.path().join("pki"), &["127.0.0.1"]);
    let tls = format!(
        "[serve.tls]\ncert_file = \"{}\"\nkey_file = \"{}\"\n",
        p.cert.display(),
        p.key.display()
    );
    let with = |listen: &str, extra: &str, tables: &str| {
        b.replace(
            "[serve]\nlisten = \"127.0.0.1:0\"\n",
            &format!("[serve]\nlisten = \"{listen}\"\n{extra}\n{tables}\n"),
        )
    };
    let host_warnings = |text: &str| -> Vec<String> {
        check(text)
            .unwrap_or_else(|e| panic!("{e:#}"))
            .warnings()
            .into_iter()
            .filter(|w| w.contains("serve.allowed_hosts"))
            .collect()
    };
    let dev = "allow_dev_tokens_on_network = true\n";
    let proxy = "transport = \"tls_proxy\"\ntrusted_proxy_note = \"nginx on this host\"\n";
    let hosts = "allowed_hosts = [\"search.example.com\"]\n";
    let ui_off = "[serve.ui]\nenabled = false\npublic_url = \"https://code.example.test:443\"\n";
    let ui_on = "[serve.ui]\nenabled = true\npublic_url = \"https://code.example.test\"\n";
    let cases = [
        (
            "tls",
            "0.0.0.0:18765",
            format!("transport = \"tls\"\n{dev}"),
            tls.clone(),
        ),
        (
            "tls on loopback",
            "127.0.0.1:0",
            "transport = \"tls\"\n".to_string(),
            tls.clone(),
        ),
        (
            "tls_proxy",
            "10.1.2.3:18765",
            format!("{proxy}{dev}"),
            String::new(),
        ),
        (
            "tls_proxy on loopback",
            "127.0.0.1:18765",
            proxy.to_string(),
            String::new(),
        ),
    ];
    for (what, listen, extra, tables) in &cases {
        // Empty list, no UI: one warning naming the transport and the
        // example line to add.
        let w = host_warnings(&with(listen, extra, tables));
        assert_eq!(w.len(), 1, "{what}: {w:?}");
        let mode = if what.starts_with("tls_proxy") {
            "tls_proxy"
        } else {
            "tls"
        };
        assert!(
            w[0].contains(&format!("serve.transport = \"{mode}\"")),
            "{what}: {w:?}"
        );
        assert!(w[0].contains("403"), "{what}: {w:?}");
        assert!(
            w[0].contains("allowed_hosts = [\"search.example.com\"]"),
            "{what}: {w:?}"
        );
        // A public URL with the UI off: its authority, default port dropped.
        let w = host_warnings(&with(listen, extra, &format!("{tables}{ui_off}")));
        assert_eq!(w.len(), 1, "{what}: {w:?}");
        assert!(
            w[0].contains("allowed_hosts = [\"code.example.test\"]"),
            "{what}: {w:?}"
        );
        // A list, or the UI on (its public authority is allowed): none.
        assert!(
            host_warnings(&with(listen, &format!("{extra}{hosts}"), tables)).is_empty(),
            "{what}"
        );
        assert!(
            host_warnings(&with(listen, extra, &format!("{tables}{ui_on}"))).is_empty(),
            "{what}"
        );
    }
    // Plain loopback needs no list.
    assert!(host_warnings(&with("127.0.0.1:0", "", "")).is_empty());
}

/// D42 content rules from `[index]`: the 2 MiB default, a configured cap
/// and glob lists, and refusals that name the key, the pattern and the
/// broken glob rule.
#[test]
fn content_rules_config() {
    let dir = tempfile::tempdir().unwrap();
    let b = base(dir.path());
    let with_index = |index: &str| format!("{b}\n[index]\n{index}\n");
    let r = check(&b).unwrap().content_rules().unwrap();
    assert_eq!(r.max_file_size, lanternfish_core::DEFAULT_MAX_CONTENT_BYTES);
    assert!(!r.has_globs());
    let c = check(&with_index(
        "max_content_bytes = 1048576\n\
         always_index_content = [\"big/**\"]\n\
         never_index_content = [\"vendor/**\", \"**/*.min.js\"]",
    ))
    .unwrap();
    let r = c.content_rules().unwrap();
    assert_eq!(r.max_file_size, 1 << 20);
    assert_eq!(r.spec().always_index_content, ["big/**"]);
    assert_eq!(r.spec().never_index_content, ["vendor/**", "**/*.min.js"]);
    assert_ne!(
        r.fingerprint(),
        lanternfish_core::SkipRules::LEGACY_D2.fingerprint()
    );
    refused(
        &with_index("max_content_bytes = 0"),
        "max_content_bytes = 0",
    );
    refused(
        &with_index("max_content_bytes = 16777217"),
        "max_content_bytes = 16777217",
    );
    refused(
        &with_index("never_index_content = [\"ok/**\", \"src/{a\"]"),
        "index.never_index_content[1] = \"src/{a\": rule: unbalanced_brace",
    );
    let many: Vec<String> = (0..257).map(|i| format!("\"d{i}/**\"")).collect();
    refused(
        &with_index(&format!("always_index_content = [{}]", many.join(","))),
        "always_index_content: 257 patterns (at most 256)",
    );
}
