//! `-g`, `-t` and `-T` (design §4.1a): rg's glob and type rules over the
//! server's own glob matcher, [`lanternfish_core::glob::path_glob`], which
//! `scope.path` uses too. Nothing here turns a glob into a regex.
//!
//! rg's `-g` follows gitignore:
//! - a glob with no `/` (other than a trailing one) matches a name at any
//!   depth, so it is matched as `**/G`; a glob with a `/` is anchored at
//!   the root (one leading `/` is dropped);
//! - a trailing `/` matches directories only;
//! - a positive glob selects files; a negated glob (`!G`) also prunes a
//!   directory it matches, with everything below it;
//! - the last glob that matches decides; a file no glob matches is kept
//!   only if every glob is negated.
//!
//! `-t T` keeps files whose name matches one of rg's globs for `T`, and
//! `-T T` drops them (rg's own table, [`TYPES`], for the common types).

use lanternfish_core::glob::{PathGlob, path_glob};

/// One `-g` glob.
#[derive(Debug, Clone)]
struct Rule {
    glob: PathGlob,
    negated: bool,
    dir_only: bool,
}

/// The compiled `-g`, `-t` and `-T` filters.
#[derive(Debug, Clone, Default)]
pub struct PathFilter {
    rules: Vec<Rule>,
    has_positive: bool,
    types_pos: Vec<PathGlob>,
    types_neg: Vec<PathGlob>,
    /// The rewritten positive globs (for `scope.path`), when every rule is
    /// a positive file glob.
    positive_union: Option<Vec<String>>,
    /// The type globs of `-t`, when there is no `-T`.
    type_union: Option<Vec<String>>,
}

/// A glob or type the client cannot use, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterError(pub String);

/// rg's rewrite of one glob into a canonical glob: `(glob, negated,
/// dir_only)`.
fn rewrite(raw: &str) -> Result<(String, bool, bool), FilterError> {
    let (negated, g) = match raw.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (dir_only, g) = match g.strip_suffix('/') {
        Some(rest) => (true, rest),
        None => (false, g),
    };
    if g.contains('\\') {
        return Err(FilterError(format!(
            "glob `{raw}`: `\\` escapes are not supported (the server's globs have none)"
        )));
    }
    let (anchored, g) = match g.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (g.contains('/'), g),
    };
    if g.is_empty() {
        return Err(FilterError(format!("glob `{raw}` is empty")));
    }
    let out = if anchored || g.starts_with("**/") || g == "**" {
        g.to_string()
    } else {
        format!("**/{g}")
    };
    Ok((out, negated, dir_only))
}

fn compile(g: &str, shown: &str) -> Result<PathGlob, FilterError> {
    path_glob(g).map_err(|e| FilterError(format!("glob `{shown}`: {e}")))
}

/// rg's file types (`rg --type-list`, ripgrep 16), for the types most
/// searches use. An unknown name is an error, never "no filter".
pub const TYPES: &[(&str, &[&str])] = &[
    ("asm", &["*.S", "*.asm", "*.s"]),
    ("c", &["*.[chH]", "*.[chH].in", "*.cats"]),
    ("clojure", &["*.clj", "*.cljc", "*.cljs", "*.cljx"]),
    ("cmake", &["*.cmake", "CMakeLists.txt"]),
    ("config", &["*.cfg", "*.conf", "*.config", "*.ini"]),
    (
        "cpp",
        &[
            "*.[ChH]",
            "*.[ChH].in",
            "*.[ch]pp",
            "*.[ch]pp.in",
            "*.[ch]xx",
            "*.[ch]xx.in",
            "*.cc",
            "*.cc.in",
            "*.hh",
            "*.hh.in",
            "*.inl",
        ],
    ),
    ("cs", &["*.cs"]),
    ("csharp", &["*.cs"]),
    ("css", &["*.css", "*.scss"]),
    ("dart", &["*.dart"]),
    ("docker", &["*Dockerfile*"]),
    (
        "elixir",
        &["*.eex", "*.ex", "*.exs", "*.heex", "*.leex", "*.livemd"],
    ),
    ("erlang", &["*.erl", "*.hrl"]),
    ("go", &["*.go"]),
    (
        "gradle",
        &[
            "*.gradle",
            "*.gradle.kts",
            "gradle-wrapper.*",
            "gradle.properties",
            "gradlew",
            "gradlew.bat",
        ],
    ),
    ("graphql", &["*.graphql", "*.graphqls"]),
    ("groovy", &["*.gradle", "*.groovy"]),
    ("haskell", &["*.c2hs", "*.cpphs", "*.hs", "*.hsc", "*.lhs"]),
    ("html", &["*.ejs", "*.htm", "*.html"]),
    ("java", &["*.java", "*.jsp", "*.jspx", "*.properties"]),
    ("js", &["*.cjs", "*.js", "*.jsx", "*.mjs", "*.vue"]),
    ("json", &["*.json", "*.sarif", "composer.lock"]),
    ("jsonl", &["*.jsonl"]),
    ("julia", &["*.jl"]),
    ("kotlin", &["*.kt", "*.kts"]),
    ("less", &["*.less"]),
    ("lua", &["*.lua"]),
    (
        "make",
        &[
            "*.mak",
            "*.mk",
            "Makefile.*",
            "[Gg][Nn][Uu]makefile",
            "[Gg][Nn][Uu]makefile.am",
            "[Gg][Nn][Uu]makefile.in",
            "[Mm]akefile",
            "[Mm]akefile.am",
            "[Mm]akefile.in",
        ],
    ),
    (
        "markdown",
        &[
            "*.markdown",
            "*.md",
            "*.mdown",
            "*.mdwn",
            "*.mdx",
            "*.mkd",
            "*.mkdn",
        ],
    ),
    (
        "md",
        &[
            "*.markdown",
            "*.md",
            "*.mdown",
            "*.mdwn",
            "*.mdx",
            "*.mkd",
            "*.mkdn",
        ],
    ),
    ("nix", &["*.nix"]),
    ("objc", &["*.h", "*.m"]),
    ("objcpp", &["*.h", "*.mm"]),
    ("ocaml", &["*.ml", "*.mli", "*.mll", "*.mly"]),
    (
        "perl",
        &["*.PL", "*.perl", "*.pl", "*.plh", "*.plx", "*.pm", "*.t"],
    ),
    (
        "php",
        &[
            "*.php", "*.php3", "*.php4", "*.php5", "*.php7", "*.php8", "*.pht", "*.phtml",
        ],
    ),
    ("protobuf", &["*.proto"]),
    ("py", &["*.py", "*.pyi"]),
    ("r", &["*.R", "*.Rmd", "*.Rnw", "*.r", "*.rmd", "*.rnw"]),
    ("rst", &["*.rst"]),
    (
        "ruby",
        &[
            "*.gemspec",
            "*.rake",
            "*.rb",
            "*.rbw",
            ".irbrc",
            "Gemfile",
            "Rakefile",
            "config.ru",
        ],
    ),
    ("rust", &["*.rs"]),
    ("sass", &["*.sass", "*.scss"]),
    ("scala", &["*.sbt", "*.scala"]),
    (
        "sh",
        &[
            "*.bash",
            "*.bashrc",
            "*.csh",
            "*.cshrc",
            "*.env",
            "*.ksh",
            "*.kshrc",
            "*.sh",
            "*.tcsh",
            "*.zsh",
            ".bash_login",
            ".bash_logout",
            ".bash_profile",
            ".bashrc",
            ".cshrc",
            ".env",
            ".kshrc",
            ".login",
            ".logout",
            ".profile",
            ".tcshrc",
            ".zlogin",
            ".zlogout",
            ".zprofile",
            ".zshenv",
            ".zshrc",
            "bash_login",
            "bash_logout",
            "bash_profile",
            "bashrc",
            "profile",
            "zlogin",
            "zlogout",
            "zprofile",
            "zshenv",
            "zshrc",
        ],
    ),
    ("sql", &["*.psql", "*.sql"]),
    ("svelte", &["*.svelte", "*.svelte.ts"]),
    ("swift", &["*.swift"]),
    (
        "tex",
        &[
            "*.bib", "*.cls", "*.dtx", "*.ins", "*.ltx", "*.sty", "*.tex",
        ],
    ),
    (
        "tf",
        &[
            "*.terraform.lock.hcl",
            "*.terraformrc",
            "*.tf",
            "*.tf.json",
            "*.tfrc",
            "*.tfvars",
            "*.tfvars.json",
            "terraform.rc",
        ],
    ),
    ("toml", &["*.toml", "Cargo.lock"]),
    ("ts", &["*.cts", "*.mts", "*.ts", "*.tsx"]),
    ("txt", &["*.txt"]),
    ("typescript", &["*.cts", "*.mts", "*.ts", "*.tsx"]),
    ("vue", &["*.vue"]),
    (
        "xml",
        &[
            "*.dtd",
            "*.rng",
            "*.sch",
            "*.xhtml",
            "*.xjb",
            "*.xml",
            "*.xml.dist",
            "*.xsd",
            "*.xsl",
            "*.xslt",
        ],
    ),
    ("yaml", &["*.yaml", "*.yml"]),
    ("zig", &["*.zig"]),
];

fn type_globs(name: &str) -> Result<&'static [&'static str], FilterError> {
    TYPES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, g)| *g)
        .ok_or_else(|| {
            FilterError(format!(
                "unknown file type `{name}`; `lfrg --type-list` lists the known ones"
            ))
        })
}

/// Does `g` hold a `,` outside every `{...}` (brackets do not count:
/// `path_glob` expands braces before it reads classes)?
fn top_level_comma(g: &str) -> bool {
    let mut depth = 0usize;
    for c in g.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

impl PathFilter {
    /// Compile `-g` globs (in order), `-t` and `-T` names.
    pub fn new(
        globs: &[String],
        types: &[String],
        types_not: &[String],
    ) -> Result<Self, FilterError> {
        let mut f = PathFilter::default();
        let mut union = Vec::new();
        let mut all_positive_files = true;
        for raw in globs {
            let (g, negated, dir_only) = rewrite(raw)?;
            if negated || dir_only {
                all_positive_files = false;
            } else {
                union.push(g.clone());
            }
            f.has_positive |= !negated;
            f.rules.push(Rule {
                glob: compile(&g, raw)?,
                negated,
                dir_only,
            });
        }
        if !f.rules.is_empty() && all_positive_files {
            f.positive_union = Some(union);
        }
        let mut tunion = Vec::new();
        for t in types {
            for g in type_globs(t)? {
                let rg = format!("**/{g}");
                f.types_pos.push(compile(&rg, g)?);
                tunion.push(rg);
            }
        }
        for t in types_not {
            for g in type_globs(t)? {
                f.types_neg.push(compile(&format!("**/{g}"), g)?);
            }
        }
        if !tunion.is_empty() && f.types_neg.is_empty() {
            f.type_union = Some(tunion);
        }
        Ok(f)
    }

    /// No filter at all.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.types_pos.is_empty() && self.types_neg.is_empty()
    }

    /// One canonical glob the server can apply as `scope.path` with the
    /// same result as [`PathFilter::keep`], when there is one: only
    /// positive file globs, or only `-t` types (a union either way). The
    /// client still applies [`PathFilter::keep`] to every row.
    pub fn server_glob(&self) -> Option<String> {
        let parts = match (&self.positive_union, &self.type_union) {
            (Some(g), None) if self.types_pos.is_empty() && self.types_neg.is_empty() => g,
            (None, Some(t)) if self.rules.is_empty() => t,
            _ => return None,
        };
        // Audit H1: a comma outside braces is a literal in one glob but a
        // separator once the glob sits in the union's braces, so the
        // server would search less than the client keeps. The client
        // filters alone then.
        if parts.iter().any(|p| top_level_comma(p)) {
            return None;
        }
        let union = format!("{{{}}}", parts.join(","));
        // Over the 64-alternative cap (or any other limit): the client
        // filters alone.
        path_glob(&union).ok().map(|_| union)
    }

    fn last_match(&self, path: &str, is_dir: bool) -> Option<bool> {
        self.rules
            .iter()
            .rev()
            .find(|r| (is_dir || !r.dir_only) && r.glob.matches(path))
            .map(|r| r.negated)
    }

    /// Does `path` (a file) pass the filters?
    pub fn keep(&self, path: &str) -> bool {
        if !self.rules.is_empty() {
            // A negated glob that matches a parent directory prunes it.
            let mut end = 0;
            while let Some(i) = path[end..].find('/') {
                let dir = &path[..end + i];
                if self.last_match(dir, true) == Some(true) {
                    return false;
                }
                end += i + 1;
            }
            // As rg's overrides: a positive match keeps the file and the
            // types are never consulted; a negated match, or no match
            // while positive globs exist, drops it; only no match at all
            // leaves the decision to -t/-T.
            match self.last_match(path, false) {
                Some(true) => return false,
                Some(false) => return true,
                None if self.has_positive => return false,
                None => {}
            }
        }
        if !self.types_pos.is_empty() && !self.types_pos.iter().any(|g| g.matches(path)) {
            return false;
        }
        !self.types_neg.iter().any(|g| g.matches(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(globs: &[&str]) -> PathFilter {
        let g: Vec<String> = globs.iter().map(|s| s.to_string()).collect();
        PathFilter::new(&g, &[], &[]).unwrap()
    }

    #[test]
    fn rewrites_follow_gitignore() {
        assert_eq!(rewrite("*.rs").unwrap(), ("**/*.rs".into(), false, false));
        assert_eq!(
            rewrite("src/*.rs").unwrap(),
            ("src/*.rs".into(), false, false)
        );
        assert_eq!(rewrite("/src").unwrap(), ("src".into(), false, false));
        assert_eq!(
            rewrite("!vendor/").unwrap(),
            ("**/vendor".into(), true, true)
        );
        assert_eq!(rewrite("**/x").unwrap(), ("**/x".into(), false, false));
        assert!(rewrite("a\\*b").is_err());
        assert!(rewrite("!").is_err());
    }

    #[test]
    fn server_glob_only_for_pure_unions() {
        assert_eq!(
            f(&["*.go", "src/**"]).server_glob().unwrap(),
            "{**/*.go,src/**}"
        );
        assert!(f(&["*.go", "!vendor"]).server_glob().is_none());
        assert!(f(&["src/"]).server_glob().is_none());
        let t = PathFilter::new(&[], &["rust".into()], &[]).unwrap();
        assert_eq!(t.server_glob().unwrap(), "{**/*.rs}");
        // 36 + 9 + 7 + 7 = 59 alternatives fit; past 64 the client filters
        // alone.
        let fits: Vec<String> = ["sh", "make", "perl", "tex"].map(String::from).to_vec();
        assert!(
            PathFilter::new(&[], &fits, &[])
                .unwrap()
                .server_glob()
                .is_some()
        );
        let over: Vec<String> = ["sh", "make", "perl", "tex", "cpp"]
            .map(String::from)
            .to_vec();
        let big = PathFilter::new(&[], &over, &[]).unwrap();
        assert!(big.server_glob().is_none());
        // Audit H1: a top-level comma never reaches the server.
        assert!(f(&["a,b.txt"]).server_glob().is_none());
        assert!(f(&["[,]x"]).server_glob().is_none());
        assert!(f(&["*.go", "x{a,b}y,z"]).server_glob().is_none());
        assert_eq!(f(&["{a,b}.txt"]).server_glob().unwrap(), "{**/{a,b}.txt}");
    }
}
