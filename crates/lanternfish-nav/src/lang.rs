//! The nav grammar of an occurrence, decided by its path only
//! (docs/design/nav.md §3.3).
//!
//! The table mirrors the server's `lang:` table (`lanternfish-server`
//! `lang.rs`): the last path segment decides, extensions match
//! case-insensitively, a dotfile (`.go`) has no extension. `.h` is C, as
//! there. The server's agreement test (slice 3) checks this table against
//! `lang.rs` for every listed extension; it is not moved into the frozen
//! core crate.

use std::fmt;

/// One tree-sitter grammar this crate parses. The `u8` codes are stored in
/// worker frames and (slice 2) in the nav file directory, so they never
/// change; a new grammar takes a new code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Grammar {
    Rust = 1,
    Go = 2,
    Java = 3,
    JavaScript = 4,
    TypeScript = 5,
    Tsx = 6,
    Python = 7,
    C = 8,
    Cpp = 9,
}

impl Grammar {
    /// Every grammar, in code order.
    pub const ALL: [Grammar; 9] = [
        Grammar::Rust,
        Grammar::Go,
        Grammar::Java,
        Grammar::JavaScript,
        Grammar::TypeScript,
        Grammar::Tsx,
        Grammar::Python,
        Grammar::C,
        Grammar::Cpp,
    ];

    /// The stable code.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The grammar of a code, `None` for an unknown one.
    pub fn from_code(code: u8) -> Option<Grammar> {
        Grammar::ALL.into_iter().find(|g| g.code() == code)
    }

    /// The lowercase name used in responses and in `queries/<name>/`.
    pub const fn name(self) -> &'static str {
        match self {
            Grammar::Rust => "rust",
            Grammar::Go => "go",
            Grammar::Java => "java",
            Grammar::JavaScript => "javascript",
            Grammar::TypeScript => "typescript",
            Grammar::Tsx => "tsx",
            Grammar::Python => "python",
            Grammar::C => "c",
            Grammar::Cpp => "cpp",
        }
    }
}

impl fmt::Display for Grammar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Extension (lowercase, without the dot) to grammar. From `lang.rs`: rust
/// `rs`; go `go`; java `java`; javascript `cjs js jsx mjs`; typescript
/// `mts ts` (TypeScript grammar) and `tsx` (TSX grammar); python `py pyi`;
/// c `c h`; c++ `cc cpp cxx hh hpp hxx`. None of these languages has a
/// file-name entry in `lang.rs`.
pub const EXTENSIONS: &[(&str, Grammar)] = &[
    ("c", Grammar::C),
    ("cc", Grammar::Cpp),
    ("cjs", Grammar::JavaScript),
    ("cpp", Grammar::Cpp),
    ("cxx", Grammar::Cpp),
    ("go", Grammar::Go),
    ("h", Grammar::C),
    ("hh", Grammar::Cpp),
    ("hpp", Grammar::Cpp),
    ("hxx", Grammar::Cpp),
    ("java", Grammar::Java),
    ("js", Grammar::JavaScript),
    ("jsx", Grammar::JavaScript),
    ("mjs", Grammar::JavaScript),
    ("mts", Grammar::TypeScript),
    ("py", Grammar::Python),
    ("pyi", Grammar::Python),
    ("rs", Grammar::Rust),
    ("ts", Grammar::TypeScript),
    ("tsx", Grammar::Tsx),
];

/// The nav grammar of a repo-relative path, or `None` (the search tier,
/// `unsupported_language`). A pure function of the last path segment.
pub fn grammar_of(path: &str) -> Option<Grammar> {
    let file = path.rsplit('/').next().unwrap_or(path);
    match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => EXTENSIONS
            .iter()
            .find(|(e, _)| e.eq_ignore_ascii_case(ext))
            .map(|&(_, g)| g),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_are_unique() {
        for g in Grammar::ALL {
            assert_eq!(Grammar::from_code(g.code()), Some(g));
        }
        assert_eq!(Grammar::from_code(0), None);
        assert_eq!(Grammar::from_code(10), None);
        let mut names: Vec<_> = Grammar::ALL.iter().map(|g| g.name()).collect();
        names.dedup();
        assert_eq!(names.len(), Grammar::ALL.len());
    }

    #[test]
    fn extension_table_is_sorted_and_unique() {
        let exts: Vec<&str> = EXTENSIONS.iter().map(|(e, _)| *e).collect();
        let mut sorted = exts.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(exts, sorted);
    }

    #[test]
    fn grammar_of_follows_lang_rs() {
        assert_eq!(grammar_of("src/lib.rs"), Some(Grammar::Rust));
        assert_eq!(grammar_of("X.RS"), Some(Grammar::Rust), "case-insensitive");
        assert_eq!(grammar_of("a/b/main.Go"), Some(Grammar::Go));
        assert_eq!(grammar_of("inc/y.h"), Some(Grammar::C), ".h is C");
        assert_eq!(grammar_of("inc/y.hpp"), Some(Grammar::Cpp));
        assert_eq!(grammar_of("a.ts"), Some(Grammar::TypeScript));
        assert_eq!(grammar_of("a.mts"), Some(Grammar::TypeScript));
        assert_eq!(grammar_of("a.tsx"), Some(Grammar::Tsx));
        assert_eq!(grammar_of("a.jsx"), Some(Grammar::JavaScript));
        assert_eq!(grammar_of("x.pyi"), Some(Grammar::Python));
        assert_eq!(grammar_of(".go"), None, "a dotfile has no extension");
        assert_eq!(grammar_of("dir.go/notes.txt"), None, "last segment only");
        assert_eq!(grammar_of("Makefile"), None);
        assert_eq!(grammar_of("x.txt"), None);
        assert_eq!(grammar_of("x.rs.txt"), None);
        assert_eq!(grammar_of(""), None);
    }
}
