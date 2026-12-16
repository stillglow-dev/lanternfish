//! `lang:` for the D8 query string: a small, fixed table from language
//! names to file extensions and file names.
//!
//! This is lanternfish's own table, decided by path only (no content
//! sniffing, no `.gitattributes`), so the answer for a path never depends
//! on anything but the path. It is narrower than a linguist-style detector:
//! `.h` is C (not C++ or Objective-C), and a file without a listed extension
//! or name has no language. The oracle tests use this same table, so it is
//! the definition, not an approximation of one.

/// One language.
#[derive(Debug, PartialEq, Eq)]
pub struct Lang {
    /// Canonical lowercase name.
    pub name: &'static str,
    /// Other accepted spellings (lowercase).
    pub aliases: &'static [&'static str],
    /// Extensions without the dot, matched case-insensitively.
    pub extensions: &'static [&'static str],
    /// Exact file names (the last path segment), matched case-sensitively.
    pub filenames: &'static [&'static str],
}

macro_rules! langs {
    ($( $name:literal [$($a:literal),*] [$($e:literal),*] [$($f:literal),*] ;)*) => {
        /// The table, sorted by name.
        pub const LANGS: &[Lang] = &[$(Lang {
            name: $name,
            aliases: &[$($a),*],
            extensions: &[$($e),*],
            filenames: &[$($f),*],
        }),*];
    };
}

langs! {
    "c" [] ["c", "h"] [];
    "c#" ["csharp", "cs"] ["cs"] [];
    "c++" ["cpp", "cxx"] ["cc", "cpp", "cxx", "hh", "hpp", "hxx"] [];
    "css" [] ["css"] [];
    "dockerfile" ["docker"] ["dockerfile"] ["Dockerfile"];
    "go" ["golang"] ["go"] [];
    "go module" ["go.mod", "gomod"] [] ["go.mod", "go.sum"];
    "html" [] ["htm", "html"] [];
    "java" [] ["java"] [];
    "javascript" ["js"] ["cjs", "js", "jsx", "mjs"] [];
    "json" [] ["json"] [];
    "kotlin" ["kt"] ["kt", "kts"] [];
    "makefile" ["make"] ["mk"] ["GNUmakefile", "Makefile", "makefile"];
    "markdown" ["md"] ["markdown", "md"] [];
    "php" [] ["php"] [];
    "protocol buffer" ["proto", "protobuf"] ["proto"] [];
    "python" ["py"] ["py", "pyi"] [];
    "ruby" ["rb"] ["rb"] ["Gemfile", "Rakefile"];
    "rust" ["rs"] ["rs"] [];
    "scala" [] ["scala", "sc"] [];
    "shell" ["bash", "sh", "zsh"] ["bash", "sh", "zsh"] [];
    "sql" [] ["sql"] [];
    "swift" [] ["swift"] [];
    "text" ["txt"] ["txt"] [];
    "toml" [] ["toml"] [];
    "typescript" ["ts"] ["mts", "ts", "tsx"] [];
    "xml" [] ["xml"] [];
    "yaml" ["yml"] ["yaml", "yml"] [];
}

/// Look a language up by name or alias, case-insensitively.
pub fn by_name(s: &str) -> Option<&'static Lang> {
    let s = s.to_ascii_lowercase();
    LANGS
        .iter()
        .find(|l| l.name == s || l.aliases.contains(&s.as_str()))
}

/// The supported names, for error hints (a static list: never a leak).
pub fn names() -> String {
    LANGS.iter().map(|l| l.name).collect::<Vec<_>>().join(", ")
}

impl Lang {
    /// Is `path` (repo-relative) in this language?
    pub fn matches(&self, path: &str) -> bool {
        let file = path.rsplit('/').next().unwrap_or(path);
        if self.filenames.contains(&file) {
            return true;
        }
        match file.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => {
                self.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_unambiguous() {
        let names: Vec<&str> = LANGS.iter().map(|l| l.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        let mut all: Vec<&str> = LANGS
            .iter()
            .flat_map(|l| std::iter::once(l.name).chain(l.aliases.iter().copied()))
            .collect();
        all.sort_unstable();
        let n = all.len();
        all.dedup();
        assert_eq!(all.len(), n, "a name or alias is listed twice");
    }

    #[test]
    fn matching() {
        let go = by_name("Go").unwrap();
        assert!(go.matches("src/main.go"));
        assert!(go.matches("a.GO"));
        assert!(!go.matches("go.mod"));
        assert!(!go.matches(".go"), "a dotfile has no extension");
        assert!(by_name("go.mod").unwrap().matches("x/go.mod"));
        assert!(by_name("make").unwrap().matches("Makefile"));
        assert!(by_name("rs").unwrap().matches("src/lib.rs"));
        assert!(by_name("cobol").is_none());
        assert!(names().contains("rust"));
    }
}
