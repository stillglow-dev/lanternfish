//! The command line (design §4): rg's flags that carry over, lanternfish's
//! own long options, and rg's flags that do not carry over, which are
//! parsed only so that they can be refused with a reason. An unknown flag
//! is refused by clap; nothing is ever silently ignored except the
//! ignore-file flags of §4.1, with a note.

use clap::{ArgAction, Parser};

/// lfrg: search every repository you may see, with rg's flags and output.
///
/// Output lines are `REPO/PATH:LINE:TEXT` (default branches) or
/// `REPO@REF:PATH:LINE:TEXT` (with --refs or --all-refs). Repository ids
/// may contain `/`, `@` and `:`, so the prefix cannot be split back into
/// its parts; tools that need them should use --json (or -0).
///
/// Exit codes: 0 match found, 1 no match, 2 error, 3 incomplete answer (a
/// footer on stderr says why). An incomplete answer never exits 0 or 1;
/// -q exits 0 on a found match only when its own stop after the first
/// match is the only thing left unsearched (rg's -q habit otherwise sees
/// 3 where rg gives 0). Files the server never searches (binary, too
/// large, ...) are listed in the footer and do not make an answer
/// incomplete. When the reader closes the pipe early (`lfrg X | head`),
/// lfrg stops: 0 if it printed a match and nothing fell short so far,
/// else 3.
///
/// PATH arguments are paths inside each repository, as in rg. One that
/// contains `/` is also read as REPO or REPO/PATH, where its leading
/// segments name a repository you may see (a full id or a unique
/// `owner/name`), and the rows of both readings are shown once each. An
/// `owner/name` that names several repositories exits 3 (pass the full id
/// with --repo). REPO is tried at every depth up to 22 segments (the
/// deepest id a code host gives: a GitLab project under 19 subgroups), so
/// a PATH costs at most 22 more requests; a longer one exits 3. With
/// --repo, PATH is only a path. To choose repositories, prefer --repo.
///
/// The footer is the last `lfrg:` line on stderr; a line on stdout that
/// looks like one is content.
#[derive(Debug, Parser)]
#[command(
    name = "lfrg",
    version,
    disable_help_subcommand = true,
    after_help = "Commands (each has its own --help):
  lfrg setup -    connect to a team server: paste the line your operator sent
  lfrg whoami     who the server says you are, and when your access ends
  lfrg mcp        the stdio MCP server for your agent: claude mcp add lanternfish -- lfrg mcp
  lfrg login      sign in to a server that uses an identity provider (OIDC)
  lfrg open       open the web UI in your browser, signed in (macOS)
To search for one of these words, use -e (lfrg -e setup)."
)]
pub struct Cli {
    /// The pattern (a regex, unless -F), then PATHs inside each
    /// repository (see above for REPO/PATH). Omit the pattern when -e is
    /// given.
    #[arg(value_name = "PATTERN")]
    pub pattern_and_paths: Vec<String>,

    /// A pattern; repeat for several (any one matches).
    #[arg(short = 'e', long = "regexp", value_name = "PATTERN", action = ArgAction::Append, allow_hyphen_values = true)]
    pub regexp: Vec<String>,

    /// Treat patterns as literal strings.
    #[arg(short = 'F', long = "fixed-strings")]
    pub fixed: bool,

    /// Case-insensitive, ASCII letters only (D3): unlike rg, `s` does not
    /// match U+017F (ſ), `k` does not match U+212A (Kelvin sign), and
    /// non-ASCII letters do not match across case. A note on stderr says
    /// so when the pattern holds such a letter.
    #[arg(short = 'i', long = "ignore-case", overrides_with_all = ["case_sensitive", "smart_case"])]
    pub ignore_case: bool,
    /// Case-sensitive (the default).
    #[arg(short = 's', long = "case-sensitive", overrides_with_all = ["ignore_case", "smart_case"])]
    pub case_sensitive: bool,
    /// Case-insensitive unless the pattern has an uppercase letter.
    #[arg(short = 'S', long = "smart-case", overrides_with_all = ["ignore_case", "case_sensitive"])]
    pub smart_case: bool,

    /// Match whole words only.
    #[arg(short = 'w', long = "word-regexp")]
    pub word: bool,

    /// Include (or, with a leading `!`, exclude) paths matching a glob;
    /// gitignore rules, repeatable, the last match wins.
    #[arg(short = 'g', long = "glob", value_name = "GLOB", action = ArgAction::Append, allow_hyphen_values = true)]
    pub glob: Vec<String>,

    /// Only files of this type (rg's names; --type-list).
    #[arg(short = 't', long = "type", value_name = "TYPE", action = ArgAction::Append)]
    pub types: Vec<String>,
    /// No files of this type.
    #[arg(short = 'T', long = "type-not", value_name = "TYPE", action = ArgAction::Append)]
    pub types_not: Vec<String>,
    /// List the known file types and exit.
    #[arg(long = "type-list")]
    pub type_list: bool,

    /// Print only the paths of files with a match.
    #[arg(short = 'l', long = "files-with-matches")]
    pub files_with_matches: bool,
    /// Print the number of matching lines per file.
    #[arg(short = 'c', long = "count")]
    pub count: bool,

    /// Lines of context before and after each match (at most 5).
    #[arg(short = 'C', long = "context", value_name = "NUM")]
    pub context: Option<usize>,
    /// Lines of context after each match.
    #[arg(short = 'A', long = "after-context", value_name = "NUM")]
    pub after: Option<usize>,
    /// Lines of context before each match.
    #[arg(short = 'B', long = "before-context", value_name = "NUM")]
    pub before: Option<usize>,

    /// Show at most NUM matching lines per file (counts stay exact).
    #[arg(short = 'm', long = "max-count", value_name = "NUM")]
    pub max_count: Option<u64>,

    /// Print only the matched parts of each line.
    #[arg(short = 'o', long = "only-matching")]
    pub only_matching: bool,
    /// Show the column (1-based byte offset) of the first match.
    #[arg(long = "column")]
    pub column: bool,
    /// One line per match: PATH:LINE:COLUMN:TEXT.
    #[arg(long = "vimgrep")]
    pub vimgrep: bool,

    /// Show line numbers (the default on a terminal).
    #[arg(short = 'n', long = "line-number", overrides_with = "no_line_number")]
    pub line_number: bool,
    /// Do not show line numbers.
    #[arg(short = 'N', long = "no-line-number", overrides_with = "line_number")]
    pub no_line_number: bool,
    /// Group matches under a heading per file (the default on a terminal).
    #[arg(long = "heading", overrides_with = "no_heading")]
    pub heading: bool,
    /// One `PATH:LINE:TEXT` line per match.
    #[arg(long = "no-heading", overrides_with = "heading")]
    pub no_heading: bool,
    /// When to use colour: never, auto, always, ansi.
    #[arg(long = "color", value_name = "WHEN", default_value = "auto", value_parser = ["never", "auto", "always", "ansi"])]
    pub color: String,
    /// Follow each path with a NUL byte instead of `:` (or a newline).
    #[arg(short = '0', long = "null")]
    pub null: bool,

    /// JSON Lines in rg's message shapes; `--json=envelope` prints each
    /// page's envelope as the server sent it.
    #[arg(long = "json", num_args = 0..=1, require_equals = true, default_missing_value = "rg", value_parser = ["rg", "envelope"], value_name = "FORM")]
    pub json: Option<String>,

    /// No output; the exit code says whether there is a match.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// List the paths the globs select (no search).
    #[arg(long = "files")]
    pub files: bool,

    /// Accepted for rg compatibility; the server searches committed
    /// content under its own rules.
    #[arg(long = "hidden", hide = true)]
    pub hidden: bool,
    /// Accepted for rg compatibility (see --hidden).
    #[arg(long = "no-ignore", hide = true)]
    pub no_ignore: bool,
    /// Accepted for rg compatibility (see --hidden).
    #[arg(short = 'u', long = "unrestricted", action = ArgAction::Count, hide = true)]
    pub unrestricted: u8,

    /// Sort output: only `path` (the canonical order already is).
    #[arg(long = "sort", value_name = "SORTBY", value_parser = ["path", "none"])]
    pub sort: Option<String>,

    // ---- lanternfish's own options (long only) ----
    /// The server's URL (else the config's `server`, else
    /// LANTERNFISH_SERVER).
    #[arg(long = "server", value_name = "URL")]
    pub server: Option<String>,
    /// Search this repository (full id or a unique owner/name shorthand);
    /// repeatable. Default: every repository you may see.
    #[arg(long = "repo", value_name = "REPO", action = ArgAction::Append)]
    pub repo: Vec<String>,
    /// Search these refs: a name, or a glob with its namespace, such as
    /// refs/heads/release-* (a leading `!` excludes); repeatable.
    /// Default: each repository's default branch.
    #[arg(long = "refs", value_name = "REF", action = ArgAction::Append, allow_hyphen_values = true)]
    pub refs: Vec<String>,
    /// Search every branch and tag.
    #[arg(long = "all-refs")]
    pub all_refs: bool,
    /// Pin an index snapshot (as printed by --why).
    #[arg(long = "snapshot", value_name = "TOKEN")]
    pub snapshot: Option<String>,
    /// Count matching lines per repository and ref.
    #[arg(long = "count-by-repo")]
    pub count_by_repo: bool,
    /// Result order: canonical (default, stable) or rank.
    #[arg(long = "order", value_name = "ORDER", default_value = "canonical", value_parser = ["canonical", "rank"])]
    pub order: String,
    /// Explain every skipped repository and ref on stderr.
    #[arg(long = "why")]
    pub why: bool,
    /// Do not print the footer when the answer is complete (an incomplete
    /// answer's footer is always printed).
    #[arg(long = "no-footer")]
    pub no_footer: bool,
    /// Escapes: `default` keeps `\` readable; `strict` writes `\\`, so the
    /// text can be decoded back.
    #[arg(long = "escape", value_name = "MODE", default_value = "default", value_parser = ["default", "strict"])]
    pub escape: String,
    /// Write the server's text unescaped (refused on a terminal).
    #[arg(long = "raw")]
    pub raw: bool,
    /// Read the token from this file (mode 0600).
    #[arg(long = "token-file", value_name = "PATH")]
    pub token_file: Option<String>,
    /// Trust only the certificates in this PEM file, for the server and
    /// the identity provider alike (one trust set per run).
    #[arg(long = "ca-file", value_name = "PATH")]
    pub ca_file: Option<String>,

    // ---- rg flags that do not carry over (refused, §4.2) ----
    #[arg(short = 'U', long = "multiline", hide = true)]
    pub refused_multiline: bool,
    #[arg(short = 'P', long = "pcre2", hide = true)]
    pub refused_pcre2: bool,
    #[arg(short = 'v', long = "invert-match", hide = true)]
    pub refused_invert: bool,
    #[arg(
        short = 'r',
        long = "replace",
        hide = true,
        value_name = "R",
        allow_hyphen_values = true
    )]
    pub refused_replace: Option<String>,
    #[arg(long = "pre", hide = true, value_name = "CMD")]
    pub refused_pre: Option<String>,
    #[arg(short = 'z', long = "search-zip", hide = true)]
    pub refused_zip: bool,
    #[arg(short = 'a', long = "text", hide = true)]
    pub refused_text: bool,
    #[arg(long = "max-filesize", hide = true, value_name = "N")]
    pub refused_max_filesize: Option<String>,
    #[arg(long = "count-matches", hide = true)]
    pub refused_count_matches: bool,
    #[arg(long = "iglob", hide = true, value_name = "GLOB")]
    pub refused_iglob: Vec<String>,
    #[arg(long = "glob-case-insensitive", hide = true)]
    pub refused_glob_ci: bool,
    #[arg(long = "files-without-match", hide = true)]
    pub refused_files_without_match: bool,
}

impl Cli {
    /// The first refused rg flag that was given, with the reason (§4.2).
    pub fn refused(&self) -> Option<&'static str> {
        let r: &[(bool, &'static str)] = &[
            (
                self.refused_multiline,
                "-U/--multiline: a pattern cannot span lines on the server; search one line, or use the where_else tool for multi-line exact text",
            ),
            (
                self.refused_pcre2,
                "-P/--pcre2: the server's regexes have no look-around or backreferences",
            ),
            (
                self.refused_invert,
                "-v/--invert-match: the server has no inverted search",
            ),
            (
                self.refused_replace.is_some(),
                "-r/--replace: not supported (the client only searches)",
            ),
            (
                self.refused_pre.is_some(),
                "--pre: the server searches committed content as it is",
            ),
            (
                self.refused_zip,
                "-z/--search-zip: the server does not search inside archives",
            ),
            (
                self.refused_text,
                "-a/--text: which files are searched as text is server policy (path-only files show in --why)",
            ),
            (
                self.refused_max_filesize.is_some(),
                "--max-filesize: file size limits are server policy (path-only files show in --why)",
            ),
            (
                self.refused_count_matches,
                "--count-matches: the server counts matching lines (-c), not matches",
            ),
            (
                !self.refused_iglob.is_empty() || self.refused_glob_ci,
                "--iglob/--glob-case-insensitive: globs are case-sensitive in v1",
            ),
            (
                self.refused_files_without_match,
                "--files-without-match: not supported in v1",
            ),
        ];
        r.iter().find(|(on, _)| *on).map(|(_, why)| *why)
    }
}

/// `lfrg login`: get a token from the server's identity provider.
#[derive(Debug, Parser)]
#[command(name = "lfrg login")]
pub struct LoginCli {
    /// The server's URL (else the config's `server`, else
    /// LANTERNFISH_SERVER).
    #[arg(long = "server", value_name = "URL")]
    pub server: Option<String>,
    /// The issuer, when the server does not publish RFC 9728 metadata.
    #[arg(long = "issuer", value_name = "URL")]
    pub issuer: Option<String>,
    /// The public client id the operator registered (else the config's
    /// `client_id`).
    #[arg(long = "client-id", value_name = "ID")]
    pub client_id: Option<String>,
    /// Scopes to ask for (else the config's `scope`, else `openid`).
    #[arg(long = "scope", value_name = "SCOPES")]
    pub scope: Option<String>,
    /// Use the device grant (RFC 8628).
    #[arg(long = "device", conflicts_with = "browser")]
    pub device: bool,
    /// Use authorization code + PKCE on a loopback redirect (RFC 8252).
    #[arg(long = "browser")]
    pub browser: bool,
    /// Trust only the certificates in this PEM file, for the server and
    /// the identity provider alike (one trust set per run).
    #[arg(long = "ca-file", value_name = "PATH")]
    pub ca_file: Option<String>,
}

/// `lfrg setup`: connect to a team server from the operator's one line
/// (design `docs/design/lfrg-mcp.md`).
#[derive(Debug, Parser)]
#[command(name = "lfrg setup")]
pub struct SetupCli {
    /// The line your operator sent (`lfe1:…`), or `-` to read it from
    /// standard input (keeps it out of shell history).
    #[arg(value_name = "BUNDLE", conflicts_with = "repin")]
    pub bundle: Option<String>,
    /// Replace the pin of the configured server (after the operator
    /// renewed its certificate); the token is kept.
    #[arg(long = "repin", value_name = "sha256/HEX")]
    pub repin: Option<String>,
    /// The team CA's PEM file, when the server's certificate comes from a
    /// CA that is not in lfrg's built-in list.
    #[arg(long = "ca-file", value_name = "PATH")]
    pub ca_file: Option<String>,
    /// Replace a client.toml that names another server.
    #[arg(long = "replace")]
    pub replace: bool,
}

/// `lfrg mcp`: a stdio MCP server that forwards to the server's `/mcp`
/// with lfrg's own pin and token (design `docs/design/lfrg-mcp.md` §5).
#[derive(Debug, Parser)]
#[command(name = "lfrg mcp")]
pub struct McpCli {
    /// The server's URL (else the config's `server`, else
    /// LANTERNFISH_SERVER).
    #[arg(long = "server", value_name = "URL")]
    pub server: Option<String>,
    /// Read the token from this file (mode 0600).
    #[arg(long = "token-file", value_name = "PATH")]
    pub token_file: Option<String>,
    /// Trust only the certificates in this PEM file.
    #[arg(long = "ca-file", value_name = "PATH")]
    pub ca_file: Option<String>,
    /// Ask the server for the text of each answer without its JSON
    /// (`structuredContent`): sends `Lanternfish-Answer: text` with every
    /// request. The server decides per answer and keeps both forms where
    /// the text does not say everything. `text_only = true` in
    /// client.toml does the same.
    #[arg(long = "text-only")]
    pub text_only: bool,
}

/// `lfrg open`: the web UI in this computer's browser, signed in through
/// lfrg's own pinned connection and token. It serves the UI on a per-run
/// loopback address to your own programs only, and runs until Ctrl-C or
/// until you sign out in the browser. macOS only for now.
#[derive(Debug, Parser)]
#[command(name = "lfrg open")]
pub struct OpenCli {
    /// Print the one-time start link instead of starting the browser.
    #[arg(long = "no-browser")]
    pub no_browser: bool,
}
