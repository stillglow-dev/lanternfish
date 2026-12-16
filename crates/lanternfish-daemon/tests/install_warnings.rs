//! R153 (R142 audit B, L1 and L2): `check-config` notices that serve a
//! container install. Warnings only; none of these refuses a config.
//! They run `Config::parse` and `warnings()`, which read no secret.

use lanternfish_daemon::config::Config;

const BASE: &str = r#"data_dir = "/var/lib/lanternfish"
roles = ["serve", "sync"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://idp.example.test/realms/r"
resource = "https://lf.example.test/mcp"
principal_claim = "oid"
principal_prefix = "oidc:"
"#;

fn warnings(text: &str) -> Vec<String> {
    Config::parse(text).unwrap().warnings()
}

fn with_audience(audience: &str, extra_oidc: &str, ui_client: &str) -> String {
    format!(
        "{BASE}audience = \"{audience}\"\n{extra_oidc}\n\
         [serve.ui]\nenabled = true\npublic_url = \"https://lf.example.test\"\n\
         [serve.ui.oidc]\nclient_id = \"{ui_client}\"\nscopes = [\"openid\"]\n"
    )
}

#[test]
fn env_secret_handles_warn_by_key_never_by_value() {
    let ops = |secret: &str| {
        format!(
            "{BASE}audience = \"https://lf.example.test/mcp\"\n\
             [ops]\nlisten = \"127.0.0.1:18766\"\ntoken = \"{secret}\"\n"
        )
    };
    let w = warnings(&ops("env:LF_SUPER_SECRET_NAME"));
    let hit: Vec<_> = w.iter().filter(|x| x.contains("env:")).collect();
    assert_eq!(hit.len(), 1, "{w:?}");
    assert!(hit[0].contains("ops.token") && hit[0].contains("docker inspect"));
    let w = warnings(&ops("file:/run/secrets/ops.token"));
    assert!(!w.iter().any(|x| x.contains("env:")), "{w:?}");

    let host = format!(
        "{BASE}audience = \"https://lf.example.test/mcp\"\n\
         [[host]]\nid = \"bb\"\nkind = \"bbc\"\nbase_url = \"https://api.bitbucket.org/2.0\"\n\
         [host.sync_identity]\ncred_kind = \"bbc_api_token\"\nsecret = \"env:BBC_TOKEN\"\n"
    );
    let w = warnings(&host);
    assert!(
        w.iter()
            .any(|x| x.contains("env:") && x.contains("host bb: sync_identity.secret")),
        "{w:?}"
    );
}

#[test]
fn broad_or_shared_audience_warns_without_azp_allowlist() {
    let has = |w: &[String]| {
        w.iter()
            .any(|x| x.contains("auth.oidc.audience") && x.contains("azp_allowlist is empty"))
    };
    let w = warnings(&with_audience("account", "", "lf-ui"));
    assert!(has(&w), "{w:?}");
    let w = warnings(&with_audience("lf-ui", "", "lf-ui"));
    assert!(has(&w), "{w:?}");
    // R142 final B, LOW-1: Okta's default authorization server puts
    // `api://default` in every access token it mints, for every app.
    for aud in ["api://default", "API://Default"] {
        let w = warnings(&with_audience(aud, "", "lf-ui"));
        assert!(
            w.iter()
                .any(|x| x.contains("auth.oidc.audience") && x.contains("Okta")),
            "{aud}: {w:?}"
        );
    }
    let w = warnings(&with_audience("https://lf.example.test/mcp", "", "lf-ui"));
    assert!(!has(&w), "{w:?}");
    // With an allowlist the operator has pinned the client: no notice.
    let w = warnings(&with_audience(
        "account",
        "azp_allowlist = [\"lf-ui\"]",
        "lf-ui",
    ));
    assert!(!has(&w), "{w:?}");
}

#[test]
fn github_env_secret_handles_warn_by_key_never_by_value() {
    let gh = |hooks: &str, user: &str| {
        format!(
            "{BASE}audience = \"https://lf.example.test/mcp\"\n\
             [[host]]\nid = \"gh\"\nkind = \"github\"\nbase_url = \"https://api.github.com\"\n\
             [host.sync_identity]\ncred_kind = \"github_app\"\nsecret = \"file:/run/secrets/app.pem\"\n\
             [host.github]\napp_id = \"Iv23liEXAMPLE\"\n\
             [host.github.hooks_identity]\ncred_kind = \"github_app\"\nsecret = \"{hooks}\"\n\
             [[host.github.org]]\nlogin = \"acme\"\nid = 100\n\
             [[host.github.user_token]]\naccount = \"11\"\nsecret = \"{user}\"\n"
        )
    };
    let w = warnings(&gh("env:GH_HOOKS_SECRET_NAME", "env:GH_USER_SECRET_NAME"));
    let env: Vec<_> = w.iter().filter(|x| x.contains("env:")).collect();
    assert_eq!(env.len(), 2, "{w:?}");
    assert!(
        env.iter()
            .any(|x| x.contains("host gh: github.hooks_identity.secret")),
        "{w:?}"
    );
    assert!(
        env.iter()
            .any(|x| x.contains("host gh: github.user_token 11 secret")),
        "{w:?}"
    );
    assert!(!w.iter().any(|x| x.contains("SECRET_NAME")), "{w:?}");
    let w = warnings(&gh("file:/run/secrets/h", "file:/run/secrets/u"));
    assert!(!w.iter().any(|x| x.contains("env:")), "{w:?}");
}
