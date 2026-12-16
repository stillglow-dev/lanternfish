//! The import report (design `sb-import.md` §11): plain Markdown, fixed
//! headings, one section per connection in name order, then the file-wide
//! sections. It is the only place an operator learns what was lost, so
//! every `Item` of the `Plan` appears under the heading of its class.
//!
//! Every string here is fixed text, a sanitised pointer, a checked
//! connection label, a host id, a validated value inside an item's text, or
//! a path the operator gave (checked for control characters). Labels and
//! pointers are written as code spans so `<connection #n>` and `*` are not
//! read as markup.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::emit::{InputInfo, OutPaths, VERSION};
use super::model::{Class, ConnStatus, HostPlan, Item, Plan};
use super::out;
use super::read::TARGET;

/// The heading of each class inside a section (§11.2). `Held` items sit
/// under "Needs an answer", with the answers keys.
pub fn heading(c: Class) -> &'static str {
    match c {
        Class::Translated => "Translated:",
        Class::Differs => "Translated with a difference:",
        Class::NotTranslated => "Not translated:",
        Class::Refused => "Refused:",
        Class::FalseNegative => {
            "Not indexed by the generated config (definite false negatives; exit 2, no answer \
             needed):"
        }
        Class::PossibleFalseNegative => {
            "May not be indexed by the generated config (possible false negatives; exit 2, no \
             answer needed):"
        }
        Class::Wider => {
            "Indexes more than the source (content or refs the source skipped; exit 2):"
        }
        Class::Residual => {
            "May differ from the source either way, depending on refs only the host knows \
             (residuals; exit 2):"
        }
        Class::Secret => "Secrets:",
        Class::Held => "Needs an answer:",
    }
}

/// The order classes are listed in a section.
const ORDER: [Class; 10] = [
    Class::Refused,
    Class::Held,
    Class::Wider,
    Class::FalseNegative,
    Class::PossibleFalseNegative,
    Class::Residual,
    Class::Secret,
    Class::Translated,
    Class::Differs,
    Class::NotTranslated,
];

fn class_name(c: Class) -> &'static str {
    match c {
        Class::Translated => "Translated",
        Class::Differs => "Translated with a difference",
        Class::NotTranslated => "Not translated",
        Class::Held => "Held (needs an answer)",
        Class::Refused => "Refused",
        Class::FalseNegative => "False negative (not indexed)",
        Class::PossibleFalseNegative => "Possible false negative (may not be indexed)",
        Class::Secret => "Secret (by location only)",
        Class::Residual => "Residual (may differ either way)",
        Class::Wider => "Indexes more than the source",
    }
}

fn status_text(s: ConnStatus) -> &'static str {
    match s {
        ConnStatus::Translated => "translated",
        ConnStatus::Differs => "translated with differences",
        ConnStatus::Held => "held",
        ConnStatus::Refused => "refused",
    }
}

/// The one-line stdout summary of a status (§2.2).
pub fn status_line(label: &str, s: ConnStatus) -> String {
    format!("{label}: {}", status_text(s))
}

/// How many items stdout lists before pointing at the report.
pub const SUMMARY_MAX: usize = 25;

/// The gap items of a plan in the order the summary names them: the
/// file-size cap first (the one nearly every import has), then the trigram
/// cap, then every other Wider item (file-wide first, then a connection's,
/// such as the uncapped 64-revision cut on Gerrit, D78), then the other
/// file-wide items, then each connection's in report order.
pub fn differences(plan: &Plan) -> Vec<&Item> {
    let mut v: Vec<&Item> = plan.items.iter().filter(|i| i.class.is_gap()).collect();
    v.sort_by_key(|i| {
        (
            i.pointer != "/settings/maxFileSize",
            i.pointer != "/settings/maxTrigramCount",
            i.class != Class::Wider,
            i.conn.is_some(),
            i.conn.clone(),
        )
    });
    v
}

/// What an exit code means (§2.1), for this plan: 0 identical; 2 written
/// and usable, with the differences counted; 1 never reaches here.
pub fn exit_meaning(code: i32, plan: &Plan) -> String {
    if code == 0 {
        // Reserved: today every import has the trigram-cap difference.
        return "identical: every connection was translated and nothing differs from the \
                source; the config is written and usable"
            .to_string();
    }
    let n = differences(plan).len();
    let refused = plan.of(Class::Refused).count();
    let held = plan.of(Class::Held).count();
    let what = if refused + held == 0 {
        String::new()
    } else {
        format!(" ({refused} refused, {held} held for an answer: those are not in the config)")
    };
    let usable = if plan.hosts.is_empty() {
        "the config is written but holds no host yet: nothing will be indexed until the held \
         connections are answered (answers.template.toml)"
    } else {
        "the config is written and usable: it passes check-config once the secret files the \
         report names are in place"
    };
    format!(
        "the import finished with {n} difference{} from the source{what}; {usable}; \
         import-report.md lists every difference",
        if n == 1 { "" } else { "s" }
    )
}

/// The closing stdout lines: the differences, numbered (at most
/// [`SUMMARY_MAX`]), then the exit line last.
pub fn summary(plan: &Plan) -> Vec<String> {
    let code = plan.exit_code();
    let mut out = Vec::new();
    let d = differences(plan);
    if !d.is_empty() {
        out.push(format!("differences from the source ({}):", d.len()));
        for (k, i) in d.iter().take(SUMMARY_MAX).enumerate() {
            let class = class_name(i.class);
            let at = match (&i.conn, i.pointer.is_empty()) {
                (_, false) => format!("`{}` ", out::report_text(&i.pointer)),
                (Some(c), true) => format!("{} ", out::report_text(c)),
                (None, true) => String::new(),
            };
            out.push(format!(
                "  {}. {at}[{class}] {}",
                k + 1,
                out::report_text(&i.text)
            ));
        }
        if d.len() > SUMMARY_MAX {
            out.push(format!(
                "  … and {} more in import-report.md",
                d.len() - SUMMARY_MAX
            ));
        }
    }
    out.push(format!("exit {code}: {}", exit_meaning(code, plan)));
    out
}

/// Every item reaches the report through here: its text and pointer pass
/// [`out::report_text`] (no control, format or invisible character, §10.4).
fn item_line(w: &mut String, i: &Item) {
    let text = out::report_text(&i.text);
    if i.pointer.is_empty() {
        let _ = writeln!(w, "  - {text}");
    } else {
        let _ = writeln!(w, "  - `{}`: {text}", out::report_text(&i.pointer));
    }
}

/// Items grouped under their class headings.
fn classes(w: &mut String, items: &[&Item], extra_held: &[String]) {
    for c in ORDER {
        let these: Vec<&&Item> = items.iter().filter(|i| i.class == c).collect();
        let extra = if c == Class::Held { extra_held } else { &[] };
        if these.is_empty() && extra.is_empty() {
            continue;
        }
        let _ = writeln!(w, "\n{}", heading(c));
        for i in these {
            item_line(w, i);
        }
        for e in extra {
            let _ = writeln!(w, "  - {e}");
        }
    }
}

/// What lanternfish needs per host kind, and how callers are linked
/// (`OG§2.2`). Fixed text.
fn kind_notes(kind: &str) -> &'static str {
    match kind {
        "github" => {
            "sync identity: a GitHub App installed on all repositories with Members read \
             (recommended), or an organisation owner's classic PAT; callers are linked by numeric \
             user id; internal repositories, GHES suspension and the App's requirements are in \
             operator guide 2.2.1"
        }
        "gitlab" => {
            "sync identity: a personal access token of a dedicated administrator account with the \
             sudo, read_api and read_repository scopes (Admin Mode: operator guide 2.2.2); callers \
             are linked by numeric user id"
        }
        "gitea" | "forgejo" => {
            "sync identity: a full-scope token (scopes = [\"all\"]) of a site administrator; \
             callers are linked by numeric user id; public repositories stay sign-in only \
             (anonymous_public unset)"
        }
        "gerrit" => {
            "sync identity: an auth token of the account named by the answers file, allowed to run \
             check.access on every project; callers are linked by _account_id; every answer is \
             complete: false while anonymous read access cannot be probed (operator guide 10)"
        }
        "bbc" => {
            "sync identity: an API token of a dedicated workspace-admin account (app passwords are \
             refused); callers are linked by account uuid"
        }
        "ado_services" => {
            "sync identity: an organization-scoped PAT (scoped_pat); callers are linked by \
             descriptor"
        }
        "ado_server" => {
            "sync identity: a PAT; declare server_access_levels in [host.ado] (until then no account \
             grants are made); callers are linked by descriptor or SID"
        }
        "plain_git" => {
            "no permission API: every repository is private with no grants, so nobody reads it \
             until you add [[principal]]s and [[grant]]s, or set visibility"
        }
        _ => "see operator guide 2.2",
    }
}

fn host_line(h: &HostPlan, p: &OutPaths) -> String {
    format!(
        "host `{}` (`{}`), base_url `{}`, policy `{}`",
        h.config.id,
        h.config.kind,
        h.config.base_url,
        p.policy(&h.config.id).display()
    )
}

/// Render `import-report.md`.
pub fn render(plan: &Plan, p: &OutPaths, input: &InputInfo) -> String {
    let code = plan.exit_code();
    let mut w = String::new();
    let _ = write!(
        w,
        "# Import report\n\n\
         - Input: `{}` ({} bytes, BLAKE3 `{}`)\n\
         - Format: Sourcebot configuration file (v3 schema), read as {TARGET}\n\
         - Matching: exclusion and revision patterns are translated as Sourcebot v5.1.16 matches \
         them (verified against its source and its matching library); Sourcebot v6.x is closed \
         source and its matching is unverified\n\
         - Importer: lanternfish-daemon import-sourcebot, lanternfish {VERSION}\n\
         - Outcome: exit {code}: {}\n\
         - Config: `{}`\n",
        input.label,
        input.len,
        input.blake3,
        exit_meaning(code, plan),
        p.config().display()
    );
    w.push_str("\n| Class | Items |\n|---|---|\n");
    let counts = plan.counts();
    for c in ORDER {
        let _ = writeln!(
            w,
            "| {} | {} |",
            class_name(c),
            counts.get(&c).copied().unwrap_or(0)
        );
    }
    w.push_str(
        "\nHost ids are permanent: never change one after the first sync (it is part of every \
         repository's id).\n",
    );

    // Connections, in name order.
    let mut conns: Vec<_> = plan.conns.iter().collect();
    conns.sort_by(|a, b| a.label.cmp(&b.label));
    let hosts: BTreeMap<&str, &HostPlan> = plan
        .hosts
        .iter()
        .map(|h| (h.config.id.as_str(), h))
        .collect();
    for c in conns {
        let target = match c.status {
            ConnStatus::Refused => "refused".to_string(),
            ConnStatus::Held => "held".to_string(),
            _ => c
                .hosts
                .iter()
                .map(|id| match hosts.get(id.as_str()) {
                    Some(h) => format!("host `{id}` (`{}`)", h.config.kind),
                    None => format!("host `{id}`"),
                })
                .collect::<Vec<_>>()
                .join(", "),
        };
        let _ = write!(
            w,
            "\n## `{}` ({}) -> {}\n\nStatus: {}.\n",
            c.label,
            c.source_type.unwrap_or("unknown type"),
            target,
            status_text(c.status)
        );
        for id in &c.hosts {
            if let Some(h) = hosts.get(id.as_str()) {
                let _ = writeln!(w, "\n- {}", host_line(h, p));
                if h.policy.policy.iter().any(|x| x.name == "sb-not-selected") {
                    w.push_str(
                        "- only the selected repositories are indexed, but lanternfish still \
                         lists and permission-syncs every repository its sync identity sees on \
                         this host and checks each skipped one on its schedule (a cost when the \
                         selection is a small part of the instance)\n",
                    );
                }
            }
        }
        let items: Vec<&Item> = plan.for_conn(&c.label).collect();
        let needs: Vec<String> = plan
            .needs
            .iter()
            .find(|n| n.conn == c.label)
            .map(|n| {
                format!(
                    "the answers go in the table `[{}.{}]` of the answers file (see \
                     answers.template.toml)",
                    n.source_type, n.conn
                )
            })
            .into_iter()
            .collect();
        classes(&mut w, &items, &needs);
    }

    // File-wide items.
    let global: Vec<&Item> = plan.items.iter().filter(|i| i.conn.is_none()).collect();
    let fneg: Vec<&Item> = global
        .iter()
        .copied()
        .filter(|i| matches!(i.class, Class::FalseNegative | Class::Wider))
        .collect();
    let other: Vec<&Item> = global
        .iter()
        .copied()
        .filter(|i| !matches!(i.class, Class::FalseNegative | Class::Wider))
        .collect();
    w.push_str("\n## What this input indexes differently, file-wide (more, then less)\n");
    if fneg.is_empty() {
        w.push_str("\nNone apply to this input.\n");
    }
    classes(&mut w, &fneg, &[]);
    w.push_str("\n## Settings and other sections\n");
    if other.is_empty() {
        w.push_str("\nNone in the input.\n");
    }
    classes(&mut w, &other, &[]);

    // Credentials.
    w.push_str("\n## Credentials\n\nNo secret was read or written. Place each file below, mode 0600, owned by the daemon's user:\n\n");
    for h in &plan.hosts {
        for (path, role) in &h.secrets {
            let _ = writeln!(w, "- host `{}` ({role}): `{}`", h.config.id, path.display());
        }
    }
    let _ = writeln!(
        w,
        "- the static token file: `{}` (operator guide 2.1; hashes from \
         `lanternfish-daemon token-hash`)",
        p.tokens().display()
    );
    w.push_str(
        "\nThe connection sections above say, per credential, what the source used (by \
         reference only) and what lanternfish needs. The source's token is usually not enough: \
         lanternfish's sync identity also reads permissions.\n",
    );

    // Permission sync and sign-in.
    w.push_str(
        "\n## Permission sync and sign-in\n\n\
         The source's own permission settings and users do not carry over. The generated \
         config is fail-closed: static tokens on loopback listeners, no principals, no grants, \
         no web UI, no anonymous access.\n\n",
    );
    for h in &plan.hosts {
        let _ = writeln!(
            w,
            "- host `{}` (`{}`): {}",
            h.config.id,
            h.config.kind,
            kind_notes(&h.config.kind)
        );
    }
    if !plan.public_visible_to_all {
        w.push_str(
            "- perms.public_visible_to_all = false: public repositories are readable only by \
             users the host lets read them, on every host\n",
        );
    }
    w.push_str(
        "\nSign-in: add a [[principal]] per caller and a token for it (operator guide 4.1), or \
         set [auth] mode = \"oidc\" with [auth.oidc] (4.3). Link each principal to its host \
         accounts by stable account id (4.4); an unlinked caller reads public repositories only \
         where the host and lanternfish allow it, and no plain-git repository. The web UI is \
         off; [serve.ui] turns it on (4.5).\n",
    );

    // Next steps.
    let _ = write!(
        w,
        "\n## Next steps\n\n\
         1. Answer every held connection (answers.template.toml, when present) and run the \
         import again into a new directory.\n\
         2. Put each credential listed under Credentials in place, mode 0600.\n\
         3. Create the static token file with lanternfish-daemon token-hash (operator guide \
         2.1).\n\
         4. Check: lanternfish-daemon check-config --config {}\n\
         5. Run: lanternfish-daemon run --config {} (first sync: operator guide 3).\n\n\
         The index role keeps disk_floor_gb (default 70) GB free on the data volume: on a \
         smaller volume nothing is ever built until you set [index] disk_floor_gb (operator guide \
         2.1).\n\n\
         Every host indexes the default branch plus the source's listed branches and tags. To \
         index every branch and tag of a host, set include = [] in the [policy.refs] of its \
         sb-selected policy.\n",
        p.config().display(),
        p.config().display()
    );
    w
}
