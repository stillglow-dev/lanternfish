//! The operator documents cannot drift from the code (design `deploy.md`
//! §6 and `threat-model.md` method):
//!
//! - every ```` ```toml ```` block of `docs/operator-guide.md` is a whole
//!   config that loads and passes `check-config`'s validation, with its
//!   paths moved into a temp dir and its secret files created `0600`;
//! - every metric, log event and `lanternfish-daemon` subcommand the guide
//!   (and the unit and image) name exists in the daemon;
//! - every test the threat model cites as evidence exists in the
//!   workspace;
//! - the Claude Code plugin's manifests and skills (`agent_plugin`), and what
//!   the server answers to a narrowed search (`agent_narrowing`).

#[path = "docs_checks/agent_narrowing.rs"]
mod agent_narrowing;
#[path = "docs_checks/agent_plugin.rs"]
mod agent_plugin;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use lanternfish_daemon::config::Config;

fn root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn guide() -> String {
    read("docs/operator-guide.md")
}

/// Fenced blocks with the given info string.
fn fenced(md: &str, lang: &str) -> Vec<String> {
    let open = format!("```{lang}");
    let mut blocks = Vec::new();
    let mut cur: Option<String> = None;
    for line in md.lines() {
        match (&mut cur, line) {
            (None, l) if l == open => cur = Some(String::new()),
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
    assert!(cur.is_none(), "unterminated ```{lang} block");
    blocks
}

fn write_secret(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Each guide config, relocated: `/var/lib/lanternfish` and the secret
/// directories move under a temp dir, every `file:` secret and the static
/// token file are created `0600`, and a `[serve.tls]` gets a self-signed
/// certificate and key; then `Config::load` (parse + validate).
#[test]
fn operator_guide_configs_parse() {
    let blocks = fenced(&guide(), "toml");
    assert!(blocks.len() >= 3, "the guide's configs went missing");
    for b in blocks {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let d = dir.path().display().to_string();
        let text = b
            .replace("/var/lib/lanternfish", &format!("{d}/data"))
            .replace("/etc/lanternfish/secrets/", &format!("{d}/secrets/"))
            .replace(
                "/run/credentials/lanternfish.service/",
                &format!("{d}/secrets/"),
            )
            .replace("/run/secrets/", &format!("{d}/secrets/"));
        let live = text.lines().filter(|l| !l.trim_start().starts_with('#'));
        assert!(
            !live
                .clone()
                .any(|l| l.contains("/etc/lanternfish") || l.contains("/run/")),
            "a guide config names a path this test does not relocate:\n{b}"
        );
        // Parse first: the error then names the TOML problem.
        let c = Config::parse(&text).unwrap_or_else(|e| panic!("{e}\n{b}"));
        let mut files = BTreeSet::new();
        for part in text.split("\"file:").skip(1) {
            files.insert(part.split('"').next().unwrap().to_string());
        }
        for f in files {
            write_secret(Path::new(&f), "synthetic-secret-0123456789abcdef\n");
        }
        if let Some(t) = &c.auth.static_tokens {
            write_secret(t, "{\"tokens\": []}\n");
        }
        // A config with in-process TLS gets a real certificate and key at
        // its paths (the quick start's own kind).
        if let Some(t) = &c.serve.tls {
            let now = lanternfish_scm::model::UnixMillis::now().0 / 1000;
            let cert = lanternfish_daemon::selfcert::generate("127.0.0.1", now).unwrap();
            write_secret(&t.cert_file, &cert.cert_pem);
            write_secret(&t.key_file, &cert.key_pem);
        }
        let path = dir.path().join("lanternfish.toml");
        std::fs::write(&path, &text).unwrap();
        Config::load(&path).unwrap_or_else(|e| panic!("{e:#}\n{b}"));
    }
}

/// Identifiers in backticks.
fn backticked(s: &str) -> Vec<&str> {
    s.split('`').skip(1).step_by(2).collect()
}

fn daemon_sources() -> String {
    let mut all = String::new();
    let mut stack = vec![root().join("crates/lanternfish-daemon/src")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                all.push_str(&std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    // The `lf_tool_*` families the daemon renders are defined in the
    // server crate.
    all.push_str(
        &std::fs::read_to_string(root().join("crates/lanternfish-server/src/tool_metrics.rs"))
            .unwrap(),
    );
    all
}

/// `name` occurs in `src` as a whole identifier.
fn defines(src: &str, name: &str) -> bool {
    src.match_indices(name).any(|(i, _)| {
        let before = src[..i].chars().next_back();
        let after = src[i + name.len()..].chars().next();
        let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        !ident(before) && !ident(after)
    })
}

/// Metrics (`lf_*`), the log events of the guide's §9.1 table and every
/// `lanternfish-daemon <subcommand>` in the guide, the unit and the image
/// exist in the daemon.
#[test]
fn operator_guide_names_exist() {
    let g = guide();
    let src = daemon_sources();

    // Metrics: any backticked `lf_…`, labels stripped.
    let mut metrics = 0;
    for t in backticked(&g) {
        if let Some(name) = t.strip_prefix("lf_") {
            let name: String = name
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let name = format!("lf_{name}");
            // The navigation and dependency tools share the prefix (guide §5
            // names them); they are the server's, not metrics.
            if lanternfish_server::nav::NAV_TOOL_NAMES.contains(&name.as_str())
                || lanternfish_server::deps::DEPS_TOOL_NAMES.contains(&name.as_str())
            {
                continue;
            }
            assert!(defines(&src, &name), "metric {name} not in the daemon");
            metrics += 1;
        }
    }
    assert!(metrics >= 15, "the metrics table went missing");

    // Log events: the first column of the table under "### 9.1 Logs".
    let logs = g
        .split("### 9.1 Logs")
        .nth(1)
        .and_then(|s| s.split("### 9.2").next())
        .expect("§9.1");
    let mut events = 0;
    for row in logs.lines().filter(|l| l.starts_with("| `")) {
        let first = row.split('|').nth(1).unwrap();
        for e in backticked(first) {
            assert!(
                src.contains(&format!("\"{e}\"")),
                "log event {e} not in the daemon"
            );
            events += 1;
        }
    }
    assert!(events >= 15, "the events table went missing");

    // Subcommands named anywhere an operator reads them.
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&out.stdout).to_string();
    let subs: BTreeSet<String> = help
        .split("Commands:")
        .nth(1)
        .unwrap()
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    assert!(
        subs.contains("run") && subs.contains("check-config"),
        "{help}"
    );
    let mut named = 0;
    for doc in [
        "docs/operator-guide.md",
        "docs/reference-config.md",
        "ops/release/lanternfish.service",
        "ops/release/Dockerfile",
    ] {
        let text = read(doc);
        for part in text.split("lanternfish-daemon").skip(1) {
            // `lanternfish-daemon check-config …`, or the image's exec form
            // `"/usr/local/bin/lanternfish-daemon", "healthcheck"`.
            let rest = part.trim_start_matches(['"', ',', ' ']);
            let word: String = rest
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            if word.is_empty() || !rest.starts_with(&word) || part.starts_with('/') {
                continue;
            }
            // Prose such as "lanternfish-daemon process" is not a command:
            // only words directly after the binary on a command line count,
            // which in these files are always followed by ` --`, a newline
            // or a quote.
            let after = &rest[word.len()..];
            if !(after.starts_with(" --")
                || after.starts_with('\n')
                || after.starts_with('"')
                || after.starts_with('`'))
            {
                continue;
            }
            assert!(
                subs.contains(&word),
                "{doc}: `lanternfish-daemon {word}` is not a subcommand"
            );
            named += 1;
        }
    }
    assert!(named >= 4, "found only {named} subcommand uses");
}

/// All `.rs` and `.sh` files of the workspace (crates, ops, scripts).
fn workspace_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![
        root().join("crates"),
        root().join("ops"),
        root().join("scripts"),
    ];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') && name != "fixtures" {
                    stack.push(p);
                }
            } else if name.ends_with(".rs") || name.ends_with(".sh") {
                out.push(p);
            }
        }
    }
    out
}

/// `fn` names defined anywhere in the workspace's Rust files.
fn fn_names(files: &[PathBuf]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "rs"))
    {
        let text = std::fs::read_to_string(f).unwrap();
        for part in text.split("fn ").skip(1) {
            let n: String = part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !n.is_empty() {
                names.insert(n);
            }
        }
    }
    names
}

/// The names one citation stands for: `a::b::name`, `name_*` (a prefix),
/// `name_{a..d}` (a letter range), `{x, y}` lists.
fn expand(cite: &str) -> Vec<String> {
    let last = cite.rsplit("::").next().unwrap().trim();
    if let (Some(open), Some(close)) = (last.find('{'), last.find('}')) {
        let (pre, inner, post) = (&last[..open], &last[open + 1..close], &last[close + 1..]);
        if let Some((a, b)) = inner.split_once("..") {
            let (a, b) = (a.chars().next().unwrap(), b.chars().next().unwrap());
            return (a..=b).map(|c| format!("{pre}{c}{post}")).collect();
        }
        return inner
            .split(',')
            .map(|x| format!("{pre}{}{post}", x.trim()))
            .collect();
    }
    vec![last.to_string()]
}

fn is_ident_like(t: &str) -> bool {
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_:{}.,* ".contains(c))
}

/// Every test the threat model's §4 tables cite in their Tests column
/// exists: `mod::name` citations, bare names of three or more words
/// (`rejections_are_uniform`), prefixes (`case_*`), and script or test
/// files (`ops/release/smoke.sh`, `tests/e2e.rs`).
#[test]
fn threat_model_cites_existing_tests() {
    let tm = read("docs/design/threat-model.md");
    let files = workspace_files();
    let names = fn_names(&files);
    let section = tm
        .split("## 4. Threats")
        .nth(1)
        .and_then(|s| s.split("## 5. Gaps").next())
        .expect("§4");
    let mut checked = 0;
    let mut missing = Vec::new();
    for row in section.lines().filter(|l| l.starts_with("| ")) {
        let cols: Vec<&str> = row.split('|').collect();
        // | # | Threat | Mitigation | Code | Tests | Status |
        if cols.len() != 8 || cols[1].trim() == "#" || cols[1].trim().starts_with("---") {
            continue;
        }
        let id = cols[1].trim();
        for t in backticked(cols[5]) {
            let first = t.split_whitespace().next().unwrap_or("");
            if first.ends_with(".rs") || first.ends_with(".sh") {
                let ok = files.iter().any(|f| f.ends_with(first));
                if !ok {
                    missing.push(format!("{id}: file {first}"));
                }
                checked += 1;
                continue;
            }
            if !is_ident_like(t) || t.ends_with("::*") || t == "*" {
                continue;
            }
            let bare = !t.contains("::");
            if bare && t.matches('_').count() < 2 && !t.contains('{') {
                continue; // a word in a description, not a test name
            }
            for n in expand(t) {
                let ok = match n.strip_suffix('*') {
                    Some(prefix) => names.iter().any(|x| x.starts_with(prefix)),
                    None => names.contains(&n),
                };
                if !ok {
                    missing.push(format!("{id}: {t} ({n})"));
                }
                checked += 1;
            }
        }
    }
    assert!(
        missing.is_empty(),
        "cited but not found:\n{}",
        missing.join("\n")
    );
    assert!(checked >= 80, "checked only {checked} citations");
}

/// The process-control programs no Rust code may start (TM-G9, R57).
const KILLERS: [&str; 3] = ["kill", "pkill", "killall"];

/// Where `text` starts a process-control program: `Command::new` of
/// `kill`, `pkill` or `killall`, by name or by a path ending in one of
/// them, or of a shell (`sh`, `bash`, `dash`, `zsh`, by name or path)
/// whose statement has `"-c"` and names one of them as a word. A script
/// that a test writes to a file, or builds in another statement and then
/// runs, may use the shell's builtin `kill` (`release_files.rs`'s stubs):
/// a builtin is not looked up on PATH.
///
/// Not caught (a docs check, not a parser): a program named through a
/// `const` or a variable (`Command::new(KILL)`), a shell script built in
/// another statement, and a `;` inside a raw string literal (`r"..."`),
/// which ends the statement early. A `;` inside an ordinary string literal
/// does not. A `'"'` char literal flips the string state, so the statement
/// can run on into later code (a false catch, never a miss).
fn kill_program_hits(text: &str) -> Vec<String> {
    // Built in two parts, so that this file does not match itself.
    let open = concat!("Command::", "new(\"");
    let mut hits = Vec::new();
    for (i, _) in text.match_indices(open) {
        let rest = &text[i + open.len()..];
        let Some(end) = rest.find('"') else { continue };
        let prog = &rest[..end];
        let base = prog.rsplit('/').next().unwrap_or(prog);
        if KILLERS.contains(&base) {
            hits.push(prog.to_string());
        } else if ["sh", "bash", "dash", "zsh"].contains(&base) {
            let stmt = statement(&rest[end + 1..]);
            let named = stmt
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .any(|w| KILLERS.contains(&w));
            if stmt.contains("\"-c\"") && named {
                hits.push(format!("{prog} -c ... kill"));
            }
        }
    }
    hits
}

/// `text` up to the first `;` outside an ordinary string literal (escapes
/// inside the literal skipped), or all of it.
fn statement(text: &str) -> &str {
    let (mut in_str, mut escaped) = (false, false);
    for (i, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if in_str && c == '\\' {
            escaped = true;
        } else if c == '"' {
            in_str = !in_str;
        } else if c == ';' && !in_str {
            return &text[..i];
        }
    }
    text
}

/// TM-G9 and R57: no Rust file, test or not, starts `kill`, `pkill` or
/// `killall` (on PATH or by path), nor a `sh -c` that does. Signals go
/// through kill(2) (`gitx::signal_group`, the tests' `send_sigterm` and
/// `kill9_group`); the slim Linux builder has no procps at all.
#[test]
fn no_kill_binary_from_path() {
    // The matcher, on the forms it must catch and those it must let pass.
    let q = '"';
    for bad in [
        format!("Command::new({q}kill{q}).arg(x);"),
        format!("Command::new({q}pkill{q}).arg(x);"),
        format!("Command::new({q}killall{q}).arg(x);"),
        format!("Command::new({q}/bin/kill{q}).arg(x);"),
        format!("Command::new({q}/usr/bin/pkill{q}).arg(x);"),
        format!("Command::new({q}sh{q}).args([{q}-c{q}, {q}kill -9 1{q}]);"),
        format!("Command::new({q}/bin/bash{q}).arg({q}-c{q}).arg({q}pkill -f x{q});"),
        // A `;` inside the script, and an escaped quote before it.
        format!(
            "Command::new({q}sh{q}).args([{q}-c{q}, {q}echo \\{q}a\\{q}; sleep 1; kill $$\\n{q}]);"
        ),
    ] {
        assert_eq!(kill_program_hits(&bad).len(), 1, "not caught: {bad}");
    }
    for good in [
        format!("Command::new({q}bash{q}).arg({q}-c{q}).arg(&harness);"),
        format!("Command::new({q}git{q}).args([{q}-c{q}, {q}x=kill{q}]);"),
        format!("Command::new({q}skill{q});"),
        // The statement ends at its own `;`: a kill in the next one is not its.
        format!("Command::new({q}sh{q}).args([{q}-c{q}, {q}true{q}]); let kill = 1;"),
    ] {
        assert!(kill_program_hits(&good).is_empty(), "caught: {good}");
    }

    let files = workspace_files();
    let mut hits = Vec::new();
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "rs"))
    {
        for h in kill_program_hits(&std::fs::read_to_string(f).unwrap()) {
            hits.push(format!("{}: {h}", f.display()));
        }
    }
    assert!(
        hits.is_empty(),
        "process-control programs started in:\n{}",
        hits.join("\n")
    );
    assert!(files.len() > 100, "found only {} files", files.len());
}

// ------------------------------------------------------------ quick start
//
// Design `install.md` §2 and §8.1 ("Docs tests"): the compose files keep
// their per-service rules, the docs name only commands and subcommands
// that exist, and the guide's generated config is the generator's output.
// Text checks with no YAML dependency; `docker compose config -q` runs in
// `ops/quickstart/smoke.sh`.

/// `services:` blocks of a compose file: (name, the block's lines).
fn compose_services(text: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_services = false;
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(' ') {
            in_services = line == "services:";
            continue;
        }
        if !in_services {
            continue;
        }
        let ind = line.len() - line.trim_start().len();
        if ind == 2 && line.trim_end().ends_with(':') && !line.trim_start().starts_with('#') {
            out.push((line.trim().trim_end_matches(':').to_string(), Vec::new()));
        } else if let Some((_, b)) = out.last_mut() {
            b.push(line.trim_end().to_string());
        }
    }
    out
}

fn has(block: &[String], want: &str) -> bool {
    block.iter().any(|l| l.trim() == want)
}

/// The lines of a volume entry (`- type: …` up to the next `- `).
fn mounts(block: &[String]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut inside = false;
    for l in block {
        let t = l.trim();
        if t == "volumes:" || t.starts_with("volumes: &") {
            inside = true;
            continue;
        }
        if inside {
            if t.starts_with("- type:") {
                out.push(vec![t.trim_start_matches("- ").to_string()]);
            } else if let Some(m) = out.last_mut()
                && !t.starts_with("- ")
                && l.starts_with("        ")
            {
                m.push(t.to_string());
            } else {
                inside = false;
            }
        }
    }
    out
}

/// Every rule of install.md §2 for `compose.yaml` and `compose.repos.yaml`.
fn quickstart_rule_violations(base: &str, repos: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let mut services = compose_services(base);
    services.extend(compose_services(repos).into_iter().map(|(n, b)| {
        // The overlay's `lanternfish` only adds a dependency.
        if n == "lanternfish" {
            (format!("{n} (overlay)"), b)
        } else {
            (n, b)
        }
    }));
    let names: BTreeSet<&str> = services.iter().map(|(n, _)| n.as_str()).collect();
    for want in [
        "net",
        "lanternfish",
        "preflight",
        "init",
        "check",
        "token",
        "scan",
        "git",
    ] {
        if !names.contains(want) {
            bad.push(format!("service {want} is missing"));
        }
    }
    let evaluator_user = "user: \"${LF_UID:?LF_UID is not set}:${LF_GID:?LF_GID is not set}\"";
    for (name, b) in &services {
        let name = name.as_str();
        if name == "lanternfish (overlay)" {
            let allowed = ["depends_on:", "git:", "condition: service_started"];
            if b.iter().any(|l| !allowed.contains(&l.trim())) {
                bad.push(format!(
                    "{name}: the overlay may only add depends_on git: {b:?}"
                ));
            }
            continue;
        }
        for want in [
            "pull_policy: never",
            "read_only: true",
            "cap_drop: [ALL]",
            "security_opt: [\"no-new-privileges:true\"]",
        ] {
            if !has(b, want) {
                bad.push(format!("{name}: lacks `{want}`"));
            }
        }
        let user = if name == "scan" || name == "git" {
            evaluator_user
        } else {
            "user: \"10001:10001\""
        };
        if !has(b, user) {
            bad.push(format!("{name}: lacks `{user}`"));
        }
        if !b.iter().any(|l| {
            let t = l.trim();
            t.starts_with("- \"/tmp:") && t.contains(",noexec,")
        }) {
            bad.push(format!("{name}: no noexec tmpfs at /tmp"));
        }
        let ms = mounts(b);
        let var_lib = b
            .iter()
            .any(|l| l.trim().starts_with("- \"/var/lib/lanternfish:"))
            || ms
                .iter()
                .any(|m| m.iter().any(|l| l == "target: /var/lib/lanternfish"));
        if !var_lib {
            bad.push(format!(
                "{name}: nothing mounted at /var/lib/lanternfish (anonymous volume)"
            ));
        }
        let health_off = b
            .windows(2)
            .any(|w| w[0].trim() == "healthcheck:" && w[1].trim() == "disable: true");
        if name == "lanternfish" {
            if health_off || !has(b, "interval: 5s") {
                bad.push(format!(
                    "{name}: health check must stay on with a 5 s interval"
                ));
            }
        } else if name == "net" || name == "git" {
            // `up --wait` waits on them: a check of their own (R178;
            // `quickstart_up_wait_needs_live_health_checks`).
            if health_off || !b.iter().any(|l| l.trim().starts_with("test: [\"CMD\", ")) {
                bad.push(format!("{name}: needs a health check of its own"));
            }
        } else if !health_off {
            bad.push(format!("{name}: the image's health check is not disabled"));
        }
        let log_none = b
            .windows(2)
            .any(|w| w[0].trim() == "logging:" && w[1].trim() == "driver: none");
        if (name == "init" || name == "token") && !log_none {
            bad.push(format!("{name}: logging driver is not none"));
        }
        if b.iter().any(|l| l.trim().starts_with("restart:")) {
            bad.push(format!("{name}: has a restart policy"));
        }
        // Ports: only on net, only on 127.0.0.1.
        let mut in_ports = false;
        for l in b {
            let t = l.trim();
            if t == "ports:" {
                in_ports = true;
                if name != "net" {
                    bad.push(format!("{name}: publishes a port"));
                }
                continue;
            }
            if in_ports {
                if t.starts_with("- ") {
                    if t != "- \"127.0.0.1:${LF_PORT:?LF_PORT is not set}:18765\"" {
                        bad.push(format!("{name}: port entry {t}"));
                    }
                } else {
                    in_ports = false;
                }
            }
            if t.starts_with("ports: [") || t.starts_with("expose:") {
                bad.push(format!("{name}: {t}"));
            }
        }
        // Every mount of conf outside init is read-only; the repos bind is
        // the long syntax, read-only.
        for m in &ms {
            let src = m.iter().find_map(|l| l.strip_prefix("source: "));
            let ro = m.iter().any(|l| l == "read_only: true");
            if src == Some("conf") && name != "init" && !ro {
                bad.push(format!("{name}: conf is not read-only"));
            }
            let long_ro = m[0] == "type: bind" && m.iter().any(|l| l == "target: /repos") && ro;
            if src.is_some_and(|s| s.contains("LF_REPOS")) && !long_ro {
                bad.push(format!(
                    "{name}: the repos bind is not long-syntax read-only"
                ));
            }
        }
        if b.iter().any(|l| l.contains(":/repos")) {
            bad.push(format!("{name}: short-syntax bind of /repos"));
        }
        if matches!(name, "lanternfish" | "git") && !has(b, "network_mode: \"service:net\"") {
            bad.push(format!("{name}: not in net's namespace"));
        }
        if matches!(name, "preflight" | "init" | "check" | "token" | "scan") {
            if !has(b, "network_mode: none") {
                bad.push(format!("{name}: a one-shot with a network"));
            }
            if !has(b, "profiles: [tools]") {
                bad.push(format!("{name}: a one-shot outside the tools profile"));
            }
        }
        if name == "git" {
            for want in [
                "entrypoint: [\"/usr/bin/tini\", \"--\", \"/usr/bin/git\"]",
                // A repository's own hideRefs or daemon.uploadpack must not
                // hide refs from the index (`quickstart_sidecar.rs` runs
                // this command).
                "command: [\"-c\", \"uploadpack.hideRefs=!refs/\", \"-c\", \"transfer.hideRefs=!refs/\", \"-c\", \"uploadpack.hideRefs=!HEAD\", \"daemon\", \"--export-all\", \"--forbid-override=upload-pack\", \"--base-path=/repos\", \"--listen=127.0.0.1\", \"--port=9418\", \"--reuseaddr\", \"/repos\"]",
            ] {
                if !has(b, want) {
                    bad.push(format!("git: lacks `{want}`"));
                }
            }
        }
    }
    if !base.contains("      com.docker.network.bridge.gateway_mode_ipv4: nat\n") {
        bad.push("the network's IPv4 gateway mode is not pinned to nat".into());
    }
    if base.matches("ports:").count() != 1 {
        bad.push("compose.yaml must have exactly one ports: key".into());
    }
    for (f, t) in [("compose.yaml", base), ("compose.repos.yaml", repos)] {
        if t.contains("build:") || t.contains("privileged") || t.contains("cap_add") {
            bad.push(format!("{f}: build, privileged or cap_add"));
        }
    }
    bad
}

#[test]
fn quickstart_compose_rules() {
    let base = read("ops/quickstart/compose.yaml");
    let repos = read("ops/quickstart/compose.repos.yaml");
    let bad = quickstart_rule_violations(&base, &repos);
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    // The checker is not vacuous: each breach is caught.
    for (what, from, to) in [
        (
            "read_only",
            "    read_only: true\n",
            "    read_only: false\n",
        ),
        (
            "a public port",
            "\"127.0.0.1:${LF_PORT",
            "\"0.0.0.0:${LF_PORT",
        ),
        (
            "a restart policy",
            "    pull_policy: never\n",
            "    pull_policy: never\n    restart: unless-stopped\n",
        ),
        (
            "token's log driver",
            "    logging:\n      driver: none\n    volumes:\n      - type: volume\n        source: conf\n        target: /etc/lanternfish\n",
            "    volumes:\n      - type: volume\n        source: conf\n        target: /etc/lanternfish\n",
        ),
        (
            "net's health check",
            "      test: [\"CMD\", \"/usr/bin/true\"]\n",
            "      disable: true\n",
        ),
        (
            "preflight's health check",
            "    network_mode: none\n    healthcheck:\n      disable: true\n    volumes:\n      - type: volume\n        source: data\n",
            "    network_mode: none\n    volumes:\n      - type: volume\n        source: data\n",
        ),
        (
            "the gateway mode",
            "gateway_mode_ipv4: nat",
            "gateway_mode_ipv4: routed",
        ),
    ] {
        assert!(base.contains(from), "{what}: pattern gone");
        let broken = base.replacen(from, to, 1);
        assert!(
            !quickstart_rule_violations(&broken, &repos).is_empty(),
            "breaking {what} was not caught"
        );
    }
    for (what, from, to) in [
        ("the bind's read_only", "        read_only: true\n", ""),
        (
            "the sidecar's health check",
            "test: [\"CMD\", \"/bin/bash\", \"-c\", \"while read -r _ a _ s _; do [[ $$a == 0100007F:24CA && $$s == 0A ]] && exit 0; done </proc/net/tcp; exit 1\"]",
            "disable: true",
        ),
        (
            "the sidecar's listen address",
            "--listen=127.0.0.1",
            "--listen=0.0.0.0",
        ),
        (
            "a root sidecar",
            "user: \"${LF_UID",
            "user: \"0:0\" #${LF_UID",
        ),
        (
            "the sidecar honouring a repository's hidden HEAD",
            "\"-c\", \"uploadpack.hideRefs=!HEAD\", ",
            "",
        ),
        (
            "the sidecar honouring a repository's daemon.uploadpack",
            "\"--forbid-override=upload-pack\", ",
            "",
        ),
    ] {
        assert!(repos.contains(from), "{what}: pattern gone");
        let broken = repos.replacen(from, to, 1);
        assert!(
            !quickstart_rule_violations(&base, &broken).is_empty(),
            "breaking {what} was not caught"
        );
    }
}

/// R124 slice 3: `compose.team.yaml` (`up --team`) only replaces `net`'s
/// one published port with `LF_PUBLISH` (an address `quickstart.sh`
/// checked; TLS is always on there). `!override` replaces the list:
/// compose would otherwise merge it with `compose.yaml`'s loopback entry.
/// Nothing else of the solo hardening can change through it.
fn team_overlay_violations(text: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let services = compose_services(text);
    let names: Vec<&str> = services.iter().map(|(n, _)| n.as_str()).collect();
    if names != ["net"] {
        bad.push(format!("the team overlay may name net only: {names:?}"));
    }
    let want = [
        "ports: !override".to_string(),
        "- \"${LF_PUBLISH:?LF_PUBLISH is not set}:${LF_PORT:?LF_PORT is not set}:18765\""
            .to_string(),
    ];
    for (_, b) in &services {
        let lines: Vec<String> = b.iter().map(|l| l.trim().to_string()).collect();
        if lines != want {
            bad.push(format!("net in the team overlay: {lines:?}"));
        }
    }
    let top: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    if top != ["services:"] {
        bad.push(format!("the team overlay may hold services only: {top:?}"));
    }
    bad
}

#[test]
fn quickstart_team_overlay_rules() {
    let text = read("ops/quickstart/compose.team.yaml");
    let bad = team_overlay_violations(&text);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    for (what, from, to) in [
        ("a merged port list", "ports: !override", "ports:"),
        (
            "a second port",
            ":18765\"\n",
            ":18765\"\n      - \"0.0.0.0:8080:18765\"\n",
        ),
        (
            "another service",
            "services:\n",
            "services:\n  lanternfish:\n    privileged: true\n",
        ),
        (
            "a network",
            "services:\n",
            "networks:\n  default: {}\nservices:\n",
        ),
    ] {
        assert!(text.contains(from), "{what}: pattern gone");
        assert!(
            !team_overlay_violations(&text.replacen(from, to, 1)).is_empty(),
            "breaking {what} was not caught"
        );
    }
    // The solo file keeps its loopback-only rule.
    let base = read("ops/quickstart/compose.yaml");
    assert!(base.contains("- \"127.0.0.1:${LF_PORT:?LF_PORT is not set}:18765\""));
}

/// `compose.v6.yaml` (solo `up` on a host with ::1) only adds one more
/// published port to `net`: the same port on the host's IPv6 loopback,
/// `[::1]`. No `!override` (compose merges it with `compose.yaml`'s
/// 127.0.0.1 entry), no other address, service or key. The base file and
/// the team overlay keep their own rules, so `[::1]` is refused there.
fn v6_overlay_violations(text: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let services = compose_services(text);
    let names: Vec<&str> = services.iter().map(|(n, _)| n.as_str()).collect();
    if names != ["net"] {
        bad.push(format!("the [::1] overlay may name net only: {names:?}"));
    }
    let want = [
        "ports:".to_string(),
        "- \"[::1]:${LF_PORT:?LF_PORT is not set}:18765\"".to_string(),
    ];
    for (_, b) in &services {
        let lines: Vec<String> = b.iter().map(|l| l.trim().to_string()).collect();
        if lines != want {
            bad.push(format!("net in the [::1] overlay: {lines:?}"));
        }
    }
    let top: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    if top != ["services:"] {
        bad.push(format!("the [::1] overlay may hold services only: {top:?}"));
    }
    bad
}

#[test]
fn quickstart_v6_overlay_rules() {
    let text = read("ops/quickstart/compose.v6.yaml");
    let bad = v6_overlay_violations(&text);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    for (what, from, to) in [
        ("a replaced port list", "ports:", "ports: !override"),
        ("every IPv6 address", "\"[::1]:", "\"[::]:"),
        ("every address", "\"[::1]:", "\"0.0.0.0:"),
        (
            "a second port",
            ":18765\"\n",
            ":18765\"\n      - \"[::1]:8080:18766\"\n",
        ),
        (
            "another service",
            "services:\n",
            "services:\n  lanternfish:\n    privileged: true\n",
        ),
        (
            "a network",
            "services:\n",
            "networks:\n  default: {}\nservices:\n",
        ),
    ] {
        assert!(text.contains(from), "{what}: pattern gone");
        assert!(
            !v6_overlay_violations(&text.replacen(from, to, 1)).is_empty(),
            "breaking {what} was not caught"
        );
    }
    // [::1] stays out of the base file and the team overlay.
    let base = read("ops/quickstart/compose.yaml");
    let repos = read("ops/quickstart/compose.repos.yaml");
    let line = "      - \"127.0.0.1:${LF_PORT:?LF_PORT is not set}:18765\"\n";
    assert!(base.contains(line));
    let with_v6 = base.replacen(
        line,
        &format!("{line}      - \"[::1]:${{LF_PORT:?LF_PORT is not set}}:18765\"\n"),
        1,
    );
    assert!(
        !quickstart_rule_violations(&with_v6, &repos).is_empty(),
        "[::1] in compose.yaml was not caught"
    );
    let team = read("ops/quickstart/compose.team.yaml");
    let team_v6 = team.replacen(
        ":18765\"\n",
        ":18765\"\n      - \"[::1]:${LF_PORT:?LF_PORT is not set}:18765\"\n",
        1,
    );
    assert!(
        !team_overlay_violations(&team_v6).is_empty(),
        "[::1] in compose.team.yaml was not caught"
    );
    // The script adds it in solo mode only.
    let qs = read("ops/quickstart/quickstart.sh");
    let setup = &qs[qs.find("\nsetup_compose() {").expect("setup_compose")..];
    let setup = &setup[..setup.find("\n}\n").unwrap()];
    let team_branch =
        &setup[setup.find("if [[ $TEAM == 1 ]]; then").unwrap()..setup.find("  else\n").unwrap()];
    assert!(!team_branch.contains("compose.v6.yaml"), "{setup}");
    assert!(
        setup.contains("FILES+=(-f \"$HERE/compose.v6.yaml\")"),
        "{setup}"
    );
}

/// Every compose file the quick start ships has its own rule test above;
/// a new one must get one before it lands.
#[test]
fn every_quickstart_compose_file_has_rules() {
    const RULED: [&str; 5] = [
        "compose.yaml",
        "compose.repos.yaml",
        "compose.team.yaml",
        "compose.deploy.yaml",
        "compose.v6.yaml",
    ];
    let mut found: Vec<String> = std::fs::read_dir(root().join("ops/quickstart"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("compose") && n.ends_with(".yaml"))
        .collect();
    found.sort();
    for f in &found {
        assert!(
            RULED.contains(&f.as_str()),
            "ops/quickstart/{f} has no rule test"
        );
    }
}

/// §1.2 (systemd): the service user cannot enter the root-only secrets
/// directory, so the static token file is named by its credential path, and
/// the install steps do not check the config as root: the credential exists
/// only while the service runs, and root's pass says nothing about what the
/// service user can read. The unit's `ExecStartPre` is the check.
#[test]
fn operator_guide_systemd_secrets_are_credentials() {
    let md = guide();
    let start = md.find("\n### 1.2 ").expect("guide §1.2");
    let len = md[start + 1..].find("\n### ").expect("guide §1.3");
    let section = &md[start..start + 1 + len];
    let steps = fenced(section, "bash").concat();
    assert!(steps.contains("systemctl enable --now lanternfish"));
    assert!(
        !steps.contains("check-config"),
        "§1.2 tells the operator to run check-config by hand, as root"
    );
    assert!(
        section.contains("static_tokens = \"/run/credentials/lanternfish.service/tokens.json\""),
        "§1.2 does not name the token file's credential path"
    );
    assert!(
        section.contains("change every one of them (the token file, `ops.token`,"),
        "§1.2 does not say that every /etc secret path of §2 changes"
    );
    // One config, one way to reach its secrets: an example that names a
    // credential path names no path the service user cannot read.
    for doc in ["docs/operator-guide.md", "docs/reference-config.md"] {
        for block in fenced(&read(doc), "toml") {
            assert!(
                !(block.contains("/run/credentials/")
                    && block.contains("/etc/lanternfish/secrets/")),
                "{doc}: an example mixes credential and /etc secret paths:\n{block}"
            );
        }
    }
    let unit = read("ops/release/lanternfish.service");
    assert!(unit.contains("ExecStartPre=/usr/local/bin/lanternfish-daemon check-config "));
    assert!(unit.contains("LoadCredential=tokens.json:/etc/lanternfish/secrets/tokens.json"));
}

/// The kernel killing one process of the service for memory does not stop
/// the whole service (systemd's default, `OOMPolicy=stop`).
#[test]
fn the_unit_goes_on_after_a_memory_kill() {
    let unit = read("ops/release/lanternfish.service");
    let service = unit
        .split("\n[Service]\n")
        .nth(1)
        .and_then(|s| s.split("\n[Install]\n").next())
        .expect("a [Service] section");
    let set: Vec<&str> = service
        .lines()
        .filter(|l| l.starts_with("OOMPolicy="))
        .collect();
    assert_eq!(set, ["OOMPolicy=continue"]);
}

// ------------------------------------------------- `up --wait` (R178)
//
// `quickstart.sh` starts with `docker compose up --wait <services()>`.
// Compose waits on every service of the selected project (the named ones
// and what they depend on): a service another one depends on with
// `service_completed_successfully` must exit 0, every other one must be
// running or healthy. A container whose health check is disabled has
// `Healthcheck.Test = ["NONE"]`, and Compose before 5.0.2 falls back to
// "running is enough" only when there is no health check at all: there,
// `up --wait` fails with "container … has no healthcheck configured"
// (pkg/compose/convergence.go, isServiceHealthy). So a service waited on
// as running-or-healthy never has its health check disabled. Without a
// `test:` of its own it would inherit the image's HEALTHCHECK, which
// probes the daemon: only a service that runs the image's own entrypoint
// and command (the daemon) may do that. A service with its own `test:`
// sets every timing field the image's HEALTHCHECK sets, so none falls
// back to its 30 s interval and 60 s start period, which would slow `up`
// down.

/// One service as Compose merges it over several files, as far as the
/// wait is concerned.
#[derive(Default, Clone, Debug)]
struct WaitView {
    /// Health-check keys (`test`, `disable`, `interval`, …) to values;
    /// a later file's key replaces an earlier one's.
    health: std::collections::BTreeMap<String, String>,
    /// Dependencies to their condition (`service_started` if none).
    depends_on: std::collections::BTreeMap<String, String>,
    profiled: bool,
    own_entrypoint: bool,
}

fn wait_views(files: &[&str]) -> std::collections::BTreeMap<String, WaitView> {
    let mut out: std::collections::BTreeMap<String, WaitView> = Default::default();
    for text in files {
        for (name, b) in compose_services(text) {
            let v = out.entry(name).or_default();
            let mut section = "";
            let mut dep = String::new();
            for l in &b {
                let ind = l.len() - l.trim_start().len();
                let t = l.trim();
                if t.starts_with('#') {
                    continue;
                }
                if ind == 4 {
                    section = "";
                    if t == "healthcheck:" {
                        section = "health";
                    } else if t == "depends_on:" {
                        section = "deps";
                    } else if t.starts_with("profiles:") {
                        v.profiled = true;
                    } else if t.starts_with("entrypoint:") || t.starts_with("command:") {
                        v.own_entrypoint = true;
                    }
                    continue;
                }
                match section {
                    "health" if ind == 6 => {
                        if let Some((k, val)) = t.split_once(':') {
                            v.health.insert(k.trim().into(), val.trim().into());
                        }
                    }
                    "deps" if ind == 6 => {
                        dep = t.trim_end_matches(':').to_string();
                        v.depends_on
                            .entry(dep.clone())
                            .or_insert_with(|| "service_started".into());
                    }
                    "deps" if ind == 8 => {
                        if let Some(c) = t.strip_prefix("condition: ") {
                            v.depends_on.insert(dep.clone(), c.trim().into());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// Breaches of the rule above for `up --wait` on `files` merged, naming
/// `named` (plus every service outside a profile, as a plain `up --wait`
/// starts them).
fn wait_violations(label: &str, files: &[&str], named: &[&str]) -> Vec<String> {
    let views = wait_views(files);
    let mut bad = Vec::new();
    let mut want: Vec<String> = named
        .iter()
        .filter(|n| views.contains_key(**n))
        .map(|n| n.to_string())
        .collect();
    want.extend(
        views
            .iter()
            .filter(|(_, v)| !v.profiled)
            .map(|(n, _)| n.clone()),
    );
    // Close over depends_on: Compose starts (and waits on) those too.
    let mut waited = BTreeSet::new();
    while let Some(n) = want.pop() {
        if !waited.insert(n.clone()) {
            continue;
        }
        match views.get(&n) {
            Some(v) => want.extend(v.depends_on.keys().cloned()),
            None => bad.push(format!("{label}: {n} is depended on but not defined")),
        }
    }
    for n in &waited {
        let Some(v) = views.get(n) else { continue };
        let completed = waited.iter().any(|o| {
            views
                .get(o)
                .and_then(|ov| ov.depends_on.get(n))
                .map(String::as_str)
                == Some("service_completed_successfully")
        });
        if completed {
            continue;
        }
        let h = &v.health;
        let test = h.get("test").map(String::as_str);
        if h.get("disable").map(String::as_str) == Some("true")
            || test.is_some_and(|t| t.starts_with("[\"NONE\"") || t == "NONE")
        {
            bad.push(format!(
                "{label}: up --wait waits on {n} as running or healthy, and its health check is disabled (Compose before 5.0.2 fails: has no healthcheck configured)"
            ));
            continue;
        }
        match test {
            None if v.own_entrypoint => bad.push(format!(
                "{label}: {n} has its own entrypoint or command but no health-check test: it inherits the image's daemon probe, which never passes there"
            )),
            None => {}
            Some(_) => {
                for k in ["interval", "timeout", "retries", "start_period"] {
                    if !h.contains_key(k) {
                        bad.push(format!(
                            "{label}: {n}'s health check does not set {k} (the image's value applies)"
                        ));
                    }
                }
            }
        }
    }
    bad
}

/// The services `quickstart.sh`'s `services()` can print (`up --wait`
/// names them).
fn script_up_services(script: &str) -> Vec<String> {
    let start = script
        .find("\nservices() {\n")
        .expect("quickstart.sh: services() is gone");
    let body = &script[start..];
    let body = &body[..body.find("\n}\n").expect("services(): no end")];
    let mut out = Vec::new();
    for part in body.split("printf '%s\\n'").skip(1) {
        for w in part
            .split([';', '\n'])
            .next()
            .unwrap_or("")
            .split_whitespace()
        {
            if !out.iter().any(|o| o == w) {
                out.push(w.to_string());
            }
        }
    }
    out
}

/// Every combination of quick-start files `up` can use: `compose.yaml`
/// with any subset of the overlays (each `compose.*.yaml` but the deploy
/// example), so a new overlay is covered as soon as it exists.
fn quickstart_combinations() -> Vec<(String, Vec<String>)> {
    let dir = root().join("ops/quickstart");
    let mut overlays: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.starts_with("compose.")
                && n.ends_with(".yaml")
                && n != "compose.yaml"
                && n != "compose.deploy.yaml"
        })
        .collect();
    overlays.sort();
    assert!(
        overlays.iter().any(|o| o == "compose.repos.yaml")
            && overlays.iter().any(|o| o == "compose.team.yaml"),
        "overlays: {overlays:?}"
    );
    let base = read("ops/quickstart/compose.yaml");
    let mut out = Vec::new();
    for mask in 0..(1u32 << overlays.len()) {
        let mut label = vec!["compose.yaml".to_string()];
        let mut texts = vec![base.clone()];
        for (i, o) in overlays.iter().enumerate() {
            if mask & (1 << i) != 0 {
                label.push(o.clone());
                texts.push(read(&format!("ops/quickstart/{o}")));
            }
        }
        out.push((label.join(" + "), texts));
    }
    out
}

#[test]
fn quickstart_up_wait_needs_live_health_checks() {
    let script = read("ops/quickstart/quickstart.sh");
    let named = script_up_services(&script);
    assert!(
        named.iter().any(|n| n == "net") && named.iter().any(|n| n == "lanternfish"),
        "services() names {named:?}"
    );
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    let combos = quickstart_combinations();
    assert!(combos.len() >= 4, "{} combinations", combos.len());
    let mut bad = Vec::new();
    for (label, texts) in &combos {
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        bad.extend(wait_violations(label, &texts, &named));
    }
    // Every name services() prints is a service of some combination.
    for n in &named {
        if !combos.iter().any(|(_, t)| {
            t.iter()
                .any(|t| compose_services(t).iter().any(|(s, _)| s == n))
        }) {
            bad.push(format!(
                "services() names {n}, which no compose file defines"
            ));
        }
    }
    // The deploy example: its documented `up -d` (with or without --wait).
    let deploy = read("ops/quickstart/compose.deploy.yaml");
    bad.extend(wait_violations("compose.deploy.yaml", &[&deploy], &[]));
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn quickstart_up_wait_rule_is_not_vacuous() {
    let script = read("ops/quickstart/quickstart.sh");
    let named = script_up_services(&script);
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    let base = read("ops/quickstart/compose.yaml");
    let repos = read("ops/quickstart/compose.repos.yaml");
    let deploy = read("ops/quickstart/compose.deploy.yaml");
    let caught = |files: &[&str]| !wait_violations("mutant", files, &named).is_empty();
    let health = |text: &str, service: &str| -> (usize, usize) {
        // The byte range of `service`'s healthcheck block.
        let s = text
            .find(&format!("\n  {service}:\n"))
            .unwrap_or_else(|| panic!("{service}: gone"));
        let h = s
            + text[s..]
                .find("\n    healthcheck:\n")
                .expect("no healthcheck")
            + 1;
        let mut e = h + "    healthcheck:\n".len();
        while text[e..].starts_with("      ") {
            e += text[e..].find('\n').unwrap() + 1;
        }
        (h, e)
    };
    let replace_health = |text: &str, service: &str, with: &str| {
        let (h, e) = health(text, service);
        format!("{}{with}{}", &text[..h], &text[e..])
    };
    let disabled = "    healthcheck:\n      disable: true\n";
    let none = "    healthcheck:\n      test: [\"NONE\"]\n";
    // net and git disabled (the released files), or set to NONE.
    assert!(
        caught(&[&replace_health(&base, "net", disabled)]),
        "net disabled"
    );
    assert!(caught(&[&replace_health(&base, "net", none)]), "net NONE");
    assert!(
        caught(&[&replace_health(&base, "net", "")]),
        "net inheriting the image's probe"
    );
    assert!(
        caught(&[&base, &replace_health(&repos, "git", disabled)]),
        "git disabled"
    );
    assert!(
        caught(&[&base, &replace_health(&repos, "git", "")]),
        "git inheriting the image's probe"
    );
    // An overlay that disables net's check.
    assert!(
        caught(&[&base, &format!("services:\n  net:\n{disabled}")]),
        "an overlay disabling net"
    );
    // A missing interval falls back to the image's 30 s.
    let (h, e) = health(&base, "net");
    let no_interval = base[h..e]
        .lines()
        .filter(|l| !l.trim().starts_with("interval:"))
        .map(|l| format!("{l}\n"))
        .collect::<String>();
    assert_ne!(no_interval, base[h..e], "net sets no interval");
    assert!(
        caught(&[&format!("{}{no_interval}{}", &base[..h], &base[e..])]),
        "net without interval"
    );
    // A one-shot the daemon depends on as merely started.
    assert!(
        caught(&[&base.replacen(
            "    depends_on:\n      net:\n        condition: service_started\n",
            "    depends_on:\n      net:\n        condition: service_started\n      token:\n        condition: service_started\n",
            1
        )]),
        "the daemon depending on a one-shot"
    );
    // Deploy: the daemon's check disabled, or check-config waited on as
    // merely started.
    assert!(
        !wait_violations(
            "mutant",
            &[&deploy.replacen(
                "    stop_grace_period: 45s\n",
                "    stop_grace_period: 45s\n    healthcheck:\n      disable: true\n",
                1
            )],
            &[]
        )
        .is_empty(),
        "deploy's daemon disabled"
    );
    assert!(
        !wait_violations(
            "mutant",
            &[&deploy.replacen(
                "condition: service_completed_successfully",
                "condition: service_started",
                1
            )],
            &[]
        )
        .is_empty(),
        "deploy's check waited on as started"
    );
}

/// `compose.deploy.yaml`: check-config gates the start, `/backup` is
/// writable, and the hardening of §1.3 is kept.
#[test]
fn quickstart_deploy_example_rules() {
    let text = read("ops/quickstart/compose.deploy.yaml");
    let services = compose_services(&text);
    let get = |n: &str| {
        services
            .iter()
            .find(|(name, _)| name == n)
            .map(|(_, b)| b.clone())
            .unwrap_or_else(|| panic!("service {n}"))
    };
    let check = get("check");
    assert!(has(
        &check,
        "command: [\"check-config\", \"--config\", \"/etc/lanternfish/lanternfish.toml\"]"
    ));
    assert!(has(&check, "network_mode: none"));
    let d = get("lanternfish");
    assert!(
        d.windows(3).any(|w| w[0].trim() == "depends_on:"
            && w[1].trim() == "check:"
            && w[2].trim() == "condition: service_completed_successfully"),
        "the daemon does not wait for check-config"
    );
    for b in [&check, &d] {
        for want in [
            "pull_policy: never",
            "read_only: true",
            "cap_drop: [ALL]",
            "security_opt: [\"no-new-privileges:true\"]",
            "user: \"10001:10001\"",
        ] {
            assert!(has(b, want), "lacks {want}");
        }
    }
    // /backup is a writable bind; config and secrets are read-only.
    let ms = mounts(&check);
    let find = |target: &str| {
        ms.iter()
            .find(|m| m.iter().any(|l| l == &format!("target: {target}")))
            .unwrap_or_else(|| panic!("no mount at {target}"))
    };
    assert!(!find("/backup").iter().any(|l| l == "read_only: true"));
    for t in ["/etc/lanternfish", "/run/secrets"] {
        assert!(find(t).iter().any(|l| l == "read_only: true"), "{t}");
    }
    assert!(has(&d, "volumes: *mounts"));
    assert!(has(
        &d,
        "- \"${LF_LISTEN:?LF_LISTEN is not set}:18765:18765\""
    ));
}

/// The commands `quickstart.sh` defines.
fn quickstart_commands() -> BTreeSet<String> {
    let script = read("ops/quickstart/quickstart.sh");
    let list = script
        .lines()
        .find_map(|l| l.strip_prefix("COMMANDS=\""))
        .and_then(|l| l.strip_suffix('"'))
        .expect("COMMANDS= in quickstart.sh");
    let cmds: BTreeSet<String> = list.split(' ').map(str::to_string).collect();
    // Each listed command has a dispatch arm, and each arm is listed.
    let arms: BTreeSet<String> = script
        .split("case \"$cmd\" in")
        .nth(1)
        .expect("dispatch")
        .lines()
        .filter_map(|l| l.trim().split_once(") cmd_").map(|(a, _)| a.to_string()))
        .collect();
    assert_eq!(cmds, arms, "COMMANDS and the dispatch disagree");
    cmds
}

/// The README, the guide and the script's own usage name only commands
/// the script has; `lanternfish-daemon quickstart <sub>` and the compose
/// files' `quickstart <sub>` name only real subcommands.
#[test]
fn quickstart_docs_name_existing_commands() {
    let cmds = quickstart_commands();
    let mut named = 0;
    for doc in [
        "README.md",
        "docs/operator-guide.md",
        "ops/quickstart/quickstart.sh",
    ] {
        let text = read(doc);
        for part in text.split("quickstart.sh ").skip(1) {
            let word: String = part
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            if word.is_empty() {
                continue;
            }
            assert!(
                cmds.contains(&word),
                "{doc}: `quickstart.sh {word}` is not a command"
            );
            named += 1;
        }
        // Prose lists of commands: `token`, `rotate-token`, … next to the
        // script's name are checked through the table in the guide.
    }
    assert!(named >= 10, "found only {named} quickstart.sh uses");
    let g = guide();
    let table = g
        .split("### 1.0 Quick start (evaluation)")
        .nth(1)
        .and_then(|s| s.split("### 1.1").next())
        .expect("guide §1.0");
    let rows: BTreeSet<String> = table
        .lines()
        .filter(|l| l.starts_with("| `"))
        .flat_map(|l| backticked(l.split('|').nth(1).unwrap()).into_iter())
        .map(|c| c.split_whitespace().next().unwrap().to_string())
        .collect();
    assert!(
        rows.iter().any(|r| r == "up"),
        "§1.0 command table missing: {rows:?}"
    );
    let listed: BTreeSet<String> = rows
        .iter()
        .filter(|r| !r.starts_with('-'))
        .map(|r| r.trim_end_matches(',').to_string())
        .collect();
    assert_eq!(listed, cmds, "the guide's command table");

    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(["quickstart", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&out.stdout).to_string();
    let subs: BTreeSet<String> = help
        .split("Commands:")
        .nth(1)
        .unwrap()
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    let mut seen = 0;
    for doc in [
        "README.md",
        "docs/operator-guide.md",
        "docs/reference-config.md",
        "ops/quickstart/quickstart.sh",
        "ops/quickstart/compose.yaml",
        "ops/quickstart/compose.repos.yaml",
    ] {
        let text = read(doc)
            .replace("\", \"", " ")
            .replace(['"', '[', '(', '`'], " ");
        for part in text.split(" quickstart ").skip(1) {
            let word: String = part
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            if word.is_empty() || !part.starts_with(&word) {
                continue;
            }
            if !(part[word.len()..].starts_with(" --") || part[word.len()..].starts_with(' ')) {
                continue;
            }
            if ["start", "mode", "is", "and"].contains(&word.as_str()) {
                continue; // prose ("the quick start"), not a command
            }
            assert!(
                subs.contains(&word),
                "{doc}: `quickstart {word}` is not a subcommand ({subs:?})"
            );
            seen += 1;
        }
    }
    assert!(seen >= 4, "found only {seen} quickstart subcommand uses");
}

/// The guide's quick-start config is the reference example, which a test
/// in `reference_config.rs` keeps equal to the generator's output.
#[test]
fn operator_guide_quick_start_config_is_the_generated_one() {
    let g = guide();
    let s = g
        .split("### 1.0 Quick start (evaluation)")
        .nth(1)
        .and_then(|s| s.split("### 1.1").next())
        .expect("guide §1.0");
    let ours = fenced(s, "toml");
    assert_eq!(ours.len(), 1, "one config in §1.0");
    let r = read("docs/reference-config.md");
    let ex = r
        .split("## Example: the quick start")
        .nth(1)
        .expect("reference example");
    assert_eq!(ours[0], fenced(ex, "toml")[0]);
}

/// The quick-start script never fetches anything, never builds, and
/// runs every one-shot without its dependencies and without a pull.
#[test]
fn quickstart_script_rules() {
    let s = read("ops/quickstart/quickstart.sh");
    // No line of code names curl: the lines `up` prints for the user to
    // paste go through lfrg.
    let code: String = s
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|l| format!("{l}\n"))
        .collect();
    for banned in [
        "curl",
        "wget",
        "docker pull",
        "docker build",
        " --build",
        "eval ",
    ] {
        assert!(!code.contains(banned), "quickstart.sh uses {banned}");
    }
    assert!(
        code.contains(
            "dcrun() { dc run --rm --no-deps -T ${RUNPULL[@]+\"${RUNPULL[@]}\"} \"$@\"; }"
        )
    );
    assert_eq!(
        code.matches("dc run ").count(),
        1,
        "a compose run outside dcrun"
    );
    assert_eq!(
        code.matches("docker compose run ").count(),
        code.matches("docker compose run --help").count(),
        "a compose run outside dcrun"
    );
    assert!(code.contains("dc up -d --no-build --pull never "));
    assert!(code.contains("((major >= MIN_ENGINE_MAJOR))") && code.contains("MIN_ENGINE_MAJOR=28"));
    assert!(code.contains("set -o pipefail") || code.contains("set -euo pipefail"));
}

/// R142 final B, NIT-3: no `curl` the docs show puts a token on its
/// command line, where another local user reads it from `ps` or
/// `/proc/<pid>/cmdline`: no `-u`/`--user` (with a space, `=` or a quote
/// straight after), no `--oauth2-bearer`, and no `-H`/`--header` whose
/// value is an `Authorization` or `Private-Token` header (any case, with
/// or without a space, `=` or quote). The documented form feeds curl a
/// config on stdin from the shell's builtin `printf` (`-K -`), or a header
/// file (`-H @file`). A continued command (a trailing `\`) is read as one,
/// and only what follows `curl ` up to the next backtick is checked, so
/// prose that merely names curl is not a command.
fn curl_token_on_argv(md: &str) -> Vec<String> {
    let mut joined = Vec::new();
    let mut cur = String::new();
    for line in md.lines() {
        cur.push_str(line.trim_end_matches('\\'));
        cur.push(' ');
        if !line.ends_with('\\') {
            joined.push(std::mem::take(&mut cur));
        }
    }
    joined
        .into_iter()
        .filter(|l| {
            l.match_indices("curl ").any(|(i, _)| {
                let cmd = l[i..].split('`').next().unwrap_or_default();
                curl_cmd_has_token(&format!(" {}", cmd.to_ascii_lowercase()))
            })
        })
        .collect()
}

/// One curl command (lowercased, with a leading space) against the shapes
/// that put a credential on argv.
fn curl_cmd_has_token(cmd: &str) -> bool {
    let user = [
        " -u ",
        " -u\"",
        " -u'",
        " -u$",
        "--user ",
        "--user=",
        "--oauth2-bearer",
    ];
    if user.iter().any(|u| cmd.contains(u)) {
        return true;
    }
    for flag in [" -h", "--header"] {
        for (i, _) in cmd.match_indices(flag) {
            let v = cmd[i + flag.len()..].trim_start_matches([' ', '=']);
            let v = v.trim_start_matches(['"', '\'']);
            if v.starts_with("authorization") || v.starts_with("private-token") {
                return true;
            }
        }
    }
    false
}

/// Every tracked Markdown file but the status notes and the research
/// notes, which record what was run, not what to run.
fn tracked_markdown() -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-files", "-z", "--", "*.md"])
        .current_dir(root())
        .output()
        .expect("git ls-files");
    assert!(out.status.success(), "git ls-files failed");
    String::from_utf8(out.stdout)
        .expect("utf-8 paths")
        .split('\0')
        .filter(|p| !p.is_empty())
        .filter(|p| !p.starts_with("docs/status/") && !p.starts_with("docs/research/"))
        .map(str::to_string)
        .collect()
}

#[test]
fn documented_curl_keeps_tokens_off_argv() {
    let files = tracked_markdown();
    assert!(files.iter().any(|f| f == "docs/operator-guide.md"));
    assert!(
        files
            .iter()
            .any(|f| f == "crates/lanternfish-server/README.md")
    );
    for rel in &files {
        let hits = curl_token_on_argv(&read(rel));
        assert!(
            hits.is_empty(),
            "{rel}: a token on curl's command line: {hits:#?}"
        );
    }
}

/// NIT-3: the check sees each shape it forbids, and not the forms the
/// docs use.
#[test]
fn curl_token_check_sees_every_shape() {
    let bad = [
        "curl -s -H \"Authorization: Bearer $T\" \\\n  http://x",
        "curl -s -H 'Authorization: Bearer $T' http://x",
        "curl -s -H\"Authorization: Bearer $T\" http://x",
        "curl -s -H'authorization: Bearer $T' http://x",
        "curl -s --header \"Authorization: Bearer $T\" http://x",
        "curl -s --header 'Authorization: Bearer $T' http://x",
        "curl -s --header=\"Authorization: Bearer $T\" http://x",
        "curl -s -H \"PRIVATE-TOKEN: $T\" http://x",
        "curl -s -H 'Private-Token: $T' http://x",
        "curl -sS -u \"$U:$T\" http://x",
        "curl -sS -u\"$U:$T\" http://x",
        "curl -sS -u'$U:$T' http://x",
        "curl -sS --user \"$U:$T\" http://x",
        "curl -sS --user=\"$U:$T\" http://x",
        "curl -sS --oauth2-bearer \"$T\" http://x",
        "`curl -sS -u \"$U:$T\" x`",
    ];
    for b in bad {
        assert_eq!(curl_token_on_argv(b).len(), 1, "not caught: {b}");
    }
    let good = [
        "printf 'header = \"Authorization: Bearer %s\"\\n' \"$T\" |\n  curl -s -K - http://x",
        "printf 'user = \"%s:%s\"\\n' \"$U\" \"$T\" | curl -sS -K - http://x",
        "curl -s -H @hdr -H 'Content-Type: application/json' http://x",
        "the curl checks and `claude mcp add --header \"Authorization: Bearer …\"`",
        "curl -s http://127.0.0.1:8765/healthz",
    ];
    for g in good {
        assert!(curl_token_on_argv(g).is_empty(), "false hit: {g}");
    }
}

/// R142 final B, NIT-4: the guide's intake step reads the estimate's
/// machine-readable gate line.
#[test]
fn operator_guide_intake_reads_the_gate_line() {
    let g = guide();
    assert!(
        g.contains("`gate: pass"),
        "the intake step names the gate line"
    );
    assert!(g.contains("`conditional: within the bound only if"));
}
