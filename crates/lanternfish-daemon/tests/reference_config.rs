//! `docs/reference-config.md` documents exactly the config the daemon
//! accepts (design `deploy.md` §5.1).
//!
//! The key list is not hand-maintained: each table's keys are read from
//! its serde struct (`deserialize_struct` receives the struct's field
//! names, after renames), and enum values from `deserialize_enum`. A new
//! field, a renamed field or a new enum value fails here until the
//! reference documents it. A new nested table appears first as a new field
//! of its parent, which must be documented; its own keys then need a row in
//! `TABLES` below. The untagged value forms (`require_claims`,
//! `server_access_levels`, `links`) cannot be reflected and are listed by
//! hand.

use std::collections::{BTreeMap, BTreeSet};

use lanternfish_daemon::ado::AdoHostConfig;
use lanternfish_daemon::config::*;
use lanternfish_daemon::github::{
    GitHubDeployment, GitHubHostConfig, GitHubOrgConfig, GitHubUserToken, InternalAudienceConfig,
};
use lanternfish_daemon::gitlab::GitLabHostConfig;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};

/// What a type's `Deserialize` impl asks for first.
#[derive(Debug, Default)]
struct Shape {
    fields: Option<&'static [&'static str]>,
    variants: Option<&'static [&'static str]>,
}

struct Grab<'a>(&'a mut Shape);

impl<'de> Deserializer<'de> for Grab<'_> {
    type Error = de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom("not a struct or enum"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.fields = Some(fields);
        Err(de::Error::custom("grabbed"))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        variants: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.variants = Some(variants);
        Err(de::Error::custom("grabbed"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map identifier ignored_any
    }
}

fn shape<T: for<'de> Deserialize<'de>>() -> Shape {
    let mut s = Shape::default();
    let _ = T::deserialize(Grab(&mut s));
    s
}

fn fields<T: for<'de> Deserialize<'de>>() -> Vec<&'static str> {
    shape::<T>().fields.expect("a struct").to_vec()
}

fn variants<T: for<'de> Deserialize<'de>>() -> Vec<&'static str> {
    shape::<T>().variants.expect("an enum").to_vec()
}

/// Every table of the config: its path as the reference's headings write
/// it (map keys as `*`) and its keys.
fn tables() -> BTreeMap<&'static str, Vec<&'static str>> {
    BTreeMap::from([
        ("", fields::<Config>()),
        ("log", fields::<LogConfig>()),
        ("serve", fields::<ServeConfig>()),
        ("serve.ui", fields::<UiConfig>()),
        ("serve.ui.oidc", fields::<UiOidcConfig>()),
        ("serve.tls", fields::<TlsConfig>()),
        ("serve.limits", fields::<LimitsConfig>()),
        ("serve.api_search", fields::<ApiSearchConfig>()),
        ("serve.tools", fields::<ToolsConfig>()),
        ("serve.in_flight", fields::<InFlightConfig>()),
        ("serve.rank", fields::<RankSection>()),
        ("ops", fields::<OpsConfig>()),
        ("ops.limits", fields::<LimitsConfig>()),
        ("receiver", fields::<ReceiverConfig>()),
        ("auth", fields::<AuthConfig>()),
        ("auth.oidc", fields::<OidcConfig>()),
        ("auth.oidc.require_claims.*", fields::<ContainsClaim>()),
        ("auth.oidc.link_claims.*", fields::<LinkClaimConfig>()),
        ("perms", fields::<PermsConfig>()),
        ("sync", fields::<SyncConfig>()),
        ("index", fields::<IndexConfig>()),
        ("index.compact", fields::<CompactConfig>()),
        ("index.nav", fields::<NavConfig>()),
        ("index.scrub", fields::<ScrubConfig>()),
        ("host", fields::<HostConfig>()),
        ("host.sync_identity", fields::<SyncIdentity>()),
        ("host.repo", fields::<PlainRepoConfig>()),
        ("host.bbc", fields::<BbcHostConfig>()),
        ("host.bbc.user_token", fields::<BbcUserToken>()),
        ("host.ado", fields::<AdoHostConfig>()),
        ("host.github", fields::<GitHubHostConfig>()),
        ("host.github.org", fields::<GitHubOrgConfig>()),
        ("host.github.user_token", fields::<GitHubUserToken>()),
        ("host.gitlab", fields::<GitLabHostConfig>()),
        // Untagged enums: by hand (`ServerAccessConfig::Groups`,
        // `LinkTarget::Id`).
        ("host.ado.server_access_levels", vec!["stakeholder_groups"]),
        ("principal", fields::<PrincipalConfig>()),
        ("principal.links.*", vec!["id"]),
        ("grant", fields::<GrantConfig>()),
        ("secrets", fields::<SecretsConfig>()),
        ("history", fields::<HistoryConfig>()),
        ("deps", fields::<DepsConfig>()),
        ("scip", fields::<ScipConfig>()),
        ("quickstart", fields::<QuickstartConfig>()),
    ])
}

/// `(table, key)` of every enum-valued key and its accepted values.
fn enums() -> Vec<(&'static str, &'static str, Vec<&'static str>)> {
    vec![
        ("", "roles", variants::<Role>()),
        ("log", "format", variants::<LogFormat>()),
        ("log", "level", variants::<LogLevel>()),
        ("auth", "mode", variants::<AuthMode>()),
        ("serve", "transport", variants::<Transport>()),
        ("ops", "transport", variants::<Transport>()),
        (
            "serve.api_search",
            "on_incomplete",
            variants::<PartialMode>(),
        ),
        ("serve.tools", "on_incomplete", variants::<PartialMode>()),
        (
            "serve.rank",
            "default_order",
            variants::<lanternfish_server::rank::Order>(),
        ),
        (
            "serve.rank",
            "profile",
            variants::<lanternfish_server::rank::ProfileSetting>(),
        ),
        (
            "serve.ui.oidc",
            "token_endpoint_auth",
            variants::<TokenEndpointAuth>(),
        ),
        (
            "host.repo",
            "visibility",
            variants::<RepoVisibilityConfig>(),
        ),
        ("principal", "kind", variants::<PrincipalKindConfig>()),
        ("host.github", "deployment", variants::<GitHubDeployment>()),
        (
            "host.github",
            "internal_audience",
            variants::<InternalAudienceConfig>(),
        ),
        ("index", "on_format_mismatch", variants::<FormatMismatch>()),
        ("index", "content_verify", variants::<ContentVerifyMode>()),
    ]
}

/// The reference: `(table, key) -> row text`, from headings that name a
/// table (`` `[path]` ``, `` `[[path]]` ``, `<placeholder>` segments as
/// `*`, "Top level" as the root) and rows whose first cell is a backticked
/// key.
fn documented(md: &str) -> BTreeMap<(String, String), String> {
    let mut out = BTreeMap::new();
    let mut table: Option<String> = None;
    let mut in_code = false;
    for line in md.lines() {
        if line.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        if line.starts_with('#') {
            let h = line.trim_start_matches('#').trim();
            table = if h == "Top level" {
                Some(String::new())
            } else if let Some(p) = h
                .strip_prefix("`[")
                .and_then(|p| p.strip_suffix("]`"))
                .map(|p| p.trim_start_matches('[').trim_end_matches(']'))
            {
                Some(
                    p.split('.')
                        .map(|seg| if seg.starts_with('<') { "*" } else { seg })
                        .collect::<Vec<_>>()
                        .join("."),
                )
            } else {
                None
            };
            continue;
        }
        let (Some(t), Some(rest)) = (&table, line.strip_prefix("| `")) else {
            continue;
        };
        let Some((key, _)) = rest.split_once('`') else {
            continue;
        };
        let prev = out.insert((t.clone(), key.to_string()), line.to_string());
        assert!(prev.is_none(), "[{t}] {key} is documented twice");
    }
    out
}

fn reference() -> String {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/reference-config.md"
    );
    std::fs::read_to_string(p).expect("docs/reference-config.md")
}

#[test]
fn every_config_key_is_documented_and_nothing_else() {
    let docs = documented(&reference());
    let want: BTreeSet<(String, String)> = tables()
        .into_iter()
        .flat_map(|(t, ks)| ks.into_iter().map(move |k| (t.to_string(), k.to_string())))
        .collect();
    let have: BTreeSet<(String, String)> = docs.keys().cloned().collect();
    let missing: Vec<_> = want.difference(&have).collect();
    let stale: Vec<_> = have.difference(&want).collect();
    assert!(
        missing.is_empty(),
        "config keys missing from docs/reference-config.md: {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "docs/reference-config.md documents keys the config does not have: {stale:?}"
    );
}

#[test]
fn every_enum_value_is_documented() {
    let docs = documented(&reference());
    for (t, k, vs) in enums() {
        let row = &docs[&(t.to_string(), k.to_string())];
        for v in vs {
            assert!(
                row.contains(&format!("`\"{v}\"`")),
                "[{t}] {k}: value {v:?} is not documented in: {row}"
            );
        }
    }
}

/// The extraction above is not vacuous: a key dropped from the reference
/// is reported.
#[test]
fn a_missing_row_is_detected() {
    let md = reference().replace("| `leeway_s` |", "| leeway_s |");
    let docs = documented(&md);
    assert!(!docs.contains_key(&("auth.oidc".to_string(), "leeway_s".to_string())));
    assert!(docs.contains_key(&("auth.oidc".to_string(), "issuer".to_string())));
    assert!(docs.contains_key(&(String::new(), "data_dir".to_string())));
    assert!(docs.contains_key(&("host.bbc.user_token".to_string(), "account".to_string())));
    assert!(docs.contains_key(&("principal.links.*".to_string(), "id".to_string())));
}

/// Every TOML example in the reference deserializes as a `Config` (unknown
/// keys and wrong types fail; the semantic checks of `check-config` need
/// real files and are not run here).
#[test]
fn examples_parse() {
    let md = reference();
    let mut blocks = Vec::new();
    let mut cur: Option<String> = None;
    for line in md.lines() {
        match (&mut cur, line) {
            (None, "```toml") => cur = Some(String::new()),
            (Some(b), "```") => {
                blocks.push(std::mem::take(b));
                cur = None;
            }
            (Some(b), l) => {
                b.push_str(l);
                b.push('\n');
            }
            _ => {}
        }
    }
    assert!(blocks.len() >= 2, "expected the reference's examples");
    for b in blocks {
        let c: Config = toml::from_str(&b).unwrap_or_else(|e| panic!("{e}\n{b}"));
        assert!(!c.data_dir.as_os_str().is_empty());
    }
}

/// The quick start's generated config (design `install.md` §8.1 item 4)
/// uses only documented keys, at every table it writes.
#[test]
fn the_quick_start_config_uses_documented_keys_only() {
    use lanternfish_daemon::quickstart::{RepoEntry, Spec, render};
    let spec = Spec {
        port: 8765,
        disk_floor_gb: 5,
        local: vec![RepoEntry {
            path: "api".into(),
            url: "git://127.0.0.1:9418/api/.git".into(),
            default_branch: None,
        }],
        urls: vec![RepoEntry {
            path: "git.example.test/org/repo".into(),
            url: "https://git.example.test/org/repo.git".into(),
            default_branch: None,
        }],
        skipped: 2,
    };
    let text = render(
        &spec,
        std::path::Path::new("/etc/lanternfish"),
        std::path::Path::new("/var/lib/lanternfish"),
    );
    let docs = documented(&reference());
    fn walk(t: &toml::Table, path: &str, docs: &BTreeMap<(String, String), String>, n: &mut usize) {
        for (k, v) in t {
            assert!(
                docs.contains_key(&(path.to_string(), k.clone())),
                "[{path}] {k} is written by quickstart init but not documented"
            );
            *n += 1;
            let sub = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            match v {
                toml::Value::Table(t) => walk(t, &sub, docs, n),
                toml::Value::Array(a) => {
                    for x in a {
                        if let toml::Value::Table(t) = x {
                            walk(t, &sub, docs, n);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut n = 0;
    walk(&toml::from_str(&text).unwrap(), "", &docs, &mut n);
    assert!(n > 30, "{n} keys walked");
    // The walk is not vacuous: an undocumented key is caught.
    let mut bad: toml::Table = toml::from_str(&text).unwrap();
    bad["serve"]
        .as_table_mut()
        .unwrap()
        .insert("not_a_key".into(), toml::Value::Boolean(true));
    let caught = std::panic::catch_unwind(|| walk(&bad, "", &docs, &mut 0));
    assert!(caught.is_err());
}

/// The reference's quick-start example is exactly what the generator
/// writes for one working copy (minus its header comment).
#[test]
fn the_quick_start_example_is_the_generator_output() {
    use lanternfish_daemon::quickstart::{RepoEntry, Spec, render};
    let md = reference();
    let start = md
        .find("## Example: the quick start")
        .expect("quick-start example");
    let block = &md[start..];
    let b = block.find("```toml\n").unwrap() + "```toml\n".len();
    let example = &block[b..b + block[b..].find("```").unwrap()];
    let text = render(
        &Spec {
            port: 8765,
            disk_floor_gb: 5,
            local: vec![RepoEntry {
                path: "api".into(),
                url: "git://127.0.0.1:9418/api/.git".into(),
                default_branch: None,
            }],
            urls: Vec::new(),
            skipped: 0,
        },
        std::path::Path::new("/etc/lanternfish"),
        std::path::Path::new("/var/lib/lanternfish"),
    );
    let body: String = text
        .lines()
        .skip_while(|l| l.starts_with('#'))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(example, body);
}
