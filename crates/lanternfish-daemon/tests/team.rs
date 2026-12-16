//! R124 slice 3 (`docs/design/team-eval.md` §2, §5.1 slice 3): the quick
//! start's team certificate, `quickstart init --team`, and the member
//! bundle `principal add` and `rotate` print. The certificate and the
//! bundle are checked with lfrg's own code (`lanternfish_client::pin`,
//! `lanternfish_client::setup`), which is what a member runs.

use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use lanternfish_daemon::config::{Config, Transport};
use lanternfish_daemon::enroll_cli::{self, AddArgs};
use lanternfish_daemon::quickstart::{self, InitOpts, TeamOpts};
use lanternfish_daemon::selfcert;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::store::{HostRecord, Store};
use rustls::pki_types::UnixTime;

const DAY: i64 = 86_400_000;
const NAME: &str = "search.corp.example";

fn private(p: &Path, body: &[u8]) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn now_s() -> i64 {
    UnixMillis::now().0 / 1000
}

fn at(s: i64) -> UnixTime {
    UnixTime::since_unix_epoch(std::time::Duration::from_secs(s as u64))
}

fn date(days: i64) -> String {
    lanternfish_daemon::config::ms_date(UnixMillis::now().0 + days * DAY)
}

// ------------------------------------------------------ the certificate

/// Re-review R-H1: the served certificate is a leaf, never a CA. lfrg's
/// own self-signed pin rule (`rustls-webpki`: CA:TRUE is refused as an
/// end entity; serverAuth; valid now; the bundle host among the SANs and
/// no other DNS name but localhost) accepts it, and the encoded
/// extensions are exactly the leaf set.
#[test]
fn team_cert_is_not_a_ca() {
    let now = now_s();
    let c = selfcert::generate(NAME, now).unwrap();
    lanternfish_client::pin::check_self_signed(&c.der, NAME, at(now)).unwrap();
    let has = |want: &[u8]| c.der.windows(want.len()).any(|w| w == want);
    // basicConstraints, critical, CA:FALSE (an empty SEQUENCE).
    assert!(has(&[
        0x30, 0x0C, 0x06, 0x03, 0x55, 0x1D, 0x13, 0x01, 0x01, 0xFF, 0x04, 0x02, 0x30, 0x00
    ]));
    // keyUsage, critical, digitalSignature only.
    assert!(has(&[
        0x30, 0x0E, 0x06, 0x03, 0x55, 0x1D, 0x0F, 0x01, 0x01, 0xFF, 0x04, 0x04, 0x03, 0x02, 0x07,
        0x80
    ]));
    // extendedKeyUsage serverAuth.
    assert!(has(&[
        0x06, 0x03, 0x55, 0x1D, 0x25, 0x04, 0x0C, 0x30, 0x0A, 0x06, 0x08, 0x2B, 0x06, 0x01, 0x05,
        0x05, 0x07, 0x03, 0x01
    ]));
    // No other name: lfrg refuses a pin for a host the certificate does
    // not name.
    assert!(lanternfish_client::pin::check_self_signed(&c.der, "other.example", at(now)).is_err());
}

/// 825 days (review L7: never expires inside a trial), from an hour back,
/// and not one second more: Apple platforms refuse a TLS server
/// certificate whose notAfter - notBefore exceeds 825 days, self-signed
/// ones included, so Safari members could not even click through.
#[test]
fn team_cert_validity_is_825_days() {
    let now = now_s();
    let c = selfcert::generate(NAME, now).unwrap();
    let check = |t: i64| lanternfish_client::pin::check_self_signed(&c.der, NAME, at(t));
    let nb = now - 3600;
    check(nb + 1).unwrap();
    check(nb + 825 * 86_400 - 1).unwrap();
    assert!(
        check(nb + 825 * 86_400 + 1)
            .unwrap_err()
            .contains("expired")
    );
    assert!(check(nb - 1).unwrap_err().contains("not valid yet"));
}

/// An IPv4 `--name` is an IP SAN, which lfrg accepts for that address.
#[test]
fn team_cert_for_an_address_names_it_as_an_ip() {
    let now = now_s();
    let c = selfcert::generate("10.0.0.5", now).unwrap();
    lanternfish_client::pin::check_self_signed(&c.der, "10.0.0.5", at(now)).unwrap();
    assert!(lanternfish_client::pin::check_self_signed(&c.der, "10.0.0.6", at(now)).is_err());
}

/// The daemon's own TLS loader (`[serve.tls]`, which also checks that
/// the key is the leaf's) takes the pair, and the pin is the SHA-256 of
/// the DER, as lfrg computes it.
#[test]
fn team_cert_loads_and_its_pin_is_the_der_sha256() {
    let d = tempfile::tempdir().unwrap();
    let c = selfcert::generate(NAME, now_s()).unwrap();
    let (cert, key) = (d.path().join("tls.crt"), d.path().join("tls.key"));
    private(&cert, c.cert_pem.as_bytes());
    private(&key, c.key_pem.as_bytes());
    lanternfish_daemon::tls::server_config(&lanternfish_daemon::config::TlsConfig {
        cert_file: cert.clone(),
        key_file: key,
        client_ca_file: None,
    })
    .unwrap();
    let pin = selfcert::leaf_pin(&cert).unwrap();
    assert_eq!(pin, selfcert::pin_of(&c.der));
    assert_eq!(
        pin,
        format!(
            "sha256/{}",
            lanternfish_client::pin::fingerprint(&ring_sha256(&c.der))
                .trim_start_matches("sha256/")
        )
    );
    // Two certificates never share a key or a pin.
    let c2 = selfcert::generate(NAME, now_s()).unwrap();
    assert_ne!(selfcert::pin_of(&c2.der), pin);
    assert_ne!(c2.key_pem, c.key_pem);
    // Debug never shows the key.
    assert!(!format!("{c:?}").contains("PRIVATE"));
}

/// A real handshake with the daemon's TLS config: what lfrg's `setup`
/// probe sees is the generated leaf, and its pin rule classifies it as a
/// self-signed pin (not a chain), accepted for the name.
#[test]
fn team_cert_in_a_handshake_is_what_lfrg_setup_pins() {
    let d = tempfile::tempdir().unwrap();
    let c = selfcert::generate("localhost", now_s()).unwrap();
    let (cert, key) = (d.path().join("tls.crt"), d.path().join("tls.key"));
    private(&cert, c.cert_pem.as_bytes());
    private(&key, c.key_pem.as_bytes());
    let server = lanternfish_daemon::tls::server_config(&lanternfish_daemon::config::TlsConfig {
        cert_file: cert,
        key_file: key,
        client_ca_file: None,
    })
    .unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let t = std::thread::spawn(move || {
        let (mut tcp, _) = l.accept().unwrap();
        let mut conn = rustls::ServerConnection::new(server).unwrap();
        let _ = conn.complete_io(&mut tcp);
    });
    let p = lanternfish_client::pin::probe("127.0.0.1", port).unwrap();
    t.join().unwrap();
    assert_eq!(p.leaf, c.der);
    assert!(p.intermediates.is_empty());
    let chain =
        lanternfish_client::pin::classify(&p, "localhost", &ring_sha256(&c.der), None).unwrap();
    assert!(!chain, "a self-signed pin, never a trust anchor");
    let mut wrong = ring_sha256(&c.der);
    wrong[0] ^= 1;
    assert!(lanternfish_client::pin::classify(&p, "localhost", &wrong, None).is_err());
}

fn ring_sha256(b: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, b);
    d.as_ref().try_into().unwrap()
}

// ------------------------------------------------------ init --team

/// A private conf directory, a data_dir beside it.
fn conf_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let c = d.path().join("conf");
    std::fs::DirBuilder::new().mode(0o700).create(&c).unwrap();
    let data = d.path().join("data");
    (d, c, data)
}

fn opts(conf: &Path, data: &Path) -> InitOpts {
    InitOpts {
        conf: conf.to_path_buf(),
        port: 8443,
        local: false,
        git_port: 9418,
        urls: Vec::new(),
        disk_floor_gb: 5,
        rotate_token: false,
        // The test reads the config where it was written.
        conf_mount: conf.to_path_buf(),
        data_dir: data.to_path_buf(),
    }
}

fn gitlab_team() -> TeamOpts {
    TeamOpts {
        name: NAME.into(),
        gitlab: Some("https://gitlab.corp.example".into()),
        ..Default::default()
    }
}

/// The framed team input `quickstart.sh` writes.
fn input(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut v = b"lf-team-input 1\n".to_vec();
    for (n, b) in files {
        v.extend(format!("file {n} {}\n", b.len()).as_bytes());
        v.extend_from_slice(b);
        v.push(b'\n');
    }
    v.extend(b"end\n");
    v
}

const GL_TOKEN: &[u8] = b"glpat-0123456789abcdefghij\n";

fn init(
    conf: &Path,
    data: &Path,
    team: &TeamOpts,
    files: &[(&str, &[u8])],
) -> anyhow::Result<quickstart::TeamSummary> {
    quickstart::init_team(&opts(conf, data), team, &mut input(files).as_slice())
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

/// Design §2.1 and smoke step 1: the SAN, `public_url` and
/// `allowed_hosts` all derive from `--name` and agree (otherwise the UI
/// answers 400 and `/mcp` 403), the transport is in-process TLS with the
/// generated pair, and the config passes check-config.
#[test]
fn team_init_san_public_url_and_allowed_hosts_agree() {
    let (_d, conf, data) = conf_dir();
    let s = init(&conf, &data, &gitlab_team(), &[("gitlab.token", GL_TOKEN)]).unwrap();
    assert_eq!(s.url, format!("https://{NAME}:8443"));
    let cfg = Config::load(&conf.join("lanternfish.toml")).unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.serve.transport, Transport::Tls);
    assert!(cfg.serve.allow_dev_tokens_on_network);
    assert_eq!(cfg.serve.allowed_hosts, vec![NAME.to_string()]);
    let public = cfg.serve.ui.as_ref().unwrap().public_url.clone().unwrap();
    assert_eq!(public, s.url);
    let tls = cfg.serve.tls.as_ref().unwrap();
    let der = lanternfish_daemon::tls::read_certs("cert", &tls.cert_file).unwrap();
    lanternfish_client::pin::check_self_signed(der[0].as_ref(), NAME, at(now_s())).unwrap();
    assert_eq!(s.pin, selfcert::leaf_pin(&tls.cert_file).unwrap());
    // The `Host` a browser sends for public_url is the UI's authority, and
    // the bare name is what /mcp allows (rmcp matches any port for it).
    let u = lanternfish_server::web::url::PublicUrl::parse(&public).unwrap();
    assert_eq!(u.authority(), format!("{NAME}:8443"));
    // [ops] stays on loopback.
    assert!(cfg.ops.as_ref().unwrap().listen.ip().is_loopback());
    for f in [
        "tls.key",
        "enroll.key",
        "gitlab.token",
        "ops.token",
        "tokens.json",
    ] {
        assert_eq!(mode(&conf.join("secrets").join(f)), 0o600, "{f}");
    }
    assert_eq!(
        std::fs::read(conf.join("secrets/gitlab.token")).unwrap(),
        b"glpat-0123456789abcdefghij"
    );
    assert_eq!(
        std::fs::read(conf.join("secrets/enroll.key"))
            .unwrap()
            .len(),
        32
    );
}

/// Review L7 / design §2.1: no shared token, no all-repo grant. The
/// token file is empty and there is no `[[principal]]` or `[[grant]]`:
/// the operator enrolls themself like any member.
#[test]
fn team_init_has_no_principal_no_grant_and_an_empty_token_file() {
    let (_d, conf, data) = conf_dir();
    // A solo quick start's sign-in token in the same conf is removed.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(conf.join("secrets"))
        .unwrap();
    private(&conf.join("secrets/signin.token"), b"x");
    init(&conf, &data, &gitlab_team(), &[("gitlab.token", GL_TOKEN)]).unwrap();
    let text = std::fs::read_to_string(conf.join("lanternfish.toml")).unwrap();
    assert!(!text.contains("[[principal]]") && !text.contains("[[grant]]"));
    assert!(!text.contains("published_loopback"));
    let tokens =
        lanternfish_daemon::config::load_static_tokens(&conf.join("secrets/tokens.json")).unwrap();
    assert!(tokens.is_empty());
    assert!(!conf.join("secrets/signin.token").exists());
    assert!(quickstart::token(&conf).is_err());
}

/// The certificate and the enrollment key survive a re-run (members'
/// pins and tokens keep working); `--rotate-cert` makes a new
/// certificate; another `--name` without it is refused.
#[test]
fn team_init_keeps_the_certificate_and_key_across_runs() {
    let (_d, conf, data) = conf_dir();
    let gl = [("gitlab.token", GL_TOKEN)];
    let a = init(&conf, &data, &gitlab_team(), &gl).unwrap();
    let key = std::fs::read(conf.join("secrets/enroll.key")).unwrap();
    let b = init(&conf, &data, &gitlab_team(), &gl).unwrap();
    assert!(a.new_cert && !b.new_cert);
    assert_eq!(a.pin, b.pin);
    assert_eq!(std::fs::read(conf.join("secrets/enroll.key")).unwrap(), key);
    let other = TeamOpts {
        name: "other.corp.example".into(),
        ..gitlab_team()
    };
    let e = init(&conf, &data, &other, &gl).unwrap_err();
    assert!(format!("{e:#}").contains("--rotate-cert"), "{e:#}");
    let c = init(
        &conf,
        &data,
        &TeamOpts {
            rotate_cert: true,
            ..other
        },
        &gl,
    )
    .unwrap();
    assert!(c.new_cert && c.pin != a.pin);
    assert_eq!(std::fs::read(conf.join("secrets/enroll.key")).unwrap(), key);
    assert_eq!(quickstart::fingerprint(&conf).unwrap(), c.pin);
}

/// Design answer 1 (UX #7): `--trial-ends` defaults to 30 days, is kept
/// on a re-run without it, and is refused when past or more than 90
/// days ahead.
#[test]
fn team_trial_ends_defaults_to_30_days_and_caps_at_90() {
    let (_d, conf, data) = conf_dir();
    let gl = [("gitlab.token", GL_TOKEN)];
    let s = init(&conf, &data, &gitlab_team(), &gl).unwrap();
    assert_eq!(s.trial_ends, date(30));
    let set = |t: &str| TeamOpts {
        trial_ends: Some(t.into()),
        ..gitlab_team()
    };
    let s = init(&conf, &data, &set(&date(60)), &gl).unwrap();
    assert_eq!(s.trial_ends, date(60));
    // Kept on a plain re-run.
    let s = init(&conf, &data, &gitlab_team(), &gl).unwrap();
    assert_eq!(s.trial_ends, date(60));
    let cfg = Config::load(&conf.join("lanternfish.toml")).unwrap();
    assert_eq!(cfg.auth.trial_ends.as_deref(), Some(date(60).as_str()));
    for bad in [date(92), date(-1), "2027-02-30".into(), "soon".into()] {
        assert!(init(&conf, &data, &set(&bad), &gl).is_err(), "{bad}");
    }
    // Review LOW-2: an earlier trial end than the kept one is refused
    // (tokens already issued keep their expiry, so "every member token
    // expires by then" would be false); it names how to end sooner.
    let e = format!(
        "{:#}",
        init(&conf, &data, &set(&date(40)), &gl).unwrap_err()
    );
    assert!(
        e.contains("earlier") && e.contains("principal revoke"),
        "{e}"
    );
    assert_eq!(
        Config::load(&conf.join("lanternfish.toml"))
            .unwrap()
            .auth
            .trial_ends
            .as_deref(),
        Some(date(60).as_str())
    );
    // The 3-day warning (a fresh conf: nothing kept).
    let (_d, conf, data) = conf_dir();
    let s = init(&conf, &data, &set(&date(2)), &gl).unwrap();
    let lines = quickstart::team_summary_lines(&s, UnixMillis::now().0);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("warning: the trial ends")),
        "{lines:?}"
    );
}

/// Design answer 5: `--gitlab` writes guide §2.2.2's host; `--ca-file`
/// adds `ca_file`; `--bbc-workspace` writes the `ops/pilot` Bitbucket template's two
/// identities. Missing or stray token files are refused by flag name.
#[test]
fn team_hosts_from_flags() {
    let (_d, conf, data) = conf_dir();
    let ca = selfcert::generate("gitlab.corp.example", now_s())
        .unwrap()
        .cert_pem;
    init(
        &conf,
        &data,
        &TeamOpts {
            bbc_workspace: Some("acme".into()),
            ..gitlab_team()
        },
        &[
            ("gitlab.token", GL_TOKEN),
            ("gitlab-ca.pem", ca.as_bytes()),
            ("bbc-perms.token", b"ATATT-perms"),
            ("bbc-inventory.token", b"ATATT-inv\n"),
        ],
    )
    .unwrap();
    let text = std::fs::read_to_string(conf.join("lanternfish.toml")).unwrap();
    let t: toml::Table = toml::from_str(&text).unwrap();
    let hosts = t["host"].as_array().unwrap();
    let gl = &hosts[0];
    assert_eq!(gl["kind"].as_str(), Some("gitlab"));
    assert_eq!(gl["base_url"].as_str(), Some("https://gitlab.corp.example"));
    assert!(
        gl["ca_file"]
            .as_str()
            .unwrap()
            .ends_with("/secrets/gitlab-ca.pem")
    );
    assert_eq!(gl["sync_identity"]["cred_kind"].as_str(), Some("pat"));
    let scopes: Vec<&str> = gl["sync_identity"]["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(scopes, ["read_api", "sudo", "read_repository"]);
    let bbc = &hosts[1];
    assert_eq!(bbc["kind"].as_str(), Some("bbc"));
    assert_eq!(bbc["bbc"]["workspaces"][0].as_str(), Some("acme"));
    assert_eq!(
        bbc["sync_identity"]["cred_kind"].as_str(),
        Some("api_token")
    );
    assert_eq!(
        bbc["bbc"]["inventory_identity"]["cred_kind"].as_str(),
        Some("api_token")
    );
    assert_eq!(
        std::fs::read(conf.join("secrets/bbc-inventory.token")).unwrap(),
        b"ATATT-inv"
    );
    // No token value is in the config.
    assert!(!text.contains("glpat-") && !text.contains("ATATT"));

    let refused = |team: &TeamOpts, files: &[(&str, &[u8])], want: &str| {
        let (_d, conf, data) = conf_dir();
        let e = format!("{:#}", init(&conf, &data, team, files).unwrap_err());
        assert!(e.contains(want), "{want}: {e}");
        assert!(!e.contains("glpat-") && !e.contains("ATATT"), "{e}");
        assert!(!conf.join("lanternfish.toml").exists());
    };
    refused(&gitlab_team(), &[], "--sync-token-file");
    refused(
        &gitlab_team(),
        &[("gitlab.token", b"glpat- two words")],
        "one token",
    );
    refused(&gitlab_team(), &[("gitlab.token", b"")], "empty");
    let nogl = TeamOpts {
        gitlab: None,
        ..gitlab_team()
    };
    refused(&nogl, &[], "permission-aware host");
    refused(
        &nogl,
        &[("gitlab.token", GL_TOKEN)],
        "--sync-token-file without --gitlab",
    );
    refused(
        &TeamOpts {
            bbc_workspace: Some("acme".into()),
            ..nogl.clone()
        },
        &[("bbc-perms.token", b"ATATT-perms")],
        "--bbc-inventory-token-file",
    );
    refused(
        &TeamOpts {
            gitlab: Some("http://gitlab.corp.example".into()),
            ..gitlab_team()
        },
        &[("gitlab.token", GL_TOKEN)],
        "https://",
    );
}

/// `--host-file` is the escape hatch: only `[[host]]` tables, so it can
/// change no other setting; the secrets it names come in the same input.
#[test]
fn team_host_file_holds_only_host_tables() {
    let frag = br#"
[[host]]
id = "gt"
kind = "gitea"
base_url = "https://gitea.corp.example"

[host.sync_identity]
cred_kind = "token"
secret = "file:/etc/lanternfish/secrets/gitea.token"
scopes = ["all"]
"#;
    let (_d, conf, data) = conf_dir();
    let team = TeamOpts {
        gitlab: None,
        ..gitlab_team()
    };
    let s = init(
        &conf,
        &data,
        &team,
        &[("hosts.toml", frag), ("gitea.token", b"gt-secret")],
    )
    .unwrap();
    assert_eq!(s.hosts, vec!["gt".to_string()]);
    let cfg = Config::load(&conf.join("lanternfish.toml")).unwrap();
    assert_eq!(cfg.hosts.len(), 1);
    assert_eq!(mode(&conf.join("secrets/gitea.token")), 0o600);

    for (bad, want) in [
        (&b"[serve]\nlisten = \"0.0.0.0:1\"\n"[..], "only [[host]]"),
        (
            &b"allow_dev_tokens_on_network = true\n"[..],
            "only [[host]]",
        ),
        (&b"[auth]\nmode = \"static\"\n"[..], "only [[host]]"),
        (&b"[host]\nid = \"x\"\n"[..], "at least one [[host]]"),
        (&b"[[host\n"[..], "not valid TOML"),
    ] {
        let (_d, conf, data) = conf_dir();
        let e = format!(
            "{:#}",
            init(&conf, &data, &team, &[("hosts.toml", bad)]).unwrap_err()
        );
        assert!(e.contains(want), "{want}: {e}");
    }
    // A host secret may not replace the quick start's own files, and
    // needs a host file.
    for (files, want) in [
        (
            vec![("hosts.toml", &frag[..]), ("enroll.key", &b"x"[..])],
            "enroll.key",
        ),
        (vec![("gitea.token", &b"x"[..])], "without --host-file"),
    ] {
        let (_d, conf, data) = conf_dir();
        let e = format!("{:#}", init(&conf, &data, &team, &files).unwrap_err());
        assert!(e.contains(want), "{want}: {e}");
    }
}

/// The team input is bounded and framed; a refusal never quotes a file.
#[test]
fn team_input_is_bounded_and_framed() {
    let read = |b: &[u8]| quickstart::read_team_input(&mut &b[..]);
    let ok: BTreeMap<String, Vec<u8>> = read(&input(&[("a.token", b"x\ny")])).unwrap();
    assert_eq!(ok["a.token"], b"x\ny");
    assert!(read(b"").unwrap().is_empty());
    let big = vec![b'x'; quickstart::MAX_TEAM_FILE_BYTES + 1];
    for (bad, want) in [
        (b"lf-team-input 2\nend\n".to_vec(), "does not start"),
        (input(&[("../x", b"s3cret")]), "outside"),
        (input(&[(".hidden", b"s3cret")]), "outside"),
        (input(&[("a", b"s3cret"), ("a", b"s3cret")]), "twice"),
        (input(&[("a", &big)]), "length"),
        (
            b"lf-team-input 1\nfile a 9\ns3cret\nend\n".to_vec(),
            "cut short",
        ),
        (b"lf-team-input 1\nfile a 6\ns3cret\n".to_vec(), "cut short"),
        (b"lf-team-input 1\nend\ns3cret".to_vec(), "after its end"),
        (b"lf-team-input 1\nfile a\nend\n".to_vec(), "malformed"),
    ] {
        let e = format!("{:#}", read(&bad).unwrap_err());
        assert!(e.contains(want), "{want}: {e}");
        assert!(!e.contains("s3cret"), "{e}");
    }
    let huge = vec![b'x'; quickstart::MAX_TEAM_INPUT_BYTES + 1];
    assert!(format!("{:#}", read(&huge).unwrap_err()).contains("larger"));
}

/// Smoke step 7 and §2.1: `--team` refuses `--repos` and `--url`, and a
/// name that is not a DNS name or an IPv4 address.
#[test]
fn team_refuses_repos_urls_and_bad_names() {
    let (_d, conf, data) = conf_dir();
    let gl = input(&[("gitlab.token", GL_TOKEN)]);
    let mut o = opts(&conf, &data);
    o.urls = vec!["https://github.com/a/b".into()];
    let e = quickstart::init_team(&o, &gitlab_team(), &mut gl.as_slice()).unwrap_err();
    assert!(format!("{e:#}").contains("--repos"));
    let mut o = opts(&conf, &data);
    o.local = true;
    assert!(quickstart::init_team(&o, &gitlab_team(), &mut gl.as_slice()).is_err());
    for bad in [
        "",
        "Search.corp.example",
        "search_corp",
        "-a.example",
        "a..example",
        "1.2.3",
        "1.2.3.999",
        "01.2.3.4",
        "::1",
        "[::1]",
        "a.example:443",
        "a b",
    ] {
        assert!(!quickstart::valid_team_name(bad), "{bad}");
        let t = TeamOpts {
            name: bad.into(),
            ..gitlab_team()
        };
        assert!(
            quickstart::init_team(&opts(&conf, &data), &t, &mut gl.as_slice()).is_err(),
            "{bad}"
        );
    }
    // Nit: the unspecified address names no machine a member can reach.
    assert!(!quickstart::valid_team_name("0.0.0.0"));
    for good in ["search.corp.example", "lfux.test", "localhost", "10.0.0.5"] {
        assert!(quickstart::valid_team_name(good), "{good}");
    }
    assert!(!conf.join("lanternfish.toml").exists());
}

/// Review LOW-3: a kept trial end that has passed is not silently
/// renewed by a re-run without `--trial-ends`; the operator names a date.
#[test]
fn team_trial_end_past_is_not_renewed_silently() {
    let now = UnixMillis::now().0;
    let past = date(-2);
    let e = format!(
        "{:#}",
        quickstart::team_trial_end(None, Some(&past), now).unwrap_err()
    );
    assert!(e.contains("--trial-ends") && e.contains(&past), "{e}");
    // Given explicitly, a new trial starts.
    assert_eq!(
        quickstart::team_trial_end(Some(&date(10)), Some(&past), now).unwrap(),
        date(10)
    );
    // Nothing kept: the default.
    assert_eq!(
        quickstart::team_trial_end(None, None, now).unwrap(),
        date(30)
    );
    // A later date than the kept one is accepted; an earlier one is not.
    assert!(quickstart::team_trial_end(Some(&date(50)), Some(&date(20)), now).is_ok());
    assert!(quickstart::team_trial_end(Some(&date(10)), Some(&date(20)), now).is_err());
}

/// Every regular file under `dir`, with its bytes and mode.
fn snapshot(dir: &Path) -> BTreeMap<String, (Vec<u8>, u32)> {
    let mut m = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            let md = std::fs::symlink_metadata(&p).unwrap();
            if md.is_dir() {
                m.insert(format!("{rel}/"), (Vec::new(), mode(&p)));
                stack.push(p);
            } else {
                m.insert(rel, (std::fs::read(&p).unwrap(), mode(&p)));
            }
        }
    }
    m
}

/// A host file whose id collides with `--gitlab`'s: it passes the input
/// checks and is refused only by check-config's validation.
const DUP_HOST: &[u8] = br#"
[[host]]
id = "gitlab"
kind = "gitea"
base_url = "https://gitea.corp.example"

[host.sync_identity]
cred_kind = "token"
secret = "file:/etc/lanternfish/secrets/gitea.token"
scopes = ["all"]
"#;

/// Review M-3: a refused `init --team` is a no-op. Validation runs on a
/// staged copy, so a refused switch from solo to team leaves the solo
/// sign-in token and token file as they were (the evaluator can still
/// sign in), and a refused `--rotate-cert` leaves the certificate members
/// pinned.
#[test]
fn refused_team_init_changes_nothing() {
    let (_d, conf, data) = conf_dir();
    // A solo quick start's conf.
    let secrets = conf.join("secrets");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&secrets)
        .unwrap();
    private(&secrets.join("signin.token"), b"solo-signin-token\n");
    private(&secrets.join("tokens.json"), br#"{"tokens":[{"x":1}]}"#);
    private(&secrets.join("ops.token"), "o".repeat(43).as_bytes());
    private(&conf.join("lanternfish.toml"), b"# solo\n");
    let before = snapshot(&conf);
    let files: [(&str, &[u8]); 3] = [
        ("gitlab.token", GL_TOKEN),
        ("hosts.toml", DUP_HOST),
        ("gitea.token", b"gt-secret"),
    ];
    let e = format!(
        "{:#}",
        init(&conf, &data, &gitlab_team(), &files).unwrap_err()
    );
    assert!(e.contains("check-config"), "{e}");
    assert!(!e.contains("glpat-") && !e.contains("gt-secret"), "{e}");
    assert_eq!(snapshot(&conf), before, "a refused run wrote nothing");

    // A team conf, then a refused --rotate-cert: the pinned certificate,
    // its key and the enrollment key stay.
    let (_d, conf, data) = conf_dir();
    init(&conf, &data, &gitlab_team(), &[("gitlab.token", GL_TOKEN)]).unwrap();
    let before = snapshot(&conf);
    let rotate = TeamOpts {
        rotate_cert: true,
        ..gitlab_team()
    };
    assert!(init(&conf, &data, &rotate, &files).is_err());
    assert_eq!(
        snapshot(&conf),
        before,
        "a refused --rotate-cert wrote nothing"
    );
    // And the run that passes still rotates.
    let pin = quickstart::fingerprint(&conf).unwrap();
    let s = init(&conf, &data, &rotate, &[("gitlab.token", GL_TOKEN)]).unwrap();
    assert!(s.new_cert && s.pin != pin);
    assert_eq!(quickstart::fingerprint(&conf).unwrap(), s.pin);
}

/// A solo quick start's conf, as this version's solo `init` writes it.
fn solo(conf: &Path, data: &Path) {
    let o = InitOpts {
        urls: vec!["https://git.example.test/team/api.git".into()],
        ..opts(conf, data)
    };
    quickstart::init(&o, &mut std::io::empty()).unwrap();
}

fn secret(conf: &Path, name: &str) -> Vec<u8> {
    std::fs::read(conf.join("secrets").join(name)).unwrap()
}

/// Solo to team works as before the solo certificate existed: team init
/// makes its own certificate for --name (127.0.0.1 included) and nothing
/// of the solo sign-in survives: sign-in token, ops token, certificate,
/// key. Also after a switch that stopped part way. Team to solo stays
/// refused.
#[test]
fn solo_to_team_replaces_every_solo_secret() {
    for name in [NAME, "127.0.0.1"] {
        let (_d, conf, data) = conf_dir();
        solo(&conf, &data);
        let (pin, ops, key) = (
            quickstart::fingerprint(&conf).unwrap(),
            secret(&conf, "ops.token"),
            secret(&conf, "tls.key"),
        );
        let team = TeamOpts {
            name: name.into(),
            ..gitlab_team()
        };
        let s = init(&conf, &data, &team, &[("gitlab.token", GL_TOKEN)]).unwrap();
        assert!(s.new_cert, "--name {name}");
        assert_ne!(s.pin, pin, "--name {name}: the solo certificate was kept");
        assert_ne!(
            secret(&conf, "ops.token"),
            ops,
            "--name {name}: the solo ops token was kept"
        );
        assert_ne!(
            secret(&conf, "tls.key"),
            key,
            "--name {name}: the solo key was kept"
        );
        assert_eq!(secret(&conf, "tls.name"), format!("{name}\n").into_bytes());
        assert!(!conf.join("secrets/signin.token").exists());
        let e = format!(
            "{:#}",
            quickstart::init(
                &InitOpts {
                    urls: vec!["https://git.example.test/team/api.git".into()],
                    ..opts(&conf, &data)
                },
                &mut std::io::empty()
            )
            .unwrap_err()
        );
        assert!(e.contains("team quick start's certificate"), "{e}");
    }

    // Stopped part way: the enrollment key and the team's tokens.json are
    // in, the solo certificate, key, ops and sign-in tokens and config are
    // still there. The next team init still replaces them all.
    let (_d, conf, data) = conf_dir();
    solo(&conf, &data);
    let (pin, ops) = (
        quickstart::fingerprint(&conf).unwrap(),
        secret(&conf, "ops.token"),
    );
    private(&conf.join("secrets/enroll.key"), &[7u8; 32]);
    private(&conf.join("secrets/tokens.json"), br#"{"tokens":[]}"#);
    let s = init(&conf, &data, &gitlab_team(), &[("gitlab.token", GL_TOKEN)]).unwrap();
    assert!(s.new_cert && s.pin != pin);
    assert_ne!(secret(&conf, "ops.token"), ops);
    assert!(!conf.join("secrets/signin.token").exists());
}

/// Review LOW-4: a host file may not name the quick start's own secrets
/// as a host credential (the daemon would send them to the host).
#[test]
fn host_file_may_not_reference_the_quick_starts_own_secrets() {
    let team = TeamOpts {
        gitlab: None,
        ..gitlab_team()
    };
    for reserved in [
        "enroll.key",
        "tls.key",
        "ops.token",
        "signin.token",
        "tokens.json",
    ] {
        for path in [
            format!("file:/etc/lanternfish/secrets/{reserved}"),
            format!("file:/etc/lanternfish/secrets/../secrets/{reserved}"),
        ] {
            let frag = format!(
                "[[host]]\nid = \"gt\"\nkind = \"gitea\"\nbase_url = \"https://gitea.corp.example\"\n\
                 \n[host.sync_identity]\ncred_kind = \"token\"\nsecret = \"{path}\"\nscopes = [\"all\"]\n"
            );
            let (_d, conf, data) = conf_dir();
            let e = format!(
                "{:#}",
                init(&conf, &data, &team, &[("hosts.toml", frag.as_bytes())]).unwrap_err()
            );
            assert!(
                e.contains(reserved) && e.contains("quick start"),
                "{path}: {e}"
            );
            assert!(!conf.join("lanternfish.toml").exists());
        }
    }
}

/// Nit: a TOML error in the host file gives its line and column, never
/// the offending source line (which may hold an inline secret).
#[test]
fn host_file_toml_error_does_not_quote_the_file() {
    let team = TeamOpts {
        gitlab: None,
        ..gitlab_team()
    };
    let (_d, conf, data) = conf_dir();
    let bad = b"[[host]]\nid = \"gt\"\nsecret = \"s3cret-inline\" oops\n";
    let e = format!(
        "{:#}",
        init(&conf, &data, &team, &[("hosts.toml", bad)]).unwrap_err()
    );
    assert!(e.contains("not valid TOML") && e.contains("line 3"), "{e}");
    assert!(!e.contains("s3cret"), "{e}");
}

/// Nit: `--gitlab` with a user or password is refused by `init` itself
/// (not only by quickstart.sh), and the value is not echoed.
#[test]
fn gitlab_url_with_userinfo_is_refused_by_init() {
    let (_d, conf, data) = conf_dir();
    let t = TeamOpts {
        gitlab: Some("https://u:pw-s3cret@gitlab.corp.example".into()),
        ..gitlab_team()
    };
    let e = format!(
        "{:#}",
        init(&conf, &data, &t, &[("gitlab.token", GL_TOKEN)]).unwrap_err()
    );
    assert!(e.contains("--gitlab") && e.contains("user"), "{e}");
    assert!(!e.contains("s3cret"), "{e}");
    assert!(!conf.join("lanternfish.toml").exists());
}

/// Nit: a loopback `--name` gives a bundle no member can use; it is
/// accepted (a one-machine trial, the smoke run) with a warning.
#[test]
fn loopback_name_is_accepted_with_a_warning() {
    for name in ["localhost", "127.0.0.1"] {
        let (_d, conf, data) = conf_dir();
        let s = init(
            &conf,
            &data,
            &TeamOpts {
                name: name.into(),
                ..gitlab_team()
            },
            &[("gitlab.token", GL_TOKEN)],
        )
        .unwrap();
        let lines = quickstart::team_summary_lines(&s, UnixMillis::now().0);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("warning:") && l.contains("loopback")),
            "{name}: {lines:?}"
        );
    }
    let (_d, conf, data) = conf_dir();
    let s = init(&conf, &data, &gitlab_team(), &[("gitlab.token", GL_TOKEN)]).unwrap();
    let lines = quickstart::team_summary_lines(&s, UnixMillis::now().0);
    assert!(!lines.iter().any(|l| l.contains("loopback")), "{lines:?}");
}

/// Nit: X.520 limits a CN to 64 characters; a longer `--name` is carried
/// by the SAN only.
#[test]
fn team_cert_cn_is_at_most_64_characters() {
    let now = now_s();
    let count = |der: &[u8], n: &str| der.windows(n.len()).filter(|w| *w == n.as_bytes()).count();
    let c = selfcert::generate(NAME, now).unwrap();
    // issuer, subject, SAN.
    assert_eq!(count(&c.der, NAME), 3);
    let long = format!("{}.corp.example", "a".repeat(60));
    let c = selfcert::generate(&long, now).unwrap();
    assert_eq!(count(&c.der, &long), 1, "the SAN only");
    lanternfish_client::pin::check_self_signed(&c.der, &long, at(now)).unwrap();
}

// ------------------------------------------------------ the member bundle

struct TlsWorld {
    _d: tempfile::TempDir,
    cfg: Config,
    pin: String,
}

/// A static-mode config with enrollment on, in-process TLS with a
/// generated certificate, and a Gitea host in the store.
fn tls_world(public_url: Option<&str>, transport_tls: bool) -> TlsWorld {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    private(&dir.join("enroll.key"), &[5u8; 32]);
    private(&dir.join("tokens.json"), br#"{"tokens":[]}"#);
    let c = selfcert::generate(NAME, now_s()).unwrap();
    private(&dir.join("tls.crt"), c.cert_pem.as_bytes());
    private(&dir.join("tls.key"), c.key_pem.as_bytes());
    let serve = if transport_tls {
        format!(
            "listen = \"0.0.0.0:0\"\ntransport = \"tls\"\nallow_dev_tokens_on_network = true\n\
             allowed_hosts = [\"{NAME}\"]\n[serve.tls]\ncert_file = \"{}\"\nkey_file = \"{}\"\n",
            dir.join("tls.crt").display(),
            dir.join("tls.key").display()
        )
    } else {
        "listen = \"127.0.0.1:0\"\n".to_string()
    };
    let ui = match public_url {
        Some(u) => format!("[serve.ui]\nenabled = true\npublic_url = \"{u}\"\n"),
        None => String::new(),
    };
    let text = format!(
        r#"
data_dir = "{data}"
roles = ["serve"]
[serve]
{serve}{ui}
[auth]
mode = "static"
static_tokens = "{tokens}"
enrollment_key = "file:{key}"
trial_ends = "{trial}"
[[host]]
id = "gt"
kind = "gitea"
base_url = "https://127.0.0.1:18443"
"#,
        data = dir.join("data").display(),
        tokens = dir.join("tokens.json").display(),
        key = dir.join("enroll.key").display(),
        trial = date(30),
    );
    let cfg = Config::parse(&text).unwrap();
    cfg.validate().unwrap();
    let mut st = Store::open(&cfg.store_path()).unwrap();
    st.upsert_host(
        &HostRecord {
            id: HostId::new("gt").unwrap(),
            base_url: "https://gt.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        UnixMillis(1),
    )
    .unwrap();
    TlsWorld {
        _d: d,
        cfg,
        pin: selfcert::pin_of(&c.der),
    }
}

fn add(cfg: &Config, name: &str, link: &str) -> anyhow::Result<(String, String)> {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::add(
        cfg,
        &AddArgs {
            name: name.into(),
            links: vec![link.into()],
            no_host_check: true,
            ..Default::default()
        },
        &mut out,
        &mut err,
    )?;
    Ok((
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    ))
}

/// The one bundle line inside `lfrg setup '…'`.
fn bundle_of(out: &str) -> lanternfish_client::setup::Bundle {
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 1, "stdout is one line: {out:?}");
    let b = lines[0]
        .strip_prefix("lfrg setup '")
        .and_then(|l| l.strip_suffix('\''))
        .unwrap_or_else(|| panic!("not an lfrg setup line: {out:?}"));
    lanternfish_client::setup::parse_bundle(b).unwrap()
}

/// Design §2.2 (UX #9) and smoke step 2: under in-process TLS, `add`
/// prints exactly one `lfrg setup 'lfe1:…'` line on stdout, which lfrg
/// parses: the host and port of `public_url`, the pin of the served
/// leaf, and a token that authenticates.
#[test]
fn add_prints_one_member_bundle_under_tls() {
    let w = tls_world(Some(&format!("https://{NAME}:8443")), true);
    let (out, err) = add(&w.cfg, "jane", "gt=7").unwrap();
    let b = bundle_of(&out);
    assert_eq!((b.host.as_str(), b.port), (NAME, 8443));
    assert_eq!(
        lanternfish_client::pin::fingerprint(&b.pin),
        w.pin,
        "the pin is the served leaf's"
    );
    assert!(b.token.starts_with("lfe_") && b.token.len() == 47);
    assert!(!err.contains(&b.token), "the token is on stdout only");
    let key = w.cfg.enrollment_key().unwrap().unwrap();
    let a = lanternfish_daemon::enroll::EnrolledTokens::new(
        lanternfish_daemon::config::load_static_tokens(w.cfg.auth.static_tokens.as_ref().unwrap())
            .unwrap(),
        key,
        w.cfg.store_path(),
    );
    use lanternfish_server::principal::Authenticator;
    assert_eq!(a.authenticate(&b.token).unwrap().id.as_str(), "eval:jane");
    // `public_url` without a port: 443.
    let w = tls_world(Some(&format!("https://{NAME}")), true);
    let b = bundle_of(&add(&w.cfg, "jane", "gt=7").unwrap().0);
    assert_eq!(b.port, 443);
}

/// `rotate` prints a new bundle too (design §1.2, §2.2).
#[test]
fn rotate_prints_a_member_bundle() {
    let w = tls_world(Some(&format!("https://{NAME}:8443")), true);
    let first = bundle_of(&add(&w.cfg, "jane", "gt=7").unwrap().0);
    let mut out = Vec::new();
    enroll_cli::rotate(
        &w.cfg,
        "jane",
        None,
        &mut |_| false,
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    let b = bundle_of(&String::from_utf8(out).unwrap());
    assert_eq!(b.pin, first.pin);
    assert_ne!(b.token, first.token);
}

/// No in-process TLS certificate (loopback, or no https public_url): no
/// pin to put in a bundle, so the raw token as before, with a note on
/// stderr saying why.
#[test]
fn add_without_in_process_tls_prints_the_token_and_says_why() {
    for w in [tls_world(None, false), tls_world(None, true)] {
        let (out, err) = add(&w.cfg, "jane", "gt=7").unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("lfe_") && lines[0].len() == 47,
            "{out}"
        );
        assert!(err.contains("no member bundle"), "{err}");
    }
}

/// The bundle is built before the store is written: a certificate that
/// cannot be read refuses `add` and enrolls nobody (no principal whose
/// token was never shown).
#[test]
fn unreadable_certificate_refuses_add_before_any_write() {
    let w = tls_world(Some(&format!("https://{NAME}:8443")), true);
    std::fs::write(&w.cfg.serve.tls.as_ref().unwrap().cert_file, b"not pem").unwrap();
    assert!(add(&w.cfg, "jane", "gt=7").is_err());
    let rows = Store::open(&w.cfg.store_path())
        .unwrap()
        .enrolled()
        .unwrap();
    assert!(rows.is_empty(), "nobody was enrolled");
}

/// Review M-1: what `add` prints on stdout, byte for byte, is what
/// `lfrg setup -` reads: its first line goes to lfrg's own parser as is.
#[test]
fn add_stdout_is_what_lfrg_setup_dash_reads() {
    let w = tls_world(Some(&format!("https://{NAME}:8443")), true);
    for out in [add(&w.cfg, "jane", "gt=7").unwrap().0, {
        let mut o = Vec::new();
        enroll_cli::rotate(
            &w.cfg,
            "jane",
            None,
            &mut |_| false,
            &mut o,
            &mut Vec::new(),
        )
        .unwrap();
        String::from_utf8(o).unwrap()
    }] {
        // `lfrg setup -` reads the first line of stdin, newline included.
        let first = &out[..=out.find('\n').unwrap()];
        let b = lanternfish_client::setup::parse_bundle(first).unwrap();
        assert_eq!(b, bundle_of(&out));
        assert_eq!(lanternfish_client::pin::fingerprint(&b.pin), w.pin);
    }
}

/// Review M-1: the notes tell the member to paste the whole line.
#[test]
fn add_note_says_paste_the_whole_line() {
    let w = tls_world(Some(&format!("https://{NAME}:8443")), true);
    let (_, err) = add(&w.cfg, "jane", "gt=7").unwrap();
    assert!(
        err.contains("lfrg setup -") && err.contains("whole line"),
        "{err}"
    );
}
