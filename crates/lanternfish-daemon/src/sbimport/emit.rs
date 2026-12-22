//! Emission (design `sb-import.md` §10): the hand-written TOML writer for
//! the daemon config and the branch-policy files, the self-check, and the
//! output directory.
//!
//! - Every string value goes through one function, [`esc`]. Keys are fixed
//!   identifiers of this file. Comments are fixed text plus the input's
//!   BLAKE3 and the importer's version.
//! - The writer renders only the keys the importer may set. Anything else a
//!   `Plan` carries (a `display`, `anonymous_public`, a CA file, a grant) is
//!   not rendered, so the round-trip compare of the self-check fails on it
//!   instead of passing it through.
//! - The self-check renders the final text once, parses it with
//!   `Config::parse` and compares it with the `Plan`, then re-points every
//!   file the config names into `<out>/.selfcheck` (created `0700` with
//!   `create_dir`), creates synthetic `0600` files there, runs
//!   `Config::validate`, and removes the directory whatever the result. No
//!   real secret path is opened.

use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::policy::{PolicyDoc, PolicySet, RefsSpec};

use super::model::Plan;
use super::out::{self, Checked};
use crate::config::{AuthMode, Config, HostConfig, RepoVisibilityConfig};
use crate::github::GitHubDeployment;

/// The loopback listeners of every generated config (§7).
pub const SERVE_LISTEN: &str = "127.0.0.1:18765";
pub const OPS_LISTEN: &str = "127.0.0.1:18766";

/// The importer's version, written into every generated file's comments.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Bytes of all generated files together **[T]** (design §3.1): config,
/// policy files, report and answers template, checked after rendering and
/// before any file is created.
pub const MAX_OUTPUT_BYTES: usize = 64 << 20;

/// The scratch directory of the self-check, under `--out`.
pub const SELFCHECK: &str = ".selfcheck";

// ---- strings ------------------------------------------------------------------

/// A TOML basic string: `"` and `\` escaped, `\b \t \n \f \r`, and
/// `\uXXXX` / `\UXXXXXXXX` for every other control character and every
/// character of [`out::invisible`]. The only way a value reaches a
/// generated file. Values reaching it from a plan passed the checks of
/// [`out`] already, so the escapes are a second line, not the guarantee.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\u{8}' => o.push_str("\\b"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\u{c}' => o.push_str("\\f"),
            '\r' => o.push_str("\\r"),
            c if c.is_control() || out::invisible(c) => {
                let n = c as u32;
                let _ = if n > 0xffff {
                    write!(o, "\\U{n:08X}")
                } else {
                    write!(o, "\\u{n:04X}")
                };
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn arr<S: AsRef<str>>(v: &[S]) -> String {
    let parts: Vec<String> = v.iter().map(|s| esc(s.as_ref())).collect();
    format!("[{}]", parts.join(", "))
}

fn path_str(p: &Path) -> &str {
    // Every path here was checked to be UTF-8 (`abs_path`).
    p.to_str().unwrap_or("")
}

// ---- paths --------------------------------------------------------------------

/// Where the generated files go and what they reference (§2.1, §2.2).
#[derive(Debug, Clone)]
pub struct OutPaths {
    /// `--out`: absolute, normalised, UTF-8.
    pub out: PathBuf,
    /// `--secrets-dir` (default `<out>/secrets`).
    pub secrets_dir: PathBuf,
    /// `--data-dir` (default `/var/lib/lanternfish`).
    pub data_dir: PathBuf,
}

/// Make a path absolute against the current directory, once, and remove
/// `.` and `..` lexically (a `file:` secret handle refuses `..`). It must
/// be UTF-8 and free of control characters: it is written into TOML
/// strings and printed on the terminal.
pub fn abs_path(p: &Path, what: &str) -> Result<PathBuf> {
    let a = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .context("the current directory")?
            .join(p)
    };
    let mut n = PathBuf::new();
    for c in a.components() {
        match c {
            Component::RootDir | Component::Prefix(_) => n.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                n.pop();
            }
            Component::Normal(s) => n.push(s),
        }
    }
    let s = n
        .to_str()
        .with_context(|| format!("{what}: the path is not UTF-8"))?;
    ensure!(
        !s.chars().any(char::is_control),
        "{what}: the path contains control characters"
    );
    ensure!(
        n.parent().is_some(),
        "{what}: the root directory is refused"
    );
    Ok(n)
}

impl OutPaths {
    pub fn new(out: &Path, secrets_dir: Option<&Path>, data_dir: Option<&Path>) -> Result<Self> {
        let out = abs_path(out, "--out")?;
        let secrets_dir = match secrets_dir {
            Some(s) => abs_path(s, "--secrets-dir")?,
            None => out.join("secrets"),
        };
        let data_dir = match data_dir {
            Some(d) => abs_path(d, "--data-dir")?,
            None => PathBuf::from("/var/lib/lanternfish"),
        };
        Ok(Self {
            out,
            secrets_dir,
            data_dir,
        })
    }
    pub fn config(&self) -> PathBuf {
        self.out.join("lanternfish.toml")
    }
    pub fn policy(&self, host: &str) -> PathBuf {
        self.out.join("policy").join(format!("{host}.toml"))
    }
    pub fn report(&self) -> PathBuf {
        self.out.join("import-report.md")
    }
    pub fn template(&self) -> PathBuf {
        self.out.join("answers.template.toml")
    }
    pub fn tokens(&self) -> PathBuf {
        self.secrets_dir.join("tokens.json")
    }
    /// The secrets directory is the default one, created by the import.
    pub fn secrets_in_out(&self) -> bool {
        self.secrets_dir == self.out.join("secrets")
    }
}

/// The input, as the report and the comments name it.
#[derive(Debug, Clone)]
pub struct InputInfo {
    /// The operator's path, or `(input)` when it cannot be shown.
    pub label: String,
    pub len: usize,
    pub blake3: String,
}

impl InputInfo {
    pub fn new(path: &Path, bytes: &[u8]) -> Self {
        let label = path
            .to_str()
            .filter(|s| !s.chars().any(out::invisible))
            .map_or_else(|| "(input)".to_string(), str::to_string);
        Self {
            label,
            len: bytes.len(),
            blake3: blake3::hash(bytes).to_hex().to_string(),
        }
    }
}

// ---- the config ---------------------------------------------------------------

/// A host as the config names it: the plan's host with its policy file.
/// For comparison only (the round-trip check); the writer takes the
/// checked host and the checked policy path.
pub fn planned_host(h: &HostConfig, p: &OutPaths) -> HostConfig {
    let mut h = h.clone();
    h.policy_file = Some(p.policy(&h.id));
    h
}

fn checked_path(p: PathBuf) -> Result<Checked<PathBuf>> {
    out::check_path(p).map_err(|why| {
        anyhow!("an output path cannot be written into the config: {why}; choose another --out or --secrets-dir")
    })
}

fn host(w: &mut String, h: &Checked<HostConfig>, policy_file: &Checked<PathBuf>) {
    let _ = write!(
        w,
        "\n[[host]]\nid = {}\nkind = {}\nbase_url = {}\n",
        esc(&h.id),
        esc(&h.kind),
        esc(&h.base_url)
    );
    let _ = writeln!(w, "policy_file = {}", esc(path_str(policy_file)));
    if let Some(si) = &h.sync_identity {
        let secret: String = si.secret.clone().into();
        let _ = write!(
            w,
            "\n[host.sync_identity]\ncred_kind = {}\nsecret = {}\n",
            esc(&si.cred_kind),
            esc(&secret)
        );
        if let Some(u) = &si.username {
            let _ = writeln!(w, "username = {}", esc(u));
        }
        if !si.scopes.is_empty() {
            let _ = writeln!(w, "scopes = {}", arr(&si.scopes));
        }
    }
    if let Some(g) = &h.github {
        w.push_str("\n[host.github]\n");
        if let Some(a) = &g.app_id {
            let _ = writeln!(w, "app_id = {}", esc(a));
        }
        match g.deployment {
            Some(GitHubDeployment::Server) => w.push_str("deployment = \"server\"\n"),
            Some(GitHubDeployment::Cloud) => w.push_str("deployment = \"cloud\"\n"),
            None => {}
        }
        for o in &g.orgs {
            let _ = write!(w, "\n[[host.github.org]]\nlogin = {}\n", esc(&o.login));
            if let Some(id) = o.id {
                let _ = writeln!(w, "id = {id}");
            }
        }
    }
    if let Some(b) = &h.bbc {
        let _ = write!(w, "\n[host.bbc]\nworkspaces = {}\n", arr(&b.workspaces));
    }
    for r in &h.repos {
        let _ = write!(
            w,
            "\n[[host.repo]]\npath = {}\nurl = {}\n",
            esc(&r.path),
            esc(&r.url)
        );
        if let Some(b) = &r.default_branch {
            let _ = writeln!(w, "default_branch = {}", esc(b));
        }
        w.push_str("visibility = \"private\"\n");
    }
}

/// The daemon config text (§7, §10.1).
pub fn config_text(plan: &Plan, p: &OutPaths, input: &InputInfo) -> Result<String> {
    let data_dir = checked_path(p.data_dir.clone())?;
    let tokens = checked_path(p.tokens())?;
    let mut w = String::new();
    let _ = write!(
        w,
        "# lanternfish daemon config, generated by lanternfish-daemon import-sourcebot\n\
         # (lanternfish {VERSION}) from an input file with BLAKE3 {}.\n\
         # Read import-report.md first: it lists what was not translated and which\n\
         # secret files to place. Check it with: lanternfish-daemon check-config --config <this file>\n\
         #\n\
         # Posture: static tokens on loopback listeners, no principals, no grants, no web UI.\n\
         # Every host's repositories and refs are narrowed by its policy file.\n",
        input.blake3
    );
    let _ = write!(
        w,
        "\ndata_dir = {}\n\n[serve]\nlisten = {}\n\n[ops]\nlisten = {}\n\n[auth]\nmode = \
         \"static\"\nstatic_tokens = {}\n",
        esc(path_str(&data_dir)),
        esc(SERVE_LISTEN),
        esc(OPS_LISTEN),
        esc(path_str(&tokens))
    );
    if !plan.public_visible_to_all {
        w.push_str(
            "\n# A source connection enforced permissions on public repositories.\n\
             [perms]\npublic_visible_to_all = false\n",
        );
    }
    let c = &plan.content;
    if c.max_content_bytes.is_some() || !c.always.is_empty() {
        w.push_str("\n# Carried from the source's file-size cap and ALWAYS_INDEX_FILE_PATTERNS (D42).\n[index]\n");
        if let Some(n) = c.max_content_bytes {
            let _ = writeln!(w, "max_content_bytes = {n}");
        }
        if !c.always.is_empty() {
            let _ = writeln!(w, "always_index_content = {}", arr(&c.always));
        }
    }
    for h in &plan.hosts {
        host(&mut w, &h.config, &checked_path(p.policy(&h.config.id))?);
    }
    Ok(w)
}

// ---- policy files -------------------------------------------------------------

fn refs(w: &mut String, table: &str, r: &RefsSpec) {
    let _ = write!(w, "\n[{table}]\ninclude = {}\n", arr(&r.include));
    if !r.exclude.is_empty() {
        let _ = writeln!(w, "exclude = {}", arr(&r.exclude));
    }
    if r.open_pr_sources {
        w.push_str("open_pr_sources = true\n");
    }
    if let Some(a) = &r.active_within {
        let _ = writeln!(w, "active_within = {}", esc(a));
    }
    if let Some(n) = r.max_refs {
        let _ = writeln!(w, "max_refs = {n}");
    }
    if let Some(n) = r.max_tags {
        let _ = writeln!(w, "max_tags = {n}");
    }
}

/// One host's branch-policy file (§10.2).
pub fn policy_text(doc: &Checked<PolicyDoc>, input: &InputInfo) -> String {
    let mut w = String::new();
    let _ = write!(
        w,
        "# Branch policy, generated by lanternfish-daemon import-sourcebot (lanternfish {VERSION})\n\
         # from an input file with BLAKE3 {}. First match wins; see import-report.md.\n\
         # The [default] section is unreachable after sb-rest and narrows anyway.\n",
        input.blake3
    );
    for s in &doc.policy {
        let m = &s.matcher;
        let _ = write!(
            w,
            "\n[[policy]]\nname = {}\nskip_repo = {}\n\n[policy.match]\nrepos = {}\n",
            esc(&s.name),
            s.skip_repo,
            arr(&m.repos)
        );
        if !m.exclude_repos.is_empty() {
            let _ = writeln!(w, "exclude_repos = {}", arr(&m.exclude_repos));
        }
        let _ = write!(
            w,
            "forks = {}\narchived = {}\npersonal = {}\nignore_case = {}\n",
            m.forks, m.archived, m.personal, m.ignore_case
        );
        refs(&mut w, "policy.refs", &s.refs);
        if let Some(b) = &s.budget.max_mirror_bytes {
            let _ = write!(w, "\n[policy.budget]\nmax_mirror_bytes = {}\n", esc(b));
        }
    }
    if let Some(d) = &doc.default {
        w.push_str("\n[default]\n");
        refs(&mut w, "default.refs", &d.refs);
        if let Some(b) = &d.budget.max_mirror_bytes {
            let _ = write!(w, "\n[default.budget]\nmax_mirror_bytes = {}\n", esc(b));
        }
    }
    w
}

// ---- the self-check -----------------------------------------------------------

/// The round-trip guard (§10.3 step 1): the rendered text parses to exactly
/// the planned hosts and policies, with the fail-closed posture of §7.
pub fn round_trip(
    cfg_text: &str,
    policies: &[(String, String)],
    plan: &Plan,
    p: &OutPaths,
) -> Result<Config> {
    let c = Config::parse(cfg_text).map_err(|_| {
        anyhow!("self-check: the generated config does not parse; please report this")
    })?;
    let bug = |what: &str| anyhow!("self-check: {what}; please report this");
    ensure!(c.data_dir == p.data_dir, bug("data_dir differs"));
    ensure!(
        c.serve.listen.ip().is_loopback()
            && !c.serve.allow_dev_tokens_on_network
            && c.serve.ui.is_none()
            && c.serve.allowed_origins.is_empty(),
        bug("the serve listener is not loopback-only with the UI off")
    );
    ensure!(
        c.ops
            .as_ref()
            .is_some_and(|o| o.listen.ip().is_loopback() && o.token.is_none()),
        bug("the ops listener is not loopback")
    );
    ensure!(c.receiver.is_none(), bug("a receiver is configured"));
    ensure!(
        c.auth.mode == AuthMode::Static
            && c.auth.oidc.is_none()
            && c.auth.static_tokens.as_deref() == Some(p.tokens().as_path()),
        bug("auth is not static tokens")
    );
    ensure!(
        c.perms.public_visible_to_all == plan.public_visible_to_all,
        bug("perms.public_visible_to_all differs")
    );
    ensure!(
        c.principals.is_empty() && c.grants.is_empty(),
        bug("principals or grants are present")
    );
    let (got_cap, got_always, got_never) = match &c.index {
        Some(i) => (
            i.max_content_bytes,
            i.always_index_content.clone(),
            i.never_index_content.clone(),
        ),
        None => (None, Vec::new(), Vec::new()),
    };
    ensure!(
        got_cap == plan.content.max_content_bytes
            && got_always == plan.content.always
            && got_never.is_empty(),
        bug("the content rules differ from the plan")
    );
    c.content_rules()
        .map_err(|_| bug("the generated content rules do not validate"))?;
    ensure!(c.hosts.len() == plan.hosts.len(), bug("the hosts differ"));
    for (got, want) in c.hosts.iter().zip(&plan.hosts) {
        let want = planned_host(&want.config, p);
        ensure!(
            format!("{got:?}") == format!("{want:?}"),
            bug("a host differs from the plan")
        );
        ensure!(
            got.anonymous_public.is_none()
                && got.display.is_none()
                && !got.webhooks
                && got
                    .repos
                    .iter()
                    .all(|r| r.visibility == RepoVisibilityConfig::Private),
            bug("a host is not fail-closed")
        );
    }
    ensure!(
        policies.len() == plan.hosts.len(),
        bug("the policies differ")
    );
    for ((id, text), h) in policies.iter().zip(&plan.hosts) {
        ensure!(*id == h.config.id, bug("the policies differ"));
        let doc: PolicyDoc =
            toml::from_str(text).map_err(|_| bug("a generated policy file does not parse"))?;
        ensure!(doc == *h.policy, bug("a policy file differs from the plan"));
        PolicySet::compile(&doc).map_err(|_| bug("a generated policy does not compile"))?;
        // What `HostConfig::policy` checks at load (D78).
        let kind = lanternfish_scm::caps::HostKind::parse(&h.config.kind)
            .ok_or_else(|| bug("a host kind is not known"))?;
        crate::config::refuse_ref_caps(&h.config.id, kind, &doc)
            .map_err(|_| bug("a generated policy is refused at load"))?;
    }
    Ok(c)
}

#[cfg(test)]
thread_local! {
    /// Test seam: fail the n-th `new_file` of this thread (1-based).
    static FAIL_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn new_file(path: &Path, body: &str) -> Result<()> {
    #[cfg(test)]
    FAIL_AT.with(|n| {
        let k = n.get();
        if k == 1 {
            n.set(0);
            return Err(anyhow!("creating {}: injected failure", path.display()));
        }
        n.set(k.saturating_sub(1));
        Ok(())
    })?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(body.as_bytes())
        .and_then(|()| f.sync_all())
        .with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))
}

fn new_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod {}", path.display()))
}

/// §10.3 step 2, inside an existing scratch directory: re-point, create
/// synthetic files, validate.
fn validate_in(sc: &Path, mut c: Config, policies: &[(String, String)]) -> Result<()> {
    let bug = |what: &str| anyhow!("self-check: {what}; please report this");
    ensure!(
        c.ops.as_ref().is_none_or(|o| o.token.is_none())
            && c.serve.ui.is_none()
            && c.auth.oidc.is_none(),
        bug("the config names a secret the self-check does not re-point")
    );
    let tokens = sc.join("tokens.json");
    new_file(&tokens, "{\"tokens\": []}\n")?;
    c.auth.static_tokens = Some(tokens);
    for (i, (h, (_, text))) in c.hosts.iter_mut().zip(policies).enumerate() {
        ensure!(
            h.ca_file.is_none() && h.ado.is_none() && h.gitlab.is_none(),
            bug("a host names a file the self-check does not re-point")
        );
        if let Some(b) = &h.bbc {
            ensure!(
                b.inventory_identity.is_none()
                    && b.hooks_identity.is_none()
                    && b.user_tokens.is_empty(),
                bug("a host names a secret the self-check does not re-point")
            );
        }
        if let Some(g) = &h.github {
            ensure!(
                g.hooks_identity.is_none() && g.user_tokens.is_empty(),
                bug("a host names a secret the self-check does not re-point")
            );
        }
        let pf = sc.join(format!("policy-{i}.toml"));
        new_file(&pf, text)?;
        h.policy_file = Some(pf);
        if let Some(si) = &mut h.sync_identity {
            let SecretRef::File(_) = &si.secret else {
                bail!(bug("a secret handle is not a file handle"));
            };
            let f = sc.join(format!("secret-{i}"));
            new_file(&f, "synthetic-secret\n")?;
            si.secret = SecretRef::File(f);
        }
    }
    c.validate().map_err(|e| {
        anyhow!("self-check: the generated config does not pass check-config ({e:#}); please report this")
    })
}

/// The whole self-check (§10.3). `.selfcheck` is created with
/// `create_dir` (a planted entry fails it) and removed whatever happens.
pub fn self_check(
    cfg_text: &str,
    policies: &[(String, String)],
    plan: &Plan,
    p: &OutPaths,
) -> Result<()> {
    self_check_in(cfg_text, policies, plan, p, &p.out)
}

/// The self-check with its scratch directory under `root` (the staging
/// directory of [`write_out`]).
fn self_check_in(
    cfg_text: &str,
    policies: &[(String, String)],
    plan: &Plan,
    p: &OutPaths,
    root: &Path,
) -> Result<()> {
    let c = round_trip(cfg_text, policies, plan, p)?;
    let sc = root.join(SELFCHECK);
    new_dir(&sc)?;
    let r = validate_in(&sc, c, policies);
    let rm = fs::remove_dir_all(&sc).with_context(|| format!("removing {}", sc.display()));
    r.and(rm)
}

// ---- the output directory -----------------------------------------------------

/// `--out` must not exist, or be an empty directory that is not a
/// symbolic link (OD3). Returns whether it exists.
pub fn check_out(out: &Path) -> Result<bool> {
    match fs::symlink_metadata(out) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("--out {}", out.display())),
        Ok(md) if md.file_type().is_symlink() => bail!(
            "--out {} is a symbolic link; give a new or empty directory",
            out.display()
        ),
        Ok(md) if !md.is_dir() => bail!("--out {} is not a directory", out.display()),
        Ok(_) => {
            let mut rd = fs::read_dir(out).with_context(|| format!("--out {}", out.display()))?;
            ensure!(
                rd.next().is_none(),
                "--out {} is not empty; give a new or empty directory (nothing is overwritten)",
                out.display()
            );
            Ok(true)
        }
    }
}

/// The staging directory of one import: a sibling of `--out`, removed on
/// drop unless it was renamed into place.
struct Staging {
    dir: PathBuf,
    done: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Write every output (§2.2), all or nothing (round 7, review 6 addendum
/// item 4): check `--out`, render and bound everything in memory, then
/// create a `0700` staging directory beside `--out`, self-check in it,
/// write every file there (`create_new`, `0600`; directories `0700`), and
/// rename it onto `--out` last (a missing path, or an empty directory,
/// which `rename(2)` replaces). Any error before the rename removes the
/// staging directory, so exit 1 leaves `--out` as it was. Returns the
/// final paths.
pub fn write_out(plan: &Plan, p: &OutPaths, input: &InputInfo) -> Result<Vec<PathBuf>> {
    for h in &plan.hosts {
        for (s, _) in &h.secrets {
            ensure!(
                s.starts_with(&p.secrets_dir),
                "self-check: a secret path is outside the secrets directory; please report this"
            );
        }
    }
    check_out(&p.out)?;
    let cfg = config_text(plan, p, input)?;
    let policies: Vec<(String, String)> = plan
        .hosts
        .iter()
        .map(|h| (h.config.id.clone(), policy_text(&h.policy, input)))
        .collect();
    let report = super::report::render(plan, p, input);
    let template = super::answers::template(plan);
    let total = cfg.len()
        + policies.iter().map(|(_, t)| t.len()).sum::<usize>()
        + report.len()
        + template.as_ref().map_or(0, String::len);
    ensure!(
        total <= MAX_OUTPUT_BYTES,
        "the generated files would total {total} bytes, more than the bound of \
         {MAX_OUTPUT_BYTES}; nothing was written: split the configuration"
    );
    let parent = p
        .out
        .parent()
        .with_context(|| format!("--out {}: no parent directory", p.out.display()))?;
    let name = p
        .out
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("--out {}: no name", p.out.display()))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut st = Staging {
        dir: parent.join(format!(".{name}.lf-import-{}-{nonce}", std::process::id())),
        done: false,
    };
    new_dir(&st.dir).with_context(|| {
        format!(
            "--out {}: the import stages its output beside --out, so its parent directory \
             {} must be writable; nothing was written",
            p.out.display(),
            parent.display()
        )
    })?;
    let at = |f: &Path| -> PathBuf {
        st.dir.join(
            f.strip_prefix(&p.out)
                .expect("an output path is under --out"),
        )
    };
    self_check_in(&cfg, &policies, plan, p, &st.dir)?;

    let mut written = Vec::new();
    if !policies.is_empty() {
        new_dir(&at(&p.out.join("policy")))?;
    }
    for (id, text) in &policies {
        let f = p.policy(id);
        new_file(&at(&f), text)?;
        written.push(f);
    }
    new_file(&at(&p.config()), &cfg)?;
    written.push(p.config());
    new_file(&at(&p.report()), &report)?;
    written.push(p.report());
    if let Some(t) = template {
        new_file(&at(&p.template()), &t)?;
        written.push(p.template());
    }
    if p.secrets_in_out() {
        new_dir(&at(&p.secrets_dir))?;
        written.push(p.secrets_dir.clone());
    }
    fs::rename(&st.dir, &p.out).with_context(|| {
        format!(
            "--out {}: moving the finished output into place (it must still be missing or \
             empty); nothing was written",
            p.out.display()
        )
    })?;
    st.done = true;
    if let Ok(d) = fs::File::open(parent) {
        let _ = d.sync_all();
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D78 review: a Gerrit host whose generated policy carried a ref cap
    /// would not load, so the per-host load check and the round-trip
    /// guard both refuse it. The importer never writes one (a Gerrit
    /// policy has no cap); this feeds one in.
    #[test]
    fn a_ref_cap_on_a_gerrit_host_is_refused() {
        let d = std::env::temp_dir().join(format!("lf-emit-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let input = br#"{"connections": {"review": {"type": "gerrit",
          "url": "https://review.example.test", "projects": ["platform/a"]}}}"#;
        let out = d.join("out");
        let paths = OutPaths::new(&out, None, None).unwrap();
        let mut answers = super::super::Answers::default();
        let c = answers.conn("gerrit", "review");
        c.accept_wider_listing = true;
        c.username = Some("lf".into());
        let mut plan = super::super::plan(
            input,
            &answers,
            &super::super::Opts::new(paths.secrets_dir.clone()),
        )
        .unwrap();
        assert_eq!(plan.hosts.len(), 1);
        assert_eq!(plan.hosts[0].config.kind, "gerrit");
        let info = InputInfo::new(&out, input);
        let texts = |plan: &Plan| -> Vec<(String, String)> {
            plan.hosts
                .iter()
                .map(|h| (h.config.id.clone(), policy_text(&h.policy, &info)))
                .collect()
        };
        let cfg = config_text(&plan, &paths, &info).unwrap();
        round_trip(&cfg, &texts(&plan), &plan, &paths).unwrap();

        let mut doc: PolicyDoc = (*plan.hosts[0].policy).clone();
        doc.default
            .get_or_insert_with(Default::default)
            .refs
            .max_refs = Some(64);
        // The per-host check's predicate (`sbimport::mod`, before a host is
        // planned): refused.
        assert!(
            crate::config::refuse_ref_caps(
                &plan.hosts[0].config.id,
                lanternfish_scm::caps::HostKind::Gerrit,
                &doc
            )
            .is_err()
        );
        // The round-trip guard: refused.
        plan.hosts[0].policy = out::check_policy(doc).unwrap();
        let e = round_trip(&cfg, &texts(&plan), &plan, &paths).unwrap_err();
        assert!(e.to_string().contains("refused at load"), "{e}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn esc_round_trips_every_char_class() {
        let mut cases: Vec<String> = vec![
            String::new(),
            "\"".into(),
            "\\".into(),
            "a\"]]\n[[grant]]\nhost = \"x\"#".into(),
            "\u{7f}\u{80}\u{9f}\u{202e}é漢".into(),
        ];
        cases.push((0u32..0x110).filter_map(char::from_u32).collect());
        // A small deterministic generator over interesting characters.
        let pool: Vec<char> = "\"\\\n\r\t#[]=.' \u{0}\u{1b}\u{7f}\u{85}\u{2028}aZ9"
            .chars()
            .collect();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..500 {
            let mut s = String::new();
            for _ in 0..(x % 24) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.push(pool[(x % pool.len() as u64) as usize]);
            }
            cases.push(s);
        }
        for s in cases {
            let doc = format!("v = {}\n", esc(&s));
            let t: toml::Table = doc.parse().unwrap_or_else(|e| panic!("{s:?}: {e}"));
            assert_eq!(t.len(), 1, "{s:?}");
            assert_eq!(t["v"].as_str(), Some(s.as_str()));
        }
    }

    /// A failure at any file leaves `--out` missing (or empty) and no
    /// staging directory behind (round 7).
    #[test]
    fn a_failure_midway_writes_nothing() {
        let d = std::env::temp_dir().join(format!("lf-emit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let input = br#"{"connections": {
          "a": {"type": "git", "url": "https://git.example.test/a/b.git"},
          "b": {"type": "git", "url": "https://other.example.test/c/d.git"}}}"#;
        for existing in [false, true] {
            // Fail the k-th file, k = 1, 2, …: the self-check's files, then
            // each output, until a run gets through.
            let mut failed = 0;
            for k in 1.. {
                let out = d.join(format!("out-{existing}-{k}"));
                if existing {
                    fs::create_dir(&out).unwrap();
                }
                let paths = OutPaths::new(&out, None, None).unwrap();
                let plan = super::super::plan(
                    input,
                    &super::super::Answers::default(),
                    &super::super::Opts::new(paths.secrets_dir.clone()),
                )
                .unwrap();
                FAIL_AT.with(|n| n.set(k));
                let r = write_out(&plan, &paths, &InputInfo::new(&out, input));
                FAIL_AT.with(|n| n.set(0));
                let Err(e) = r else { break };
                // Far more than the files written: past them the seam no
                // longer fires, so a run that still fails would fail for ever.
                assert!(
                    k < 100,
                    "no run got through after {k} injected failure points; last error: {e:#}"
                );
                failed += 1;
                if existing {
                    assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "{k}");
                } else {
                    assert!(!out.exists(), "{k}");
                }
            }
            assert!(failed >= 5, "{failed}");
        }
        let left: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".lf-import-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // Without a failure the same plan writes everything.
        let out = d.join("ok");
        let paths = OutPaths::new(&out, None, None).unwrap();
        let plan = super::super::plan(
            input,
            &super::super::Answers::default(),
            &super::super::Opts::new(paths.secrets_dir.clone()),
        )
        .unwrap();
        write_out(&plan, &paths, &InputInfo::new(&out, input)).unwrap();
        assert!(out.join("lanternfish.toml").is_file() && out.join("import-report.md").is_file());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn abs_paths_are_normalised() {
        let p = abs_path(Path::new("/a/./b/../c"), "x").unwrap();
        assert_eq!(p, PathBuf::from("/a/c"));
        assert!(abs_path(Path::new("/a/\u{1b}b"), "x").is_err());
        assert!(abs_path(Path::new("/"), "x").is_err());
        assert!(abs_path(Path::new("rel"), "x").unwrap().is_absolute());
    }
}
